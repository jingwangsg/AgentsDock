import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { AccessibilityInfo, Image, Platform, Pressable, StyleSheet, View, useWindowDimensions } from 'react-native'
import * as Clipboard from 'expo-clipboard'
import DraggableFlatList, { ScaleDecorator, type DragEndParams } from 'react-native-draggable-flatlist'
import { MenuView, type MenuAction, type MenuComponentRef } from './material/MenuView'
import { Bell, CheckCircle2, ChevronDown, ChevronRight, FolderPlus, Globe, Network, Plus, RefreshCw, Search, Server, Settings, Terminal, GripVertical, Undo2, Users, X } from 'lucide-react-native'
import { useSafeAreaInsets } from 'react-native-safe-area-context'
import { client, noteUserScroll, useAppStore } from '../store/useAppStore'
import { Alert } from '../lib/alert'
import { radius, usePalette } from '../theme'
import type { Backend, ChatSearchTarget, CrossServerChats, GroupChat, Session, Surface, SurfaceKind, TimelineSearchResult } from '../types'
import { buildHandoverMessage, routeHintMentionsAvailable, supportedCrossChatTargetBackends } from '../lib/chat-references'
import { backendLabel, formatChatDateTime, isUnread, runtimeSummary } from '../lib/format'
import { sidebarVisibleSessions, compareSessions, orderedSessionSections, providerSessionId, resolveSidebarDrop, sessionSection, sharesFolderOrder, sidebarFolderOrder } from '../lib/session-order'
import { folderIsWithin, folderOrderAfterRename, folderOwnName, folderParent, folderPath, folderPathIn, folderSegments, renamedFolder, reorderFolderList } from '../lib/folders'
import { geminiBackendSupported, readyChatBackends, runtimeSelectionError } from '../lib/runtime-catalog'
import { promptSurfaceRename, surfaceSubline, surfaceTitle } from '../lib/surfaces'
import { useTerminalStatus } from '../lib/terminalStatus'
import { sessionNeedsProviderInteraction, sessionPendingInteractionCount } from '../lib/claude-controls'
import { dismissAppKeyboard } from '../lib/app-keyboard'
import { isServerSetupRequired } from '../lib/first-launch'
import { serverSearchQuery } from '../lib/server-search'
import { sidebarContentResult } from '../lib/sidebar-search'
import { isWelcomeSession } from '../lib/welcome-session'
import { Text, TextInput } from './AppText'
import { BackendMark } from './BackendMark'
import { groupVisibleForServer } from './GroupChatScreen'
import { ChatTargetPicker, useCrossServerTargets } from './Composer'
import { useTextPrompt, type TextPromptOptions } from './TextPromptDialog'
import { IconButton } from './ui'
import { ServerProfileSelector, type ServerProfileListItem } from './ServerProfiles'
import { TEAM_NETWORK_UI_ENABLED } from '../lib/team-network-ui'

const EMPTY_HANDOVER_REFERENCES: readonly never[] = []
const HANDOVER_NOTICE_TIMEOUT_MS = 4_500

type FolderStatusKind = 'waiting' | 'running' | 'unread'
/** Pixels a subfolder's header and rows are indented for each level below the top level. */
const SUBFOLDER_INDENT = 14
type Row =
  | { kind: 'header'; key: string; title: string; folder: string; count: number; sessions: Session[] }
  | { kind: 'session'; key: string; session: Session; searchResult?: TimelineSearchResult }
  | { kind: 'surface'; key: string; surface: Surface }
  | { kind: 'group'; key: string; group: GroupChat }

type ProfileScope = {
  activeProfileId: string | null
  profileGeneration: number
}

function profileScopeIsCurrent(scope: ProfileScope): boolean {
  const state = useAppStore.getState()
  return state.activeProfileId === scope.activeProfileId
    && state.profileGeneration === scope.profileGeneration
    && state.switchingProfileId === null
    && !state.workspaceAdopting
}

function profileScopeCanNavigate(scope: ProfileScope): boolean {
  const state = useAppStore.getState()
  return state.activeProfileId === scope.activeProfileId
    && state.profileGeneration === scope.profileGeneration
    && state.switchingProfileId === null
}

function sessionScopeIsCurrent(scope: ProfileScope, sessionId: string): boolean {
  const state = useAppStore.getState()
  return state.activeProfileId === scope.activeProfileId
    && state.profileGeneration === scope.profileGeneration
    && state.switchingProfileId === null
    && !state.workspaceAdopting
    && state.sessions.some(session => session.id === sessionId)
}

export function Sidebar({ profiles, activeProfileId, switchingProfileId, onSwitchServer, onSetupServer, onManageServers, onSettings, onTeamNetwork, onNewChat, onResumeChat, onNewChatIn, onNewSurfaceIn, onNewGroupChatIn, onOpenChat }: {
  profiles: readonly ServerProfileListItem[]
  activeProfileId: string | null
  switchingProfileId?: string | null
  onSwitchServer: (profileId: string) => Promise<boolean>
  onSetupServer: () => void
  onManageServers: () => void
  onSettings: () => void
  onTeamNetwork: () => void
  onNewChat: () => void
  onResumeChat: () => void
  onNewChatIn: (folder: string, backend: Backend) => void
  onNewSurfaceIn: (folder: string, kind: SurfaceKind) => void
  onNewGroupChatIn?: (folder: string) => void
  onOpenChat?: () => void
}) {
  const colors = usePalette()
  const insets = useSafeAreaInsets()
  const { width } = useWindowDimensions()
  const needsServerSetup = useAppStore(state => isServerSetupRequired({ serverConfigured: state.serverConfigured, serverURL: state.serverURL }))
  const sessions = useAppStore(state => state.sessions)
  const selected = useAppStore(state => state.selectedSessionId)
  // As on desktop: the chats listed outside Archived, so hidden job run chats are not counted.
  const chatCount = useMemo(() => sidebarVisibleSessions(sessions, selected).filter(session => !session.archived).length, [sessions, selected])
  const surfaces = useAppStore(state => state.surfaces)
  const selectedSurfaceId = useAppStore(state => state.selectedSurfaceId)
  const selectSurface = useAppStore(state => state.selectSurface)
  const groupChats = useAppStore(state => state.groupChats)
  const selectedGroupChatId = useAppStore(state => state.selectedGroupChatId)
  const selectGroupChat = useAppStore(state => state.selectGroupChat)
  const active = useAppStore(state => state.activeSessionIds)
  const folderOrder = useAppStore(state => state.folderOrder)
  const collapsedFolders = useAppStore(state => state.collapsedFolders)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const workspaceAdopting = useAppStore(state => state.workspaceAdopting)
  const health = useAppStore(state => state.health)
  const runtime = useAppStore(state => state.runtime)
  const searchResults = useAppStore(state => state.searchResults)
  const searchBusy = useAppStore(state => state.searchBusy)
  const searchError = useAppStore(state => state.searchError)
  const search = useAppStore(state => state.search)
  const clearSearch = useAppStore(state => state.clearSearch)
  const select = useAppStore(state => state.selectSession)
  const seekTimelineResult = useAppStore(state => state.seekTimelineResult)
  const reorder = useAppStore(state => state.reorderSession)
  const reorderSurfaces = useAppStore(state => state.reorderSurfaces)
  const updateSurface = useAppStore(state => state.updateSurface)
  const updateSession = useAppStore(state => state.updateSession)
  const refreshSessions = useAppStore(state => state.refreshSessions)
  const setFolderOrder = useAppStore(state => state.setFolderOrder)
  const setCollapsedFolders = useAppStore(state => state.setCollapsedFolders)
  const [query, setQuery] = useState('')
  const [openingSearchResultId, setOpeningSearchResultId] = useState<string | null>(null)
  const [handoverSource, setHandoverSource] = useState<Session | null>(null)
  const [handoverQuery, setHandoverQuery] = useState('')
  const [handoverError, setHandoverError] = useState<string | null>(null)
  const [handoverSendingTarget, setHandoverSendingTarget] = useState<string | null>(null)
  const [handoverNotice, setHandoverNotice] = useState<{ id: number; message: string } | null>(null)
  const [handoverCustomTemplate, setHandoverCustomTemplate] = useState<string | null>(null)
  const handoverTemplateLoadRef = useRef<Promise<{ ok: true; value: string | null } | { ok: false; error: string }> | null>(null)
  const handoverSendingRef = useRef(false)
  const handoverNoticeCounter = useRef(0)
  const { promptText, textPromptDialog } = useTextPrompt()
  const waitingSessionCount = useMemo(() => sessions.filter(sessionNeedsProviderInteraction).length, [sessions])
  const profileScope = useMemo<ProfileScope>(() => ({ activeProfileId, profileGeneration }), [activeProfileId, profileGeneration])
  // Archived starts collapsed on every launch; expanding it lasts only while the sidebar is mounted.
  const [archivedExpanded, setArchivedExpanded] = useState(false)
  const collapsed = useMemo(() => {
    const next = new Set(collapsedFolders.filter(folder => folder !== 'Archived'))
    if (!archivedExpanded) next.add('Archived')
    return next
  }, [archivedExpanded, collapsedFolders])
  const listState = useMemo(() => ({ active, selected, openingSearchResultId }), [active, openingSearchResultId, selected])
  const searchTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const searchInput = useRef<TextInput>(null)
  const openingSearchResult = useRef(false)
  const dismissSearchKeyboard = useCallback(() => {
    searchInput.current?.blur()
    dismissAppKeyboard()
  }, [])
  const handleSearchChange = useCallback((value: string) => {
    // Clear synchronously with the edit so results for the previous query
    // never render under the new text while its debounce is pending.
    clearSearch()
    setQuery(value)
  }, [clearSearch])

  useEffect(() => {
    if (searchTimer.current) clearTimeout(searchTimer.current)
    const clean = serverSearchQuery(query)
    if (!clean || needsServerSetup) {
      searchTimer.current = null
      clearSearch()
      return
    }
    const scope = profileScope
    searchTimer.current = setTimeout(() => {
      searchTimer.current = null
      if (!profileScopeIsCurrent(scope)) return
      void search(clean, undefined, scope.profileGeneration)
    }, 260)
    return () => {
      if (searchTimer.current) clearTimeout(searchTimer.current)
      searchTimer.current = null
    }
  }, [clearSearch, needsServerSetup, profileScope, query, search, switchingProfileId])

  useEffect(() => {
    openingSearchResult.current = false
    setOpeningSearchResultId(null)
    handoverSendingRef.current = false
    setHandoverSource(null)
    setHandoverQuery('')
    setHandoverError(null)
    setHandoverSendingTarget(null)
    setHandoverNotice(null)
    setHandoverCustomTemplate(null)
    handoverTemplateLoadRef.current = null
  }, [profileScope])

  useEffect(() => {
    if (!handoverNotice) return
    const timer = setTimeout(() => setHandoverNotice(current => current?.id === handoverNotice.id ? null : current), HANDOVER_NOTICE_TIMEOUT_MS)
    return () => clearTimeout(timer)
  }, [handoverNotice])

  const supportedHandoverBackends = useMemo(() => supportedCrossChatTargetBackends(health), [health])
  const crossServerTargets = useCrossServerTargets(Boolean(handoverSource), handoverSource?.id ?? '', null, false)
  const liveHandoverSource = useMemo(
    () => handoverSource ? sessions.find(session => session.id === handoverSource.id) ?? handoverSource : null,
    [handoverSource, sessions],
  )

  const loadHandoverTemplate = useCallback((scope: ProfileScope): Promise<{ ok: true; value: string | null } | { ok: false; error: string }> => {
    if (typeof client.handoverTemplate !== 'function') {
      if (profileScopeIsCurrent(scope)) setHandoverCustomTemplate(null)
      const resolved = Promise.resolve<{ ok: true; value: string | null }>({ ok: true, value: null })
      handoverTemplateLoadRef.current = resolved
      return resolved
    }
    const promise = client.handoverTemplate().then(pref => {
      const value = pref?.template?.trim() || null
      if (profileScopeIsCurrent(scope)) setHandoverCustomTemplate(value)
      return { ok: true as const, value }
    }).catch(error => {
      const status = (error as { status?: number })?.status
      if (status === 404 || status === 405 || status === 501) {
        if (profileScopeIsCurrent(scope)) setHandoverCustomTemplate(null)
        return { ok: true as const, value: null }
      }
      const message = error instanceof Error ? error.message : String(error)
      if (profileScopeIsCurrent(scope)) {
        setHandoverCustomTemplate(null)
        setHandoverError(`Could not load the server handover template (${message}). Try again or check your server connection.`)
      }
      return { ok: false as const, error: message }
    })
    handoverTemplateLoadRef.current = promise
    return promise
  }, [])

  const openHandoverPicker = useCallback((session: Session) => {
    if (handoverSendingRef.current || !sessionScopeIsCurrent(profileScope, session.id)) return
    dismissSearchKeyboard()
    if (!routeHintMentionsAvailable(useAppStore.getState().health)) {
      Alert.alert('Handover unavailable', 'Handover requires AgentsServer v7 in default-deny mode. Update AgentsServer and try again.')
      return
    }
    const targetBackends = supportedCrossChatTargetBackends(useAppStore.getState().health)
    if (!targetBackends.includes(session.backend)) {
      Alert.alert('Handover unavailable', 'This chat cannot be handed over on the active server.')
      return
    }
    setHandoverSource(session)
    setHandoverQuery('')
    setHandoverError(null)
    setHandoverSendingTarget(null)
    void loadHandoverTemplate(profileScope)
  }, [dismissSearchKeyboard, loadHandoverTemplate, profileScope])

  const closeHandoverPicker = useCallback(() => {
    if (handoverSendingRef.current) return
    setHandoverSource(null)
    setHandoverError(null)
  }, [])

  const selectHandoverTarget = useCallback((target: Session): boolean => {
    if (handoverSendingRef.current || !handoverSource) return false
    const scope = profileScope
    const state = useAppStore.getState()
    const currentSource = state.sessions.find(session => session.id === handoverSource.id)
    if (!currentSource || currentSource.archived) {
      setHandoverError('This chat cannot be handed over right now.')
      return false
    }
    handoverSendingRef.current = true
    setHandoverSendingTarget(target.title)
    setHandoverError(null)
    state.clearError?.()
    void (async () => {
      let templateResult = handoverTemplateLoadRef.current
        ? await handoverTemplateLoadRef.current
        : { ok: true as const, value: handoverCustomTemplate }
      if (!templateResult.ok) {
        templateResult = await loadHandoverTemplate(scope)
      }
      if (!profileScopeIsCurrent(scope)) {
        handoverSendingRef.current = false
        return
      }
      if (!templateResult.ok) {
        handoverSendingRef.current = false
        setHandoverSendingTarget(null)
        setHandoverError(`Could not load the server handover template (${templateResult.error}). Try again or check your server connection.`)
        return
      }
      const activeCustomTemplate = templateResult.value
      let handover: { prompt: string; reference: ReturnType<typeof buildHandoverMessage>['reference'] }
      try {
        const handoverArchiveSupported = state.health?.capabilities?.cross_chat_handoffs_v1?.features?.handover_archive_routes === true
        handover = buildHandoverMessage(
          currentSource,
          activeCustomTemplate || undefined,
          { handoverArchive: handoverArchiveSupported },
        )
      } catch (error) {
        handoverSendingRef.current = false
        setHandoverSendingTarget(null)
        setHandoverError(error instanceof Error ? error.message : String(error))
        return
      }
      let acceptedQueued = false
      const accepted = await state.sendPrompt(false, scope.profileGeneration, target.id, {
        promptOverride: handover.prompt,
        consumeComposer: false,
        allowBackgroundSession: true,
        chatReferences: [handover.reference],
        onAccepted: ({ queued }) => { acceptedQueued = queued },
      })
      handoverSendingRef.current = false
      if (!profileScopeIsCurrent(scope)) return
      setHandoverSendingTarget(null)
      if (accepted) {
        const message = acceptedQueued
          ? `Handover message queued for “${target.title}”.`
          : `Handover message sent to “${target.title}”.`
        handoverNoticeCounter.current += 1
        setHandoverSource(null)
        setHandoverError(null)
        setHandoverNotice({ id: handoverNoticeCounter.current, message })
        AccessibilityInfo.announceForAccessibility(message)
        return
      }
      const storeError = useAppStore.getState().error
      if (storeError) useAppStore.getState().clearError?.()
      setHandoverError(storeError || `Could not send handover message to “${target.title}”.`)
    })()
    return false
  }, [handoverCustomTemplate, handoverSource, loadHandoverTemplate, profileScope])

  const selectCrossServerHandoverTarget = useCallback((server: CrossServerChats, _chat: ChatSearchTarget): boolean => {
    const serverName = server.name || server.server_identity
    setHandoverError(`Handover to a chat on another server (“${serverName}”) is not supported yet. Choose a chat on this server so it can receive the handover and archive the source chat.`)
    return false
  }, [])

  const retrySearch = useCallback(() => {
    const clean = serverSearchQuery(query)
    if (!clean || needsServerSetup || !profileScopeIsCurrent(profileScope)) return
    clearSearch()
    void search(clean, undefined, profileScope.profileGeneration)
  }, [clearSearch, needsServerSetup, profileScope, query, search])

  const rows = useMemo(() => {
    const contentResults = new Map<string, TimelineSearchResult>()
    if (serverSearchQuery(query)) {
      for (const result of searchResults) {
        if (!contentResults.has(result.session_id)) contentResults.set(result.session_id, result)
      }
    }
    const matchedByContent = new Set(contentResults.keys())
    const clean = query.trim().toLowerCase()
    const visible = sidebarVisibleSessions(sessions, selected)
    const filtered = clean
      ? visible.filter(session => session.title.toLowerCase().includes(clean) || matchedByContent.has(session.id))
          .sort((a, b) => Number(b.title.toLowerCase().includes(clean)) - Number(a.title.toLowerCase().includes(clean)))
      : visible
    const visibleGroups = groupChats.filter(group => groupVisibleForServer(group, health?.server_identity?.trim() || null))
    const extraFolders = clean ? [] : [...surfaces.map(surface => surface.folder), ...visibleGroups.map(group => group.folder || 'General')]
    const sections = orderedSessionSections(filtered, folderOrder, true, !clean, extraFolders)
    return sections.flatMap<Row>(section => {
      const folder = section.id
      // A collapsed folder hides its subfolders with its chats and tabs; its own header stays. A search lists every
      // match. Pinned and Archived are sections, not folders: a folder whose path starts with their name is not
      // theirs to hide.
      if (!clean && [...collapsed].some(entry => entry !== folder && entry !== 'Pinned' && entry !== 'Archived' && folderIsWithin(folder, entry))) return []
      const folderCollapsed = collapsed.has(folder) && !clean
      // The header of a collapsed folder also counts and marks the chats and tabs of the subfolders it hides.
      const values = folderCollapsed ? sections.flatMap(inner => folderIsWithin(inner.id, folder) ? inner.sessions : []) : section.sessions
      const tabs = clean ? [] : surfaces.filter(surface => folderCollapsed ? folderIsWithin(surface.folder, folder) : surface.folder === folder)
      const groups = clean ? [] : visibleGroups.filter(group => folderCollapsed ? folderIsWithin(group.folder || 'General', folder) : (group.folder || 'General') === folder)
      return [
        { kind: 'header', key: `header:${folder}`, title: folderOwnName(folder), folder, count: values.length + tabs.length + groups.length, sessions: values },
        ...((folderCollapsed ? [] : [
          ...values.map(session => ({
            kind: 'session' as const,
            key: session.id,
            session,
            // A visible title match is a request to open that chat at its live
            // position. Do not silently reinterpret the same row as an older
            // content hit merely because the server also found the query in its
            // transcript.
            searchResult: sidebarContentResult(session.title, clean, contentResults.get(session.id)),
          })),
          ...groups.map(group => ({ kind: 'group' as const, key: `group:${group.id}`, group })),
          ...tabs.map(surface => ({ kind: 'surface' as const, key: surface.id, surface })),
        ])),
      ]
    })
  }, [collapsed, folderOrder, groupChats, health?.server_identity, query, searchResults, sessions, surfaces, selected])
  const openSessionRow = useCallback((session: Session, result?: TimelineSearchResult) => {
    if (!sessionScopeIsCurrent(profileScope, session.id) || openingSearchResult.current) return
    dismissSearchKeyboard()
    if (!result) {
      if (isWelcomeSession(session.id)) {
        useAppStore.setState(state => {
          const currentSession = state.sessions.find(candidate => candidate.id === session.id)
          if (!currentSession) return state
          const nextSession = currentSession.manual_unread
            ? { ...currentSession, manual_unread: false }
            : currentSession
          const snapshot = state.snapshots[session.id]
          return {
            sessions: nextSession === currentSession
              ? state.sessions
              : state.sessions.map(candidate => candidate.id === session.id ? nextSession : candidate),
            snapshots: snapshot && snapshot.session !== nextSession
              ? { ...state.snapshots, [session.id]: { ...snapshot, session: nextSession } }
              : state.snapshots,
            selectedSessionId: session.id,
            selectedSurfaceId: null,
            historyWindow: null,
            error: null,
            liveConnected: false,
            syncSessionId: session.id,
            syncStatus: 'cached',
            syncError: null,
            loadingSessionId: null,
          }
        })
        if (
          sessionScopeIsCurrent(profileScope, session.id)
          && useAppStore.getState().selectedSessionId === session.id
        ) onOpenChat?.()
        return
      }
      // selectSession publishes the target synchronously, then hydrates and
      // reconciles its timeline. Open the mobile pane immediately instead of
      // making a row tap wait for a potentially slow history request.
      const selection = select(session.id, profileScope.profileGeneration)
      if (
        sessionScopeIsCurrent(profileScope, session.id)
        && useAppStore.getState().selectedSessionId === session.id
      ) onOpenChat?.()
      void selection
      return
    }
    openingSearchResult.current = true
    setOpeningSearchResultId(result.event_id)
    void seekTimelineResult(result, profileScope.profileGeneration).then(opened => {
      if (opened && sessionScopeIsCurrent(profileScope, session.id)) onOpenChat?.()
    }).finally(() => {
      openingSearchResult.current = false
      if (profileScopeIsCurrent(profileScope)) setOpeningSearchResultId(null)
    })
  }, [dismissSearchKeyboard, onOpenChat, profileScope, seekTimelineResult, select])
  const reorderNeighbors = useMemo(() => {
    const groups = new Map<string, Session[]>()
    for (const session of sessions) {
      const section = sessionSection(session)
      groups.set(section, [...(groups.get(section) ?? []), session])
    }
    const result = new Map<string, { previousId: string | null; nextId: string | null }>()
    for (const values of groups.values()) {
      values.sort(compareSessions).forEach((session, index) => result.set(session.id, {
        previousId: values[index - 1]?.id ?? null,
        nextId: values[index + 1]?.id ?? null,
      }))
    }
    return result
  }, [sessions])
  // Exactly the folders the unfiltered sidebar renders, in display order, so
  // Move Folder Up/Down and duplicate-name checks act on what is on screen.
  // Pinned is a virtual section, not a folder.
  const folders = useMemo(() => sidebarFolderOrder(sessions, folderOrder), [folderOrder, sessions])
  const chatBackends = useMemo(() => readyChatBackends(health, runtime), [health, runtime])
  const geminiError = geminiBackendSupported(health) ? runtimeSelectionError(health, runtime, 'gemini') : null
  // New folder at the top level, or New Subfolder in `parent`.
  const createFolder = (parent: string | null) => {
    const scope = profileScope
    if (!profileScopeIsCurrent(scope)) return
    dismissSearchKeyboard()
    void promptText({
      title: parent === null ? 'New folder' : 'New subfolder',
      message: parent === null ? 'Create a folder, then drag chats into it or use Move to Folder in the chat actions menu.' : `Create a folder in “${parent}”.`,
      confirmLabel: 'Create',
      placeholder: 'Folder name',
    }).then(value => {
      // Without an own name the path would be the parent's.
      if (!profileScopeIsCurrent(scope) || !folderSegments(value ?? '').length) return
      const name = folderPathIn(parent, value ?? '')
      // Read now, not when the prompt opened: another device may have changed the shared folder order meanwhile.
      const state = useAppStore.getState()
      const shown = sidebarFolderOrder(state.sessions, state.folderOrder)
      if (shown.includes(name)) return
      void setFolderOrder([...shown, name], scope.profileGeneration)
      // A collapsed folder would hide the subfolder just created in it. Read now: the prompt was open meanwhile.
      if (parent !== null && state.collapsedFolders.includes(parent)) setCollapsedFolders(state.collapsedFolders.filter(entry => entry !== parent), scope.profileGeneration)
    })
  }
  // Move Folder Up/Down act among the folders of one parent: the previous or next of them, if any.
  const folderNeighbor = (folder: string, direction: 'up' | 'down'): string | undefined => {
    const siblings = folders.filter(entry => folderParent(entry) === folderParent(folder))
    const index = siblings.indexOf(folder)
    return index < 0 ? undefined : siblings[index + (direction === 'up' ? -1 : 1)]
  }
  const moveFolder = (folder: string, direction: 'up' | 'down') => {
    if (!profileScopeIsCurrent(profileScope)) return
    const neighbor = folderNeighbor(folder, direction)
    // The folder passes its neighbor, each with its subfolders.
    if (neighbor) void setFolderOrder(reorderFolderList(folders, folder, neighbor, direction === 'up' ? 'before' : 'after'), profileScope.profileGeneration)
  }
  // Rename Folder and Move Folder To both give the folder a new path: `from` gets the path `to`, and its chats,
  // tabs and subfolders are renamed with it.
  const renameFolderTo = async (scope: ProfileScope, from: string, to: string) => {
    // Read now, not when a prompt opened: another device may have changed the shared folder order meanwhile.
    const state = useAppStore.getState()
    const shown = sidebarFolderOrder(state.sessions, state.folderOrder)
    // Refused: `to` is `from`'s path or within it, or another folder already has that path.
    if (folderIsWithin(to, from) || shown.some(entry => !folderIsWithin(entry, from) && entry.toLowerCase() === to.toLowerCase())) return
    const renamed = folderOrderAfterRename(shown, from, to)
    // The shared folder order takes the new name first, in the old one's place or last in its new parent: a chat
    // moved there before would add it at the end, and other devices would see the folder jump.
    const shared = sharesFolderOrder(state.health)
    if (shared && !await setFolderOrder(renamed, scope.profileGeneration)) return
    const chats = state.sessions
      // The welcome chat is local-only; the server has no record to update.
      .filter(session => !isWelcomeSession(session.id) && folderIsWithin(session.folder?.trim() || 'General', from))
      .map(session => updateSession(session.id, { folder: renamedFolder(session.folder?.trim() || 'General', from, to) }, scope.profileGeneration))
    const tabs = state.surfaces
      .filter(surface => folderIsWithin(surface.folder, from))
      .map(surface => updateSurface(surface.id, { folder: renamedFolder(surface.folder, from, to) }, scope.profileGeneration))
    const [movedChats, movedTabs] = await Promise.all([Promise.all(chats), Promise.all(tabs)])
    // A chat or tab that was not renamed still holds the old folder, so this device's order and the collapsed folders
    // keep it; updateSession/updateSurface has shown the error.
    if (!profileScopeIsCurrent(scope) || !movedChats.every(Boolean) || !movedTabs.every(Boolean)) return
    // load-bearing: renamed first, the folder subscriber re-adds the old name from a chat not yet moved.
    if (!shared) void setFolderOrder(renamed, scope.profileGeneration)
    // Read now: the chats were being renamed meanwhile. A collapsed folder the renamed one is now within is
    // expanded, so the folder shows where it went.
    const collapsedNow = useAppStore.getState().collapsedFolders
    const collapsedAfter = collapsedNow
      .map(entry => folderIsWithin(entry, from) ? renamedFolder(entry, from, to) : entry)
      .filter(entry => folderPath(entry) === folderPath(to) || !folderIsWithin(to, entry))
    if (collapsedAfter.join('\n') !== collapsedNow.join('\n')) setCollapsedFolders(collapsedAfter, scope.profileGeneration)
  }
  const renameFolder = (folder: string) => {
    const scope = profileScope
    if (!profileScopeIsCurrent(scope)) return
    dismissSearchKeyboard()
    void promptText({
      title: 'Rename folder',
      message: `Chats in “${folder}” move to the new name.`,
      initialValue: folderOwnName(folder),
      confirmLabel: 'Rename',
      placeholder: 'Folder name',
    }).then(value => {
      // The prompt edits the folder's own name; its parent stays.
      if (profileScopeIsCurrent(scope) && folderSegments(value ?? '').length) void renameFolderTo(scope, folder, folderPathIn(folderParent(folder), value ?? ''))
    })
  }
  const deleteFolder = (folder: string) => {
    const scope = profileScope
    if (!profileScopeIsCurrent(scope)) return
    // Deleting a folder deletes its subfolders too.
    const others = folders.filter(entry => !folderIsWithin(entry, folder))
    // All their chats move to the deleted folder's parent, in the spelling the list has for it. A top-level folder
    // has none: its chats fall back to General, then to the first remaining folder. Deleting General while it is
    // the only folder leaves its chats nowhere to go.
    const parent = folderParent(folder)
    const destination = parent === null
      ? others.includes('General') ? 'General' : others.length ? others[0] : folder === 'General' ? null : 'General'
      : others.find(entry => folderPath(entry) === parent) ?? parent
    const moving = sessions.filter(session => !isWelcomeSession(session.id) && folderIsWithin(session.folder?.trim() || 'General', folder))
    const movingTabs = surfaces.filter(surface => folderIsWithin(surface.folder, folder))
    if (!destination && (moving.length || movingTabs.length)) {
      Alert.alert('Create another folder first', `The chats and tabs in “${folder}” need somewhere to go.`)
      return
    }
    void Promise.all([
      Promise.all(destination ? moving.map(session => updateSession(session.id, { folder: destination }, scope.profileGeneration)) : []),
      Promise.all(destination ? movingTabs.map(surface => updateSurface(surface.id, { folder: destination }, scope.profileGeneration)) : []),
    ]).then(([movedChats, movedTabs]) => {
      // A chat or tab that did not move still holds the folder, so the order keeps it; updateSession/updateSurface has shown the error.
      if (!profileScopeIsCurrent(scope) || !movedChats.every(Boolean) || !movedTabs.every(Boolean)) return
      void setFolderOrder(others, scope.profileGeneration)
      // Read now: the chats were being moved meanwhile.
      const collapsedNow = useAppStore.getState().collapsedFolders
      if (collapsedNow.some(entry => folderIsWithin(entry, folder))) setCollapsedFolders(collapsedNow.filter(entry => !folderIsWithin(entry, folder)), scope.profileGeneration)
    })
  }
  // A long press lifts a row for dragging; letting go where it started opens its
  // actions menu instead, so a long press still reaches every chat and folder action.
  const liftedMenu = useRef<(() => void) | null>(null)
  // Holds the dropped order until the store catches up, so the row does not jump
  // back while the server applies the move; newer rows (the server's answer, a
  // collapse) replace it.
  // load-bearing: draggable-flatlist clears a dropped row's offset only when the
  // data's key order changes, so a refused drop must show its order once, then
  // the old one again, or the row stays drawn where it was let go.
  const [dropped, setDropped] = useState<{ base: Row[]; data: Row[]; refused: boolean } | null>(null)
  const listData = dropped?.base === rows ? dropped.data : rows
  useEffect(() => {
    // After the refused order has rendered; undoing it in the same batch would
    // leave the key order unchanged.
    if (!dropped?.refused) return
    const undo = setImmediate(() => setDropped(null))
    return () => clearImmediate(undo)
  }, [dropped])
  const lift = (openMenu: () => void, drag: () => void) => {
    // Search results are filtered and re-sorted; there is no order to change.
    if (query.trim()) { openMenu(); return }
    liftedMenu.current = openMenu
    drag()
  }
  const startHandleDrag = (drag: () => void) => {
    if (query.trim()) return
    dismissSearchKeyboard()
    liftedMenu.current = null
    drag()
  }
  const onDragEnd = ({ data, from, to }: DragEndParams<Row>) => {
    const openMenu = liftedMenu.current
    liftedMenu.current = null
    if (from === to) { openMenu?.(); return }
    const moved = data[to]
    if (moved.kind === 'surface') {
      // A tab reorders among the tabs (the server keeps their order) and moves to the folder
      // whose header is above its drop; the chat rows between only decide that folder.
      let index = to - 1
      while (index >= 0 && data[index].kind !== 'header') index -= 1
      const header = data[index]
      const folder = header?.kind === 'header' && !['Pinned', 'Archived'].includes(header.folder) ? header.folder : null
      const ids = data.flatMap(row => row.kind === 'surface' ? [row.surface.id] : [])
      const orderChanged = ids.join('\n') !== surfaces.map(surface => surface.id).join('\n')
      const folderChanged = folder !== null && folder !== moved.surface.folder
      const accepted = profileScopeIsCurrent(profileScope) && folder !== null && (orderChanged || folderChanged)
      setDropped({ base: rows, data, refused: !accepted })
      if (!accepted) return
      void (async () => {
        if (folderChanged) {
          const movedOk = await updateSurface(moved.surface.id, { folder }, profileScope.profileGeneration)
          if (!movedOk) return
        }
        if (orderChanged) await reorderSurfaces(ids, profileScope.profileGeneration)
      })().finally(() => setDropped(current => current?.data === data ? null : current))
      return
    }
    if (moved.kind === 'group') {
      setDropped({ base: rows, data, refused: true })
      return
    }
    // Chat and folder drops are judged without the tab or group rows, which sit after the chats of a folder.
    const chatRows = data.filter((row): row is Exclude<Row, { kind: 'surface' } | { kind: 'group' }> => row.kind !== 'surface' && row.kind !== 'group')
    // A drop made while the server changed is refused (and drawn back) like any other.
    const drop = profileScopeIsCurrent(profileScope) ? resolveSidebarDrop(chatRows, chatRows.indexOf(moved), sessions, folders, sharesFolderOrder(health)) : null
    setDropped({ base: rows, data, refused: !drop })
    if (!drop) return
    // A folder order the server refuses is drawn back like a refused chat move.
    void (drop.kind === 'folder-order'
      ? setFolderOrder(drop.order, profileScope.profileGeneration)
      : drop.kind === 'reorder'
        ? reorder(drop.sessionId, drop.targetId, drop.placement, profileScope.profileGeneration, drop.targetFolder)
        : updateSession(drop.sessionId, { folder: drop.folder, pinned: false, archived: false }, profileScope.profileGeneration)
    ).finally(() => setDropped(current => current?.data === data ? null : current))
  }

  return (
    <View style={[styles.root, { backgroundColor: colors.background, borderColor: colors.border }]}>
      <View style={styles.titleRow}>
        <Text style={[styles.title, { color: colors.text }]}>AgentsDock</Text>
      </View>
      <View style={styles.actions}>
        <IconButton icon={RefreshCw} disabled={workspaceAdopting || needsServerSetup} onPress={() => { dismissSearchKeyboard(); if (profileScopeIsCurrent(profileScope)) void refreshSessions(profileScope.profileGeneration) }} label="Refresh chats" />
        <IconButton icon={FolderPlus} disabled={workspaceAdopting || needsServerSetup} onPress={() => createFolder(null)} label="New folder" />
        <IconButton icon={Undo2} disabled={workspaceAdopting || needsServerSetup} onPress={() => { dismissSearchKeyboard(); if (profileScopeIsCurrent(profileScope)) onResumeChat() }} label="Resume chat" testID="sidebar-resume-chat" />
        <IconButton icon={Plus} disabled={workspaceAdopting || needsServerSetup} onPress={onNewChat} label="New chat" testID="sidebar-new-chat" />
        <IconButton icon={Settings} disabled={workspaceAdopting} onPress={() => { if (profileScopeIsCurrent(profileScope)) onSettings() }} label="Settings" testID="sidebar-settings" />
      </View>
      <View style={styles.serverSelector}><ServerProfileSelector
          profiles={profiles}
          activeProfileId={activeProfileId}
          switchingProfileId={switchingProfileId}
          onSelectProfile={profileId => { dismissSearchKeyboard(); return profileScopeCanNavigate(profileScope) ? onSwitchServer(profileId) : Promise.resolve(false) }}
          onManageServers={() => { if (profileScopeCanNavigate(profileScope)) onManageServers() }}
        /></View>
      {TEAM_NETWORK_UI_ENABLED && !needsServerSetup ? <Pressable
        testID="sidebar-team-network"
        accessibilityRole="button"
        accessibilityLabel="Open Team Network"
        accessibilityState={{ disabled: workspaceAdopting || Boolean(switchingProfileId) }}
        disabled={workspaceAdopting || Boolean(switchingProfileId)}
        onPress={() => { dismissSearchKeyboard(); if (profileScopeCanNavigate(profileScope)) onTeamNetwork() }}
        style={({ pressed }) => [styles.teamNetworkButton, { backgroundColor: colors.raised, borderColor: colors.border, opacity: workspaceAdopting || switchingProfileId ? 0.4 : pressed ? 0.68 : 1 }]}
      ><Network size={16} color={colors.blue} /><Text style={[styles.teamNetworkButtonText, { color: colors.text }]}>Team Network</Text><ChevronRight size={15} color={colors.muted} /></Pressable> : null}
      {needsServerSetup ? <Pressable
        testID="sidebar-setup-server"
        accessibilityRole="button"
        accessibilityLabel="Set up your server"
        onPress={() => { if (profileScopeCanNavigate(profileScope)) onSetupServer() }}
        style={({ pressed }) => [styles.setupBanner, { backgroundColor: colors.blue, opacity: pressed ? 0.85 : 1 }]}
      >
        <Server size={16} color="white" />
        <Text style={[styles.setupBannerText, { color: colors.textOnAccent }]}>Set up your server</Text>
      </Pressable> : null}
      <View
        style={[styles.search, { backgroundColor: colors.raised, borderColor: colors.border }]}
      >
        <Search size={16} color={colors.muted} />
        <TextInput
          ref={searchInput}
          value={query}
          onChangeText={handleSearchChange}
          editable={!workspaceAdopting && !switchingProfileId}
          placeholder={workspaceAdopting ? 'Preparing server workspace…' : 'Search chats and history'}
          placeholderTextColor={colors.muted}
          autoCorrect={false}
          accessibilityLabel="Search chats and history"
          testID="sidebar-search-input"
          returnKeyType="search"
          submitBehavior="blurAndSubmit"
          onSubmitEditing={dismissSearchKeyboard}
          style={[styles.searchInput, { color: colors.text }]}
        />
        {!needsServerSetup && searchBusy ? <Text style={{ color: colors.muted }}>…</Text> : null}
      </View>
      {!needsServerSetup && searchError && serverSearchQuery(query) ? <View accessibilityRole="alert" style={styles.searchError}>
        <Text style={[styles.searchErrorText, { color: colors.red }]}>History search failed.</Text>
        <Pressable
          accessibilityRole="button"
          accessibilityLabel="Retry history search"
          testID="sidebar-search-retry"
          onPress={retrySearch}
          style={({ pressed }) => [styles.searchRetry, { borderColor: colors.red, opacity: pressed ? 0.6 : 1 }]}
        ><Text style={[styles.searchRetryText, { color: colors.red }]}>Retry</Text></Pressable>
      </View> : null}
      {handoverNotice ? <View testID="sidebar-handover-notice" accessibilityRole="alert" style={[styles.handoverNotice, { backgroundColor: colors.raised, borderColor: colors.border }]}>
        <CheckCircle2 size={15} color={colors.green} />
        <Text style={[styles.handoverNoticeText, { color: colors.text }]}>{handoverNotice.message}</Text>
        <Pressable accessibilityRole="button" accessibilityLabel="Dismiss handover notice" onPress={() => setHandoverNotice(null)} hitSlop={8}><X size={14} color={colors.muted} /></Pressable>
      </View> : null}
      <DraggableFlatList
        pointerEvents={workspaceAdopting ? 'none' : 'auto'}
        data={listData}
        extraData={listState}
        keyExtractor={item => item.key}
        onDragEnd={onDragEnd}
        // Dragged away, even if brought back: letting go is a move, not a menu request.
        onPlaceholderIndexChange={() => { liftedMenu.current = null }}
        // The library's wrapper view does not shrink by default; without this the list
        // runs past the sidebar and its last rows and footer cannot be reached.
        containerStyle={styles.listContainer}
        keyboardDismissMode="on-drag"
        keyboardShouldPersistTaps="handled"
        alwaysBounceVertical={Platform.OS === 'ios'}
        onScrollBeginDrag={() => { noteUserScroll(); dismissSearchKeyboard() }}
        contentContainerStyle={styles.list}
        renderItem={({ item, drag }) => {
          // A subfolder's header, chats, groups and tabs are indented by its depth. Pinned and Archived are top-level sections.
          const folder = item.kind === 'header' ? item.folder : item.kind === 'surface' ? item.surface.folder : item.kind === 'group' ? (item.group.folder || 'General') : sessionSection(item.session)
          return <ScaleDecorator activeScale={1.03}><View style={{ marginLeft: SUBFOLDER_INDENT * folderSegments(folder).slice(1).length }}>{item.kind === 'header' ? <FolderHeader
          item={item}
          status={query.trim() ? [] : folderStatusKinds(item.sessions, active)}
          profileScope={profileScope}
          collapsed={collapsed.has(item.folder)}
          backends={chatBackends}
          geminiError={geminiError}
          groupChatsAvailable={health?.capabilities?.group_chats_v1?.available === true}
          folders={folders}
          canMoveUp={Boolean(folderNeighbor(item.folder, 'up'))}
          canMoveDown={Boolean(folderNeighbor(item.folder, 'down'))}
          onDismissKeyboard={dismissSearchKeyboard}
          onLift={openMenu => lift(openMenu, drag)}
          onToggle={() => {
            if (!profileScopeIsCurrent(profileScope)) return
            if (item.folder === 'Archived') { setArchivedExpanded(expanded => !expanded); return }
            const next = new Set(collapsed)
            next.delete('Archived')
            if (next.has(item.folder)) next.delete(item.folder)
            else next.add(item.folder)
            setCollapsedFolders([...next], profileScope.profileGeneration)
          }}
          onMove={direction => moveFolder(item.folder, direction)}
          onNewChat={backend => onNewChatIn(item.folder, backend)}
          onNewSurface={kind => onNewSurfaceIn(item.folder, kind)}
          onNewGroupChat={() => onNewGroupChatIn?.(item.folder)}
          onNewSubfolder={() => createFolder(item.folder)}
          onRename={() => renameFolder(item.folder)}
          onMoveTo={destination => { void renameFolderTo(profileScope, item.folder, folderPathIn(destination, folderOwnName(item.folder))) }}
          onDelete={() => deleteFolder(item.folder)}
        /> : item.kind === 'group' ? <GroupChatRow
          group={item.group}
          profileScope={profileScope}
          selected={selectedGroupChatId === item.group.id}
          folders={folders}
          onDismissKeyboard={dismissSearchKeyboard}
          onLift={openMenu => lift(openMenu, drag)}
          onPress={() => {
            dismissSearchKeyboard()
            void selectGroupChat(item.group.id, profileScope.profileGeneration)
            onOpenChat?.()
          }}
          promptText={promptText}
        /> : item.kind === 'surface' ? <SurfaceRow
          surface={item.surface}
          onLift={openMenu => lift(openMenu, drag)}
          onDragStart={() => startHandleDrag(drag)}
          profileScope={profileScope}
          selected={selectedSurfaceId === item.surface.id}
          onDismissKeyboard={dismissSearchKeyboard}
          onPress={() => {
            dismissSearchKeyboard()
            selectSurface(item.surface.id)
            onOpenChat?.()
          }}
          promptText={promptText}
        /> : (() => {
          const { previousId, nextId } = reorderNeighbors.get(item.session.id) ?? { previousId: null, nextId: null }
          return <SessionRow
            session={item.session}
            profileScope={profileScope}
            selected={selected === item.session.id && !selectedSurfaceId && !selectedGroupChatId}
            running={active.has(item.session.id)}
            searchSnippet={item.searchResult?.snippet}
            opening={openingSearchResultId === item.searchResult?.event_id}
            folders={folders}
            canMoveUp={Boolean(previousId)}
            canMoveDown={Boolean(nextId)}
            onMoveUp={() => { if (previousId && sessionScopeIsCurrent(profileScope, item.session.id)) void reorder(item.session.id, previousId, 'before', profileScope.profileGeneration) }}
            onMoveDown={() => { if (nextId && sessionScopeIsCurrent(profileScope, item.session.id)) void reorder(item.session.id, nextId, 'after', profileScope.profileGeneration) }}
            onHandover={() => openHandoverPicker(item.session)}
            onDismissKeyboard={dismissSearchKeyboard}
            onLift={openMenu => lift(openMenu, drag)}
            onDragStart={() => startHandleDrag(drag)}
            onPress={() => {
              openSessionRow(item.session, item.searchResult)
            }}
            promptText={promptText}
          />
        })()}</View></ScaleDecorator>
        }}
      />
      <View style={[styles.footer, { borderColor: colors.border, minHeight: 34 + insets.bottom, paddingBottom: insets.bottom }]}>
        <Text style={{ color: colors.muted, fontSize: 10 }}>{chatCount} {chatCount === 1 ? 'chat' : 'chats'}</Text>
        <View style={{ flex: 1 }} />
        {waitingSessionCount ? <>
          <View style={[styles.footerDot, { backgroundColor: colors.orange }]} />
          <Text style={{ color: colors.orange, fontSize: 10, fontWeight: '700' }}>{waitingSessionCount} waiting</Text>
        </> : null}
        <View style={[styles.footerDot, { backgroundColor: active.size ? colors.green : colors.muted }]} />
        <Text style={{ color: colors.muted, fontSize: 10 }}>{active.size} active</Text>
      </View>
      {textPromptDialog}
      <ChatTargetPicker
        visible={Boolean(handoverSource)}
        mode="handover"
        sourceTitle={liveHandoverSource?.title || handoverSource?.title || ''}
        errorNotice={handoverError}
        sendingTarget={handoverSendingTarget}
        crossServer={crossServerTargets}
        width={width}
        query={handoverQuery}
        sourceSessionId={handoverSource?.id ?? ''}
        supportedTargetBackends={supportedHandoverBackends}
        references={EMPTY_HANDOVER_REFERENCES}
        requestReplySupported={false}
        referenceLimitReached={false}
        newAgentSupported={false}
        onQueryChange={value => { setHandoverQuery(value); setHandoverError(null) }}
        onTeamNetwork={() => {}}
        onSelect={selectHandoverTarget}
        onSelectCrossServer={selectCrossServerHandoverTarget}
        onCreateNewAgent={() => false}
        onClose={closeHandoverPicker}
        onDidDismiss={() => {}}
      />
    </View>
  )
}

// The status dots a folder header shows for its chats, one per kind present, highest priority
// first, so a collapsed folder still says where to look. Computed at render, not in the rows
// memo: `active` changes on every health poll and the rows' identity holds a dropped order.
function folderStatusKinds(sessions: Session[], active: ReadonlySet<string>): FolderStatusKind[] {
  const kinds = new Set<FolderStatusKind>()
  for (const session of sessions) {
    if (sessionNeedsProviderInteraction(session)) kinds.add('waiting')
    if (active.has(session.id)) kinds.add('running')
    if (isUnread(session)) kinds.add('unread')
  }
  return (['waiting', 'running', 'unread'] as const).filter(kind => kinds.has(kind))
}
const FOLDER_STATUS_LABEL: Record<FolderStatusKind, string> = { waiting: 'waiting for you', running: 'agent running', unread: 'unread messages' }

function FolderHeader({ item, status, profileScope, collapsed, backends, geminiError, groupChatsAvailable, folders, canMoveUp, canMoveDown, onDismissKeyboard, onLift, onToggle, onMove, onNewChat, onNewSurface, onNewGroupChat, onNewSubfolder, onRename, onMoveTo, onDelete }: {
  item: Extract<Row, { kind: 'header' }>
  status: FolderStatusKind[]
  profileScope: ProfileScope
  collapsed: boolean
  backends: Backend[]
  geminiError: string | null
  groupChatsAvailable: boolean
  folders: string[]
  canMoveUp: boolean
  canMoveDown: boolean
  onDismissKeyboard: () => void
  onLift: (openMenu: () => void) => void
  onToggle: () => void
  onMove: (direction: 'up' | 'down') => void
  onNewChat: (backend: Backend) => void
  onNewSurface: (kind: SurfaceKind) => void
  onNewGroupChat: () => void
  onNewSubfolder: () => void
  onRename: () => void
  /** null: to the top level. */
  onMoveTo: (destination: string | null) => void
  onDelete: () => void
}) {
  const colors = usePalette()
  const menu = useRef<MenuComponentRef>(null)
  // Pinned and Archived are virtual sections: no chat can be created in them.
  const hasMenu = !['Pinned', 'Archived'].includes(item.folder)
  const runAction = (id: string) => {
    if (!profileScopeIsCurrent(profileScope)) return
    const backend = backends.find(value => id === `new:${value}`)
    if (backend) onNewChat(backend)
    else if (id === 'gemini-unavailable' && geminiError) Alert.alert(backendLabel('gemini'), geminiError)
    else if (id === 'new-terminal') onNewSurface('terminal')
    else if (id === 'new-browser') onNewSurface('browser')
    else if (id === 'new-group-chat') onNewGroupChat()
    else if (id === 'new-subfolder') onNewSubfolder()
    else if (id === 'rename') onRename()
    else if (id === 'move-top') onMoveTo(null)
    else if (id.startsWith('move-into:')) onMoveTo(decodeURIComponent(id.slice(10)))
    else if (id === 'move-up') onMove('up')
    else if (id === 'move-down') onMove('down')
    else if (id === 'delete') onDelete()
  }
  // Move Folder To offers every folder except the folder, its subfolders and its parent, where it already is.
  const parent = folderParent(item.folder)
  const destinations = folders.filter(folder => folder !== parent && !folderIsWithin(folder, item.folder))
  // Move is hidden at the edges, not disabled.
  const actions: MenuAction[] = [
    ...backends.map(backend => ({ id: `new:${backend}`, title: `New ${backendLabel(backend)} chat`, image: 'plus' } satisfies MenuAction)),
    ...(geminiError ? [{ id: 'gemini-unavailable', title: `New ${backendLabel('gemini')} chat · Unavailable`, image: 'plus' } satisfies MenuAction] : []),
    { id: 'new-terminal', title: 'New Terminal', image: 'terminal' },
    { id: 'new-browser', title: 'New Browser', image: 'globe' },
    ...(groupChatsAvailable ? [{ id: 'new-group-chat', title: 'New Group Chat', image: 'person.3' } satisfies MenuAction] : []),
    { id: 'new-subfolder', title: 'New Subfolder', image: 'folder.badge.plus' },
    { id: 'rename', title: 'Rename Folder', image: 'pencil' },
    ...(parent !== null || destinations.length ? [{ id: 'move-to', title: 'Move Folder To', image: 'folder', subactions: [
      ...(parent !== null ? [{ id: 'move-top', title: 'Top Level' } satisfies MenuAction] : []),
      ...destinations.map(folder => ({ id: `move-into:${encodeURIComponent(folder)}`, title: folder } satisfies MenuAction)),
    ] } satisfies MenuAction] : []),
    ...(canMoveUp ? [{ id: 'move-up', title: 'Move Folder Up', image: 'arrow.up' } satisfies MenuAction] : []),
    ...(canMoveDown ? [{ id: 'move-down', title: 'Move Folder Down', image: 'arrow.down' } satisfies MenuAction] : []),
    { id: 'delete', title: 'Delete Folder', image: 'trash', attributes: { destructive: true } },
  ]
  const header = <Pressable
    accessibilityRole="button"
    accessibilityLabel={`${collapsed ? 'Expand' : 'Collapse'} ${item.title}${status.length ? `, ${status.map(kind => FOLDER_STATUS_LABEL[kind]).join(', ')}` : ''}`}
    accessibilityHint={hasMenu ? 'Long press for folder actions.' : undefined}
    onPress={() => { onDismissKeyboard(); onToggle() }}
    onLongPress={!hasMenu ? undefined : () => onLift(() => menu.current?.show())}
    delayLongPress={350}
    style={[styles.header, hasMenu && styles.headerInShell]}
  >
    {collapsed ? <ChevronRight size={13} color={colors.muted} /> : <ChevronDown size={13} color={colors.muted} />}
    <Text style={[styles.headerText, { color: colors.muted }]}>{item.title}</Text>
    {status.map(kind => <View key={kind} style={[styles.headerStatusDot, { backgroundColor: kind === 'waiting' ? colors.orange : kind === 'running' ? colors.green : colors.blue }]} />)}
    <Text style={[styles.count, { color: colors.muted }]}>{item.count}</Text>
  </Pressable>
  if (!hasMenu) return header
  return <View style={styles.folderHeaderShell}>{header}<MenuView ref={menu} testID={`folder-actions-${item.folder}`} title={item.title} actions={actions} onPressAction={event => runAction(event.nativeEvent.event)} style={styles.menuAnchor}><View style={styles.menuAnchorContent} /></MenuView></View>
}

function SessionRow({ session, profileScope, selected, running, searchSnippet, opening, folders, canMoveUp, canMoveDown, onMoveUp, onMoveDown, onHandover, onDismissKeyboard, onLift, onDragStart, onPress, promptText }: {
  session: Session
  profileScope: ProfileScope
  selected: boolean
  running: boolean
  searchSnippet?: string
  opening: boolean
  folders: string[]
  canMoveUp: boolean
  canMoveDown: boolean
  onMoveUp: () => void
  onMoveDown: () => void
  onHandover: () => void
  onDragStart: () => void
  onDismissKeyboard: () => void
  onLift: (openMenu: () => void) => void
  onPress: () => void
  promptText: (options: TextPromptOptions) => Promise<string | null>
}) {
  const colors = usePalette()
  const welcome = isWelcomeSession(session.id)
  const unread = isUnread(session)
  const waiting = sessionNeedsProviderInteraction(session)
  const pendingInteractionCount = sessionPendingInteractionCount(session)
  const waitingProviderName = session.backend === 'claude' ? 'Claude' : 'Codex'
  const activityDate = formatChatDateTime(session.latest_event_at ?? session.updated_at ?? session.created_at)
  const markRead = useAppStore(state => state.markRead)
  const markUnread = useAppStore(state => state.markUnread)
  const runtime = useAppStore(state => state.runtime)
  const update = useAppStore(state => state.updateSession)
  const fork = useAppStore(state => state.forkSession)
  const reloadHistory = useAppStore(state => state.reloadHistory)
  const remove = useAppStore(state => state.deleteSession)
  const reloadable = session.backend === 'claude' || session.backend === 'codex'
  const menu = useRef<MenuComponentRef>(null)

  const requestRename = () => {
    const scope = profileScope
    if (!sessionScopeIsCurrent(scope, session.id)) return
    onDismissKeyboard()
    void promptText({
      title: 'Rename Chat',
      initialValue: session.title,
      confirmLabel: 'Rename',
      placeholder: 'Chat name',
    }).then(value => {
      if (!sessionScopeIsCurrent(scope, session.id)) return
      const name = value?.trim()
      if (name && name !== session.title) void update(session.id, { title: name }, scope.profileGeneration)
    })
  }
  const confirmDelete = () => {
    const scope = profileScope
    if (!sessionScopeIsCurrent(scope, session.id)) return
    Alert.alert('Delete chat?', `“${session.title}” and its AgentsDock history will be removed. Provider history is not deleted.`, [
      { text: 'Cancel', style: 'cancel' },
      { text: 'Delete chat', style: 'destructive', onPress: () => {
        if (!sessionScopeIsCurrent(scope, session.id)) return
        void remove(session.id, scope.profileGeneration)
      } },
    ])
  }
  const confirmReloadHistory = () => {
    const scope = profileScope
    if (!sessionScopeIsCurrent(scope, session.id)) return
    Alert.alert('Reload history from the provider transcript?', 'Messages that history sync added after this chat\'s first turn are removed, then the chat syncs again from the provider transcript. Turns run in this chat are kept.', [
      { text: 'Cancel', style: 'cancel' },
      { text: 'Reload', style: 'destructive', onPress: () => {
        if (!sessionScopeIsCurrent(scope, session.id)) return
        void reloadHistory(session.id, scope.profileGeneration)
      } },
    ])
  }
  const runAction = (id: string) => {
    if (!sessionScopeIsCurrent(profileScope, session.id)) return
    if (id === 'read-state') void (unread ? markRead(session.id, profileScope.profileGeneration) : markUnread(session.id, profileScope.profileGeneration))
    else if (id === 'rename') requestRename()
    else if (id === 'copy-session-id') void (async () => {
      const scope = profileScope
      try {
        // The chat list carries no provider IDs, and an ID the app stored earlier can predate a rewind
        // that changed it, so the current one is read from the server.
        const current = (await client.sessionsWithProviderIds()).find(candidate => candidate.id === session.id)
        if (!sessionScopeIsCurrent(scope, session.id)) return
        const value = current && providerSessionId(current)
        if (!value) {
          Alert.alert('Copy Session ID', 'This chat has no session ID yet.')
          return
        }
        await Clipboard.setStringAsync(value)
        if (sessionScopeIsCurrent(scope, session.id)) AccessibilityInfo.announceForAccessibility('Session ID copied')
      } catch (cause) {
        if (sessionScopeIsCurrent(scope, session.id)) Alert.alert('Could not copy session ID', cause instanceof Error ? cause.message : String(cause))
      }
    })()
    else if (id === 'handover') onHandover()
    else if (id === 'cancel-handover-archive') void update(session.id, { handover_and_archive: false }, profileScope.profileGeneration)
    else if (id === 'fork') void fork(session.id, profileScope.profileGeneration)
    else if (id === 'reload-history') confirmReloadHistory()
    else if (id === 'move-up') onMoveUp()
    else if (id === 'move-down') onMoveDown()
    else if (id === 'pin') void update(session.id, { pinned: !session.pinned }, profileScope.profileGeneration)
    else if (id === 'archive') void update(session.id, { archived: !session.archived }, profileScope.profileGeneration)
    else if (id === 'delete') confirmDelete()
    else if (id.startsWith('folder:')) void update(session.id, { folder: decodeURIComponent(id.slice(7)), pinned: false }, profileScope.profileGeneration)
  }
  const folderActions: MenuAction[] = folders.map(folder => ({
    id: `folder:${encodeURIComponent(folder)}`,
    title: folder,
    state: !session.pinned && (session.folder?.trim() || 'General') === folder ? 'on' : 'off',
  }))
  const actions: MenuAction[] = [
    { id: 'read-state', title: unread ? 'Mark as Read' : 'Mark as Unread', image: unread ? 'envelope.open' : 'envelope.badge' },
    { id: 'rename', title: 'Rename Chat', image: 'pencil' },
    { id: 'copy-session-id', title: 'Copy Session ID', image: 'doc.on.doc' },
    { id: 'primary-actions', title: '', displayInline: true, subactions: [
      ...(!session.archived ? [{ id: 'handover', title: 'Handover to…', image: 'arrowshape.turn.up.right' } satisfies MenuAction] : []),
      ...(!session.archived && session.handover_and_archive ? [{ id: 'cancel-handover-archive', title: 'Cancel handover & archive', image: 'archivebox' } satisfies MenuAction] : []),
      { id: 'fork', title: 'Fork Chat', image: 'arrow.triangle.branch' } satisfies MenuAction,
      ...(reloadable ? [{ id: 'reload-history', title: 'Reload History…', image: 'clock.arrow.circlepath' } satisfies MenuAction] : []),
      { id: 'move-up', title: 'Move Up', image: 'arrow.up', attributes: { disabled: !canMoveUp } },
      { id: 'move-down', title: 'Move Down', image: 'arrow.down', attributes: { disabled: !canMoveDown } },
    ] },
    ...(session.archived ? [] : [
      { id: 'pin', title: session.pinned ? 'Unpin Chat' : 'Pin Chat', image: session.pinned ? 'pin.slash' : 'pin' } satisfies MenuAction,
      { id: 'move-folder', title: 'Move to Folder', image: 'folder', subactions: folderActions } satisfies MenuAction,
    ]),
    { id: 'archive', title: session.archived ? 'Unarchive Chat' : 'Archive Chat', image: 'archivebox' },
    { id: 'delete', title: 'Delete Chat', image: 'trash', attributes: { destructive: true } },
  ]
  const pressableRow = (
    <Pressable
      testID={`chat-row-${session.id}`}
      accessibilityRole="button"
      accessibilityLabel={session.title}
      accessibilityHint={welcome ? 'Tap to open the local setup guide.' : 'Tap to open. Long press for chat actions.'}
      accessibilityState={{ selected, disabled: opening }}
      disabled={opening}
      delayLongPress={350}
      onLongPress={welcome ? undefined : () => onLift(() => menu.current?.show())}
      onPress={() => {
        if (!sessionScopeIsCurrent(profileScope, session.id)) return
        onPress()
      }}
      style={({ pressed }) => [styles.session, styles.sessionInShell, {
        backgroundColor: selected ? colors.selected : pressed ? colors.raised : colors.background,
        borderColor: 'transparent',
      }]}
    >
      {selected ? <View pointerEvents="none" style={[styles.selectedIndicator, { backgroundColor: colors.blue }]} /> : null}
      <View style={styles.backendStatus}>{welcome ? <Image source={require('../../assets/icon.png')} resizeMode="contain" style={{ width: 22, height: 22, borderRadius: 5 }} /> : <BackendMark backend={session.backend} size={22} />}</View>
      <View style={styles.sessionText}>
        <View style={styles.sessionTitleRow}>
          <Text style={[styles.sessionTitle, { color: colors.text, flexShrink: 1 }]} numberOfLines={1}>{session.title}</Text>
          {!session.archived && session.handover_and_archive ? (
            <View testID={`chat-handover-badge-${session.id}`} style={[styles.handoverBadge, { backgroundColor: colors.raised, borderColor: colors.border }]}>
              <Text style={[styles.handoverBadgeText, { color: colors.blue }]}>Handover & archive</Text>
            </View>
          ) : null}
        </View>
        <View style={styles.sessionMetaRow}>
          <Text style={[styles.sessionMeta, { color: unread ? colors.blue : colors.muted }]} numberOfLines={1}>
            {welcome ? 'Local setup guide' : (searchSnippet || (waiting ? `${runtimeSummary(session, runtime)} · waiting for you` : running ? `${runtimeSummary(session, runtime)} · running` : unread ? `${runtimeSummary(session, runtime)} · new` : runtimeSummary(session, runtime)))}
          </Text>
          {activityDate ? <Text style={[styles.sessionDate, { color: colors.muted }]} numberOfLines={1}>{activityDate}</Text> : null}
        </View>
      </View>
      {waiting ? <View
        accessibilityLabel={`${pendingInteractionCount} ${waitingProviderName} ${pendingInteractionCount === 1 ? 'request' : 'requests'} waiting for you`}
        style={[styles.waitingBadge, { backgroundColor: colors.orange }]}
      ><Text style={[styles.waitingBadgeText, { color: colors.textOnAccent }]}>{pendingInteractionCount > 9 ? '9+' : pendingInteractionCount}</Text></View> : (running || unread) ? <View
        accessibilityLabel={running ? 'Agent running' : 'Unread messages'}
        style={[styles.trailingStatusDot, { backgroundColor: running ? colors.green : colors.blue }]}
      /> : null}
      {welcome ? null : <DragHandle onDragStart={onDragStart} />}
    </Pressable>
  )
  // The chat identity is always a plain native Pressable. Wrapping the entire
  // Android row in Compose MenuView + ReanimatedSwipeable lets their gesture
  // hosts retain the touch after returning from a chat, making every row look
  // dead. The menu is anchored to a zero-width sibling at the row's
  // trailing edge and opened from the row's own long press instead.
  if (welcome) return pressableRow
  return <View style={styles.sessionShell}>{pressableRow}<MenuView ref={menu} testID={`chat-actions-${session.id}`} title={session.title} actions={actions} onPressAction={event => runAction(event.nativeEvent.event)} style={styles.menuAnchor}><View style={styles.menuAnchorContent} /></MenuView></View>
}

function GroupChatRow({ group, profileScope, selected, folders, onDismissKeyboard, onLift, onPress, promptText }: {
  group: GroupChat
  profileScope: ProfileScope
  selected: boolean
  folders: string[]
  onDismissKeyboard: () => void
  onLift: (openMenu: () => void) => void
  onPress: () => void
  promptText: (options: TextPromptOptions) => Promise<string | null>
}) {
  const colors = usePalette()
  const updateGroupChat = useAppStore(state => state.updateGroupChat)
  const deleteGroupChat = useAppStore(state => state.deleteGroupChat)
  const menu = useRef<MenuComponentRef>(null)
  const destinations = folders.filter(folder => folder !== (group.folder || 'General'))
  const actions: MenuAction[] = [
    { id: 'rename', title: 'Rename Group Chat', image: 'pencil' },
    ...(destinations.length ? [{
      id: 'move',
      title: 'Move to Folder',
      image: 'folder',
      subactions: destinations.map(folder => ({ id: `move:${encodeURIComponent(folder)}`, title: folder } satisfies MenuAction)),
    } satisfies MenuAction] : []),
    { id: 'delete', title: 'Delete Group Chat', image: 'trash', attributes: { destructive: true } },
  ]
  const runAction = (id: string) => {
    if (!profileScopeIsCurrent(profileScope)) return
    if (id === 'rename') {
      onDismissKeyboard()
      void promptText({
        title: 'Rename Group Chat',
        initialValue: group.title,
        confirmLabel: 'Rename',
        placeholder: 'Group chat title',
      }).then(value => {
        const next = value?.trim()
        if (next && next !== group.title && profileScopeIsCurrent(profileScope)) {
          void updateGroupChat(group.id, { title: next }, profileScope.profileGeneration)
        }
      })
    } else if (id.startsWith('move:')) {
      void updateGroupChat(group.id, { folder: decodeURIComponent(id.slice(5)) }, profileScope.profileGeneration)
    } else if (id === 'delete') {
      Alert.alert(
        'Delete Group Chat',
        `Delete "${group.title}"? Member agents' own chats are not affected.`,
        [
          { text: 'Cancel', style: 'cancel' },
          { text: 'Delete', style: 'destructive', onPress: () => void deleteGroupChat(group.id, profileScope.profileGeneration) },
        ],
      )
    }
  }
  const subline = `${group.members.length === 1 ? '1 agent' : `${group.members.length} agents`}${group.running ? ' · Running' : ''}`
  const row = (
    <Pressable
      testID={`group-row-${group.id}`}
      accessibilityRole="button"
      accessibilityLabel={group.title}
      accessibilityHint="Tap to open. Long press for group chat actions."
      accessibilityState={{ selected }}
      delayLongPress={350}
      onLongPress={() => onLift(() => menu.current?.show())}
      onPress={() => { if (profileScopeIsCurrent(profileScope)) onPress() }}
      style={({ pressed }) => [styles.session, styles.sessionInShell, {
        backgroundColor: selected ? colors.selected : pressed ? colors.raised : colors.background,
        borderColor: 'transparent',
      }]}
    >
      {selected ? <View pointerEvents="none" style={[styles.selectedIndicator, { backgroundColor: colors.blue }]} /> : null}
      <View style={[styles.backendStatus, styles.tabIcon]}><Users size={18} color={colors.blue} /></View>
      <View style={styles.sessionText}>
        <Text style={[styles.sessionTitle, { color: colors.text }]} numberOfLines={1}>{group.title}</Text>
        <Text style={[styles.sessionMeta, styles.tabMeta, { color: colors.muted }]} numberOfLines={1}>{subline}</Text>
      </View>
      {group.running ? <View style={[styles.headerStatusDot, { backgroundColor: colors.green }]} /> : group.unread ? <View style={[styles.headerStatusDot, { backgroundColor: colors.blue }]} /> : null}
    </Pressable>
  )
  return <View style={styles.sessionShell}>{row}<MenuView ref={menu} testID={`group-actions-${group.id}`} title={group.title} actions={actions} onPressAction={event => runAction(event.nativeEvent.event)} style={styles.menuAnchor}><View style={styles.menuAnchorContent} /></MenuView></View>
}

function SurfaceRow({ surface, profileScope, selected, onDismissKeyboard, onLift, onDragStart, onPress, promptText }: {
  surface: Surface
  profileScope: ProfileScope
  selected: boolean
  onDismissKeyboard: () => void
  onLift: (openMenu: () => void) => void
  onDragStart: () => void
  onPress: () => void
  promptText: (options: TextPromptOptions) => Promise<string | null>
}) {
  const colors = usePalette()
  const updateSurface = useAppStore(state => state.updateSurface)
  const removeSurface = useAppStore(state => state.removeSurface)
  const menu = useRef<MenuComponentRef>(null)
  const status = useTerminalStatus(surface.id)
  const title = surfaceTitle(surface, status.title)
  const rename = () => {
    const scope = profileScope
    if (!profileScopeIsCurrent(scope)) return
    onDismissKeyboard()
    void promptSurfaceRename(surface, promptText, status.title).then(patch => {
      if (patch && profileScopeIsCurrent(scope)) void updateSurface(surface.id, patch, scope.profileGeneration)
    })
  }
  const actions: MenuAction[] = [
    { id: 'rename', title: 'Rename Tab', image: 'pencil' },
    { id: 'close', title: 'Close Tab', image: 'xmark', attributes: { destructive: true } },
  ]
  const runAction = (id: string) => {
    if (!profileScopeIsCurrent(profileScope)) return
    if (id === 'rename') rename()
    else if (id === 'close') void removeSurface(surface.id, profileScope.profileGeneration)
  }
  const Icon = surface.kind === 'terminal' ? Terminal : Globe
  const row = <Pressable
    testID={`tab-row-${surface.id}`}
    accessibilityRole="button"
    accessibilityLabel={title}
    accessibilityHint="Tap to open. Long press for tab actions."
    accessibilityState={{ selected }}
    delayLongPress={350}
    onLongPress={() => onLift(() => menu.current?.show())}
    onPress={() => { if (profileScopeIsCurrent(profileScope)) onPress() }}
    style={({ pressed }) => [styles.session, styles.sessionInShell, {
      backgroundColor: selected ? colors.selected : pressed ? colors.raised : colors.background,
      borderColor: 'transparent',
    }]}
  >
    {selected ? <View pointerEvents="none" style={[styles.selectedIndicator, { backgroundColor: colors.blue }]} /> : null}
    <View style={[styles.backendStatus, styles.tabIcon]}><Icon size={18} color={colors.muted} /></View>
    <View style={styles.sessionText}>
      <Text style={[styles.sessionTitle, { color: colors.text }]} numberOfLines={1}>{title}</Text>
      <Text style={[styles.sessionMeta, styles.tabMeta, { color: colors.muted }]} numberOfLines={1}>{surfaceSubline(surface, status.cwd)}</Text>
    </View>
    {status.bell ? <Bell size={14} color={colors.orange} accessibilityLabel="Bell" testID={`tab-bell-${surface.id}`} /> : null}
    <DragHandle onDragStart={onDragStart} />
  </Pressable>
  return <View style={styles.sessionShell}>{row}<MenuView ref={menu} testID={`tab-actions-${surface.id}`} title={title} actions={actions} onPressAction={event => runAction(event.nativeEvent.event)} style={styles.menuAnchor}><View style={styles.menuAnchorContent} /></MenuView></View>
}

/** Pressing the grip lifts the row at once; a long press elsewhere on the row still lifts it and opens its menu when let go. */
function DragHandle({ onDragStart }: { onDragStart: () => void }) {
  const colors = usePalette()
  return <Pressable
    accessibilityRole="button"
    accessibilityLabel="Drag to reorder"
    // Bias hit slop inward on Android so grabbing the grip stays clear of the system right-edge back gesture zone.
    hitSlop={{ top: 12, bottom: 12, left: 10, right: Platform.OS === 'android' ? 0 : 6 }}
    onPressIn={onDragStart}
    style={styles.dragHandle}
  ><GripVertical size={16} color={colors.muted} /></Pressable>
}

const styles = StyleSheet.create({
  root: { flex: 1, minWidth: 250, borderRightWidth: StyleSheet.hairlineWidth },
  titleRow: { minHeight: 48, paddingHorizontal: 12, paddingTop: 4, flexDirection: 'row', alignItems: 'center' },
  title: { fontSize: 15, fontWeight: '800' },
  actions: { minHeight: 44, paddingHorizontal: 12, flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between', gap: 2 },
  serverSelector: { marginHorizontal: 10, marginBottom: 8 },
  teamNetworkButton: { minHeight: 44, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, marginHorizontal: 10, marginBottom: 8, paddingHorizontal: 10, flexDirection: 'row', alignItems: 'center', gap: 8 }, teamNetworkButtonText: { flex: 1, fontSize: 12.5, fontWeight: '800' },
  setupBanner: { minHeight: 40, borderRadius: 7, marginHorizontal: 10, marginBottom: 8, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 7 },
  setupBannerText: { fontSize: 13, fontWeight: '700' },
  search: { minHeight: 38, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, marginHorizontal: 10, marginBottom: 8, paddingHorizontal: 10, paddingVertical: 5, flexDirection: 'row', alignItems: 'center', gap: 7 },
  searchInput: { flex: 1, fontSize: 14, paddingVertical: 0 },
  searchError: { minHeight: 36, marginHorizontal: 10, marginTop: -3, marginBottom: 6, flexDirection: 'row', alignItems: 'center', gap: 8 },
  searchErrorText: { flex: 1, fontSize: 11.5, fontWeight: '600' },
  searchRetry: { minWidth: 64, minHeight: 44, paddingHorizontal: 10, borderWidth: StyleSheet.hairlineWidth, borderRadius: 7, alignItems: 'center', justifyContent: 'center' },
  searchRetryText: { fontSize: 11.5, fontWeight: '800' },
  handoverNotice: { minHeight: 38, marginHorizontal: 10, marginBottom: 8, paddingHorizontal: 10, paddingVertical: 8, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, flexDirection: 'row', alignItems: 'center', gap: 8 },
  handoverNoticeText: { flex: 1, fontSize: 12, fontWeight: '600' },
  sessionTitleRow: { flexDirection: 'row', alignItems: 'center', gap: 6 },
  handoverBadge: { paddingHorizontal: 5, paddingVertical: 1, borderRadius: 4, borderWidth: StyleSheet.hairlineWidth },
  handoverBadgeText: { fontSize: 10, fontWeight: '700' },
  listContainer: { flex: 1 },
  list: { paddingHorizontal: 6, paddingBottom: 24 },
  folderHeaderShell: { minHeight: 44, flexDirection: 'row', alignItems: 'stretch' },
  header: { minHeight: 44, paddingHorizontal: 5, flexDirection: 'row', alignItems: 'center', gap: 4 },
  headerInShell: { flex: 1 },
  headerText: { flex: 1, fontSize: 11, fontWeight: '700' },
  headerStatusDot: { width: 6, height: 6, borderRadius: 3 },
  count: { fontSize: 10 },
  sessionShell: { minHeight: 51, flexDirection: 'row', alignItems: 'stretch' },
  dragHandle: { width: 24, alignSelf: 'stretch', alignItems: 'center', justifyContent: 'center', marginLeft: 2, marginRight: Platform.OS === 'android' ? 6 : 0 },
  session: { minHeight: 51, borderRadius: radius.compact, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 7, flexDirection: 'row', alignItems: 'center', gap: 9, overflow: 'hidden' },
  sessionInShell: { flex: 1 },
  selectedIndicator: { position: 'absolute', top: 7, bottom: 7, left: 0, width: 3, borderRadius: 2 },
  // Long-press menu anchor: takes no layout space and cannot be hit by a touch.
  // The 1pt child is load-bearing: Compose only refreshes the popup anchor
  // position for a drawn (non-zero) view, so an empty trigger leaves the menu
  // anchored at a stale position (first list cell: nowhere at all).
  menuAnchor: { width: 0, justifyContent: 'flex-end', pointerEvents: 'none' },
  menuAnchorContent: { width: 1, height: 1 },
  sessionText: { flex: 1, minWidth: 0 },
  sessionTitle: { fontSize: 13, fontWeight: '700' },
  sessionMetaRow: { marginTop: 2, flexDirection: 'row', alignItems: 'center', gap: 6 },
  sessionMeta: { flex: 1, minWidth: 0, fontSize: 10.5, fontWeight: '600' },
  sessionDate: { flexShrink: 0, fontSize: 9.5, fontWeight: '500' },
  backendStatus: { width: 22, height: 22 },
  tabIcon: { alignItems: 'center', justifyContent: 'center' },
  tabMeta: { marginTop: 2 },
  trailingStatusDot: { width: 8, height: 8, flexShrink: 0, marginHorizontal: 4, borderRadius: 4 },
  waitingBadge: { minWidth: 20, height: 20, flexShrink: 0, marginHorizontal: 1, paddingHorizontal: 5, borderRadius: 10, alignItems: 'center', justifyContent: 'center' },
  waitingBadgeText: { fontSize: 10, fontWeight: '800' },
  footer: { minHeight: 34, borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, flexDirection: 'row', alignItems: 'center', gap: 5 }, footerDot: { width: 6, height: 6, borderRadius: 3 },
})
