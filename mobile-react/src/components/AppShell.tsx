import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { AccessibilityInfo, BackHandler, Linking, Modal, Platform, Pressable, StyleSheet, View, useWindowDimensions } from 'react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
import * as Notifications from 'expo-notifications'
import { useShallow } from 'zustand/react/shallow'
import { Gesture, GestureDetector } from 'react-native-gesture-handler'
import Animated, { Easing, runOnJS, useAnimatedStyle, useSharedValue, withTiming } from 'react-native-reanimated'
import { SafeAreaView, useSafeAreaInsets } from 'react-native-safe-area-context'
import { AlertCircle, PanelLeftOpen, Settings, X } from 'lucide-react-native'
import type { Backend, SurfaceKind } from '../types'
import { trackEvent } from '../lib/analytics'
import { dismissAppKeyboard, useAppKeyboardLifecycle } from '../lib/app-keyboard'
import { openCanvas } from '../lib/canvas-links'
import { chatWorkspaceLayout, sidebarWidth } from '../lib/chat-layout'
import { isServerSetupRequired, shouldPresentServerSetup } from '../lib/first-launch'
import { fullscreenModalTopPadding } from '../lib/fullscreen-modal-layout'
import { profileNamespace } from '../lib/server-profiles'
import { readSidebarCollapsed, writeSidebarCollapsed } from '../lib/sidebar-preference'
import { useTerminalSettings } from '../lib/terminalSettings'
import { hubProfile, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import { ChatScreen } from './ChatScreen'
import { ClaudeMcpDialog } from './ClaudeMcpDialog'
import { AndroidUpdateCoordinator } from './AndroidUpdater'
import { Text } from './AppText'
import { CodeReview } from './CodeReview'
import { WorkspaceChanges } from './WorkspaceChanges'
import { DigestDialog, JobDialog, ProcessDialog, SearchDialog, ServerSetupDialog, SettingsDialog, TmuxDialog } from './Dialogs'
import { ResumeChatDialog } from './ResumeChatDialog'
import { Inspector } from './Inspector'
import { Sidebar } from './Sidebar'
import { GroupChatScreen } from './GroupChatScreen'
import { SurfaceScreen } from './SurfaceScreen'
import { ServerProfilesSheet, type ServerProfileListItem } from './ServerProfiles'
import { TerminalView } from './TerminalView'
import { TeamNetwork } from './TeamNetwork'
import { ModalSafeArea } from './ModalSafeArea'
import { EmptyState, IconButton, Loading, SheetCloseButton } from './ui'
import { WaitingForYouBanner } from './WaitingForYouBanner'
import { isWelcomeSession, welcomeWorkspacePatch } from '../lib/welcome-session'
import { FileViewerProvider } from './file-viewer/FileViewerHost'
import { useFileViewer } from './file-viewer/FileViewerContext'
import { TEAM_NETWORK_UI_ENABLED } from '../lib/team-network-ui'

type InspectorAction =
  | { kind: 'digest' | 'terminal' | 'processes' | 'tmux' | 'changes' }
  | { kind: 'job'; jobId?: string }
  | { kind: 'canvas'; name: string; sessionId: string }

const IOS_INSPECTOR_HANDOFF_FALLBACK_MS = 1_000
// Terminal tabs kept connected while hidden: the most recently shown ones, at most eight and 80,000
// lines of scrollback between them. They share one web view process; on the Android emulator (2026-10-12) each
// added about 14 MB of PSS and no measurable idle CPU, and a full 50,000-line scrollback about 50 MB more (190 MB
// while it was written), so eight such tabs could get that process killed. iOS uses the same limits, not measured
// there. A tab let go reattaches, with a clean replay, when it is shown again.
const KEPT_TERMINAL_TABS = 8
const KEPT_TERMINAL_SCROLLBACK_LINES = 80_000

export function AppShell() {
  return <FileViewerProvider><AppShellContent /></FileViewerProvider>
}

function AppShellContent() {
  const colors = usePalette()
  const insets = useSafeAreaInsets()
  const { closeViewer, setPresentationBlocked } = useFileViewer()
  const { width, height } = useWindowDimensions()
  useAppKeyboardLifecycle()
  const initialized = useAppStore(state => state.initialized)
  const connected = useAppStore(state => state.connected)
  const connecting = useAppStore(state => state.connecting)
  const serverConfigured = useAppStore(state => state.serverConfigured)
  const serverURL = useAppStore(state => state.serverURL)
  const selectedId = useAppStore(state => state.selectedSessionId)
  const selectedSurface = useAppStore(useShallow(state => state.surfaces.find(surface => surface.id === state.selectedSurfaceId) ?? null))
  const selectedGroupChat = useAppStore(useShallow(state => state.groupChats.find(group => group.id === state.selectedGroupChatId) ?? null))
  const selected = useAppStore(useShallow(state => {
    const session = state.sessions.find(value => value.id === state.selectedSessionId)
    return session ? {
      id: session.id,
      title: session.title,
      backend: session.backend,
      cwd: session.cwd,
      model: session.model,
      effort: session.effort,
    } : null
  }))
  const error = useAppStore(state => state.error)
  const clearError = useAppStore(state => state.clearError)
  const pendingServerUpdate = useAppStore(state => state.pendingServerUpdate)
  const cancelingServerUpdate = useAppStore(state => state.cancelingServerUpdate)
  const cancelPendingServerUpdate = useAppStore(state => state.cancelPendingServerUpdate)
  const initialize = useAppStore(state => state.initialize)
  const profiles = useAppStore(state => state.profiles)
  const secondAddressInUse = useAppStore(state => state.secondAddressInUse)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const testServerProfile = useAppStore(state => state.testServerProfile)
  const updateServerProfile = useAppStore(state => state.updateServerProfile)
  const removeServerProfile = useAppStore(state => state.removeServerProfile)
  const reorderServerProfiles = useAppStore(state => state.reorderServerProfiles)
  const switchServerProfile = useAppStore(state => state.switchServerProfile)
  const deployHubRemoteServer = useAppStore(state => state.deployHubRemoteServer)
  const hubAvailable = useAppStore(state => Boolean(hubProfile(state)))
  const cancelHubDeploy = useAppStore(state => state.cancelHubDeploy)
  const redeployHubRemote = useAppStore(state => state.redeployHubRemote)
  const moveHubRemote = useAppStore(state => state.moveHubRemote)
  const setHubRemoteHidden = useAppStore(state => state.setHubRemoteHidden)
  const renameHubRemote = useAppStore(state => state.renameHubRemote)
  const updateServerCli = useAppStore(state => state.updateServerCli)
  const updateAndRedeployAll = useAppStore(state => state.updateAndRedeployAll)
  const followRunningHubJob = useAppStore(state => state.followRunningHubJob)
  const getDelegatedHub = useAppStore(state => state.getDelegatedHub)
  const setDelegatedHub = useAppStore(state => state.setDelegatedHub)
  const clearDelegatedHub = useAppStore(state => state.clearDelegatedHub)
  const syncDelegatedHubAuth = useAppStore(state => state.syncDelegatedHubAuth)
  const [mobileChatOpen, setMobileChatOpen] = useState(false)
  const [inspectorVisible, setInspectorVisible] = useState(true)
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false)
  const [settings, setSettings] = useState(false)
  const [teamNetwork, setTeamNetwork] = useState(false)
  const [setupDismissed, setSetupDismissed] = useState(true)
  const setupNextMode = useRef<'edit-active' | null>(null)
  const [servers, setServers] = useState<'manage' | 'edit-active' | null>(null)
  const quickChatInFlight = useRef(false)
  const [options, setOptions] = useState(false)
  const [search, setSearch] = useState(false)
  const [resumeChat, setResumeChat] = useState(false)
  const [digest, setDigest] = useState(false)
  const [jobEditor, setJobEditor] = useState<string | 'new' | null>(null)
  const [processes, setProcesses] = useState(false)
  const [tmux, setTmux] = useState(false)
  const [mcpSessionId, setMcpSessionId] = useState<string | null>(null)
  const [terminal, setTerminal] = useState(false)
  const [reviewRun, setReviewRun] = useState<string | null>(null)
  const [changes, setChanges] = useState(false)
  const pendingInspectorAction = useRef<InspectorAction | null>(null)
  const pendingInspectorFallback = useRef<ReturnType<typeof setTimeout> | null>(null)
  const pendingInspectorFrame = useRef<number | null>(null)
  const optionsDismissPending = useRef(false)
  const finishOptionsDismissalRef = useRef<() => void>(() => undefined)
  const [modalGeneration, setModalGeneration] = useState(profileGeneration)
  const modalScopeCurrent = modalGeneration === profileGeneration
  const connectionKey = `${activeProfileId ?? 'none'}:${profileGeneration}`
  const chatLayout = chatWorkspaceLayout(width, height)
  const compact = chatLayout.compact
  const onScreenSessionId = compact && !mobileChatOpen ? null : (selectedSurface || selectedGroupChat ? null : selected?.id ?? null)
  // Each terminal tab opened in this app run stays mounted and connected while another tab or chat is in
  // front, as the desktop does, so a hidden shell still rings its bell and posts notifications. A tab never opened
  // does not connect.
  const surfaces = useAppStore(state => state.surfaces)
  const { scrollback } = useTerminalSettings()
  const keptTerminalTabs = Math.max(1, Math.min(KEPT_TERMINAL_TABS, Math.floor(KEPT_TERMINAL_SCROLLBACK_LINES / scrollback)))
  const terminalInFront = selectedSurface?.kind === 'terminal' && (!compact || mobileChatOpen) ? selectedSurface.id : null
  const [openedTerminals, setOpenedTerminals] = useState<{ scope: string; ids: string[] }>({ scope: connectionKey, ids: [] })
  const openedTerminalIds = openedTerminals.scope === connectionKey ? openedTerminals.ids : []
  useEffect(() => {
    // Most recently shown last. Closed tabs leave, and past the limit the least recently shown tab is let go.
    setOpenedTerminals(current => {
      const open = new Set(useAppStore.getState().surfaces.map(surface => surface.id))
      const ids = (current.scope === connectionKey ? current.ids : []).filter(id => id !== terminalInFront && open.has(id))
      return { scope: connectionKey, ids: [...ids, ...(terminalInFront ? [terminalInFront] : [])].slice(-keptTerminalTabs) }
    })
  }, [connectionKey, keptTerminalTabs, terminalInFront])
  const keptTerminals = surfaces
    .filter(surface => surface.kind === 'terminal' && (surface.id === terminalInFront || openedTerminalIds.includes(surface.id)))
    .sort((a, b) => a.id.localeCompare(b.id))
  useEffect(() => { useAppStore.setState({ onScreenSessionId }) }, [onScreenSessionId])
  const showInspector = chatLayout.inlineInspectorAvailable && inspectorVisible
  const serverProfileItems = useMemo<ServerProfileListItem[]>(() => profiles.map(profile => ({
    id: profile.id,
    name: profile.name,
    serverUrl: profile.serverURL,
    serverIdentity: profile.serverIdentity,
    hasAccessToken: profile.hasAccessToken,
    serverSetupComplete: profile.serverConfigured,
    connectionState: profile.connectionState,
    cachedUnreadCount: profile.cachedUnreadCount,
    lastConnectionError: profile.lastConnectionError,
    serverVersion: profile.serverVersion,
    sshHost: profile.sshHost,
    hidden: profile.hidden,
    secondServerUrl: profile.secondServerURL ?? null,
    secondAddressInUse: secondAddressInUse?.profileId === profile.id,
  })), [profiles, secondAddressInUse])
  const showServerSetup = shouldPresentServerSetup({ initialized, connected, serverConfigured, serverURL, setupDismissed })
  const canCancelPendingServerUpdate = pendingServerUpdate?.profileId === activeProfileId
    && pendingServerUpdate.profileGeneration === profileGeneration
    && pendingServerUpdate.canCancel
  const cancelCurrentServerUpdate = useCallback(async () => {
    const canceled = await cancelPendingServerUpdate(profileGeneration)
    if (canceled) {
      AccessibilityInfo.announceForAccessibility('Scheduled server update canceled. You can send your message now.')
    }
  }, [cancelPendingServerUpdate, profileGeneration])
  const openMobileChat = useCallback(() => {
    setMobileChatOpen(true)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const closeMobileChat = useCallback(() => {
    setMobileChatOpen(false)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  // A browser tab selected from a chat link (not the sidebar) must come forward on a phone; only a
  // change of tab opens the pane, so closing it with a tab still selected stays closed.
  const shownSurfaceId = useRef<string | null>(null)
  useEffect(() => {
    const id = selectedSurface?.id ?? null
    if (id && id !== shownSurfaceId.current && compact && !mobileChatOpen) openMobileChat()
    shownSurfaceId.current = id
  }, [compact, mobileChatOpen, openMobileChat, selectedSurface])
  const shownGroupChatId = useRef<string | null>(null)
  useEffect(() => {
    const id = selectedGroupChat?.id ?? null
    if (id && id !== shownGroupChatId.current && compact && !mobileChatOpen) openMobileChat()
    shownGroupChatId.current = id
  }, [compact, mobileChatOpen, openMobileChat, selectedGroupChat])
  const toggleSidebar = useCallback(() => {
    const next = !sidebarCollapsed
    setSidebarCollapsed(next)
    void writeSidebarCollapsed(next)
  }, [sidebarCollapsed])
  const openServers = useCallback((mode: 'manage' | 'edit-active') => {
    setServers(mode)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const closeServers = useCallback(() => {
    setServers(null)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const openSettings = useCallback(() => {
    setSettings(true)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const openTeamNetwork = useCallback(() => {
    setTeamNetwork(true)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const openClaudeMcp = useCallback((sessionId: string) => {
    setMcpSessionId(sessionId)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const quickNewSurface = useCallback(async (folder: string, kind: SurfaceKind) => {
    // Selecting the new tab brings the pane forward on a phone (the selectedSurface effect above).
    await useAppStore.getState().createSurface(kind, folder, profileGeneration)
    requestAnimationFrame(dismissAppKeyboard)
  }, [profileGeneration])
  const quickNewGroupChat = useCallback(async (folder: string) => {
    await useAppStore.getState().createGroupChat(folder, undefined, profileGeneration)
    requestAnimationFrame(dismissAppKeyboard)
  }, [profileGeneration])
  const quickNewChat = useCallback(async (preset?: { folder: string; backend: Backend }) => {
    if (quickChatInFlight.current) return
    quickChatInFlight.current = true
    try {
      const created = await useAppStore.getState().quickCreateSession(profileGeneration, preset)
      if (created) {
        trackEvent('chat_created')
        if (compact) setMobileChatOpen(true)
        requestAnimationFrame(dismissAppKeyboard)
      }
    } finally {
      quickChatInFlight.current = false
    }
  }, [compact, profileGeneration])
  const clearInspectorFallback = useCallback(() => {
    if (pendingInspectorFallback.current != null) {
      clearTimeout(pendingInspectorFallback.current)
      pendingInspectorFallback.current = null
    }
    if (pendingInspectorFrame.current != null) {
      cancelAnimationFrame(pendingInspectorFrame.current)
      pendingInspectorFrame.current = null
    }
  }, [])
  const scheduleOptionsDismissal = useCallback(() => {
    clearInspectorFallback()
    if (Platform.OS !== 'ios') {
      // Android Modal never fires onDismiss; unblock the file viewer and run
      // any queued inspector action on the frame after the modal closes.
      pendingInspectorFrame.current = requestAnimationFrame(() => {
        pendingInspectorFrame.current = null
        finishOptionsDismissalRef.current()
      })
      return
    }
    // UIKit normally acknowledges the modal's dismissal through onDismiss.
    // Keep an exactly-once fallback for interrupted native transitions so a
    // queued inspector action or file viewer handoff cannot remain inert forever.
    pendingInspectorFallback.current = setTimeout(() => {
      pendingInspectorFallback.current = null
      finishOptionsDismissalRef.current()
    }, IOS_INSPECTOR_HANDOFF_FALLBACK_MS)
  }, [clearInspectorFallback])
  const openOptions = useCallback(() => {
    clearInspectorFallback()
    optionsDismissPending.current = true
    setPresentationBlocked(true)
    setOptions(true)
    requestAnimationFrame(dismissAppKeyboard)
  }, [clearInspectorFallback, setPresentationBlocked])
  const closeOptions = useCallback(() => {
    setOptions(false)
    if (optionsDismissPending.current) scheduleOptionsDismissal()
    requestAnimationFrame(dismissAppKeyboard)
  }, [scheduleOptionsDismissal])
  const openSearch = useCallback(() => {
    // Keep the existing keyboard up while the search dialog's Modal is presented:
    // its onShow handler moves focus straight to the search field, so the keyboard
    // does not hide and show again. That race could drop or mis-size the former iOS
    // page sheet; it was not re-checked for the current transparent Modal.
    setSearch(true)
    trackEvent('search_opened')
  }, [])
  const openReview = useCallback((runId: string) => {
    setReviewRun(runId)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const closeReview = useCallback(() => {
    setReviewRun(null)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const closeChanges = useCallback(() => {
    setChanges(false)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const openInspectorAction = useCallback((action: InspectorAction) => {
    if (action.kind === 'digest') { setDigest(true); trackEvent('digest_opened') }
    else if (action.kind === 'job') { setJobEditor(action.jobId ?? 'new'); trackEvent('job_schedule_opened') }
    else if (action.kind === 'terminal') { setTerminal(true); trackEvent('terminal_opened') }
    else if (action.kind === 'processes') setProcesses(true)
    else if (action.kind === 'changes') setChanges(true)
    else if (action.kind === 'canvas') {
      if (useAppStore.getState().selectedSessionId === action.sessionId) openCanvas(action.name, action.sessionId)
    } else setTmux(true)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const finishOptionsDismissal = useCallback(() => {
    clearInspectorFallback()
    optionsDismissPending.current = false
    setPresentationBlocked(false)
    const action = pendingInspectorAction.current
    pendingInspectorAction.current = null
    if (action) openInspectorAction(action)
  }, [clearInspectorFallback, openInspectorAction, setPresentationBlocked])
  finishOptionsDismissalRef.current = finishOptionsDismissal
  const queueInspectorAction = useCallback((action: InspectorAction) => {
    pendingInspectorAction.current = action
    closeOptions()
  }, [closeOptions])
  const closeTerminal = useCallback(() => {
    setTerminal(false)
    requestAnimationFrame(dismissAppKeyboard)
  }, [])
  const switchServer = useCallback(async (profileId: string) => {
    dismissAppKeyboard()
    try {
      const success = await switchServerProfile(profileId)
      trackEvent('server_switched', { success })
      return success
    } catch (error) {
      trackEvent('server_switched', { success: false })
      throw error
    }
  }, [switchServerProfile])

  useEffect(() => { void initialize() }, [initialize])
  useEffect(() => {
    let active = true
    void readSidebarCollapsed().then(collapsed => { if (active) setSidebarCollapsed(collapsed) })
    return () => { active = false }
  }, [])
  useEffect(() => { if (!selectedId && !selectedSurface && !selectedGroupChat) setMobileChatOpen(false) }, [selectedId, selectedSurface, selectedGroupChat])
  // Folding a book-style device mid-chat drops from two panes to one: keep the
  // open chat in view instead of falling back to the list.
  const previousCompact = useRef(compact)
  useEffect(() => {
    if (compact && !previousCompact.current && (selectedId || selectedSurface || selectedGroupChat)) setMobileChatOpen(true)
    previousCompact.current = compact
  }, [compact, selectedId, selectedSurface, selectedGroupChat])
  useEffect(() => {
    if (!compact || !mobileChatOpen) return
    const subscription = BackHandler.addEventListener('hardwareBackPress', () => {
      closeMobileChat()
      return true
    })
    return () => subscription.remove()
  }, [closeMobileChat, compact, mobileChatOpen])
  useEffect(() => {
    const openDeepLink = ({ url }: { url: string }) => {
      if (/:\/\/terminal(?:[/?#]|$)/i.test(url)) openInspectorAction({ kind: 'terminal' })
    }
    const subscription = Linking.addEventListener('url', openDeepLink)
    void Linking.getInitialURL().then(url => { if (url) openDeepLink({ url }) })
    return () => subscription.remove()
  }, [openInspectorAction])
  const finishSetupDismissal = useCallback(() => {
    const nextMode = setupNextMode.current
    setupNextMode.current = null
    if (nextMode) setServers(nextMode)
  }, [])
  useEffect(() => {
    if (!profileGeneration) return
    // A move to the server's other address keeps the open chat and dialogs; they remount on the new client.
    if (profileGeneration === useAppStore.getState().addressMoveGeneration) {
      setModalGeneration(profileGeneration)
      return
    }
    clearInspectorFallback()
    dismissAppKeyboard()
    setMobileChatOpen(false)
    setSettings(false)
    setTeamNetwork(false)
    setOptions(false)
    setSearch(false)
    setResumeChat(false)
    setDigest(false)
    setJobEditor(null)
    setProcesses(false)
    setTmux(false)
    setMcpSessionId(null)
    setTerminal(false)
    setReviewRun(null)
    pendingInspectorAction.current = null
    optionsDismissPending.current = false
    closeViewer()
    setPresentationBlocked(false)
    setModalGeneration(profileGeneration)
  }, [clearInspectorFallback, closeViewer, profileGeneration, setPresentationBlocked])
  const optionsModalVisible = modalScopeCurrent && options && Boolean(selected) && !isWelcomeSession(selected?.id)
  useEffect(() => {
    if (!optionsModalVisible && optionsDismissPending.current) scheduleOptionsDismissal()
  }, [optionsModalVisible, scheduleOptionsDismissal])
  useEffect(() => clearInspectorFallback, [clearInspectorFallback])
  useEffect(() => {
    setMcpSessionId(current => current === selectedId ? current : null)
  }, [selectedId])
  useEffect(() => {
    let handledIdentifier: string | null = null
    let notificationIntent = 0
    const openNotification = async (response: Notifications.NotificationResponse) => {
      const identifier = response.notification.request.identifier
      if (identifier === handledIdentifier) return
      handledIdentifier = identifier
      const intent = ++notificationIntent
      void Notifications.clearLastNotificationResponseAsync().catch(() => undefined)
      const data = response.notification.request.content.data ?? {}
      const profileId = typeof data.profileId === 'string' ? data.profileId : null
      const serverIdentity = typeof data.serverIdentity === 'string' ? data.serverIdentity : null
      const sessionId = typeof data.sessionId === 'string' ? data.sessionId : null
      if (!profileId || !serverIdentity || !sessionId) return
      await useAppStore.getState().initialize()
      if (intent !== notificationIntent) return
      const before = useAppStore.getState()
      const target = before.profiles.find(profile => profile.id === profileId)
      if (!target || profileNamespace(target) !== serverIdentity) return
      if ((before.activeProfileId !== profileId || before.switchingProfileId) && !await before.switchServerProfile(profileId)) return
      if (intent !== notificationIntent) return
      let current = useAppStore.getState()
      let currentTarget = current.profiles.find(profile => profile.id === profileId)
      if (current.activeProfileId !== profileId || current.switchingProfileId || !currentTarget || profileNamespace(currentTarget) !== serverIdentity) return
      if (data.surface === true) {
        if (!current.surfaces.some(surface => surface.id === sessionId)) await current.refreshSurfaces()
        if (intent !== notificationIntent) return
        current = useAppStore.getState()
        currentTarget = current.profiles.find(profile => profile.id === profileId)
        if (current.activeProfileId !== profileId || current.switchingProfileId || !currentTarget || profileNamespace(currentTarget) !== serverIdentity || !current.surfaces.some(surface => surface.id === sessionId)) return
        current.selectSurface(sessionId)
        openMobileChat()
        return
      }
      if (!current.sessions.some(session => session.id === sessionId)) await current.refreshSessions()
      if (intent !== notificationIntent) return
      current = useAppStore.getState()
      currentTarget = current.profiles.find(profile => profile.id === profileId)
      if (current.activeProfileId !== profileId || current.switchingProfileId || !currentTarget || profileNamespace(currentTarget) !== serverIdentity || !current.sessions.some(session => session.id === sessionId)) return
      await useAppStore.getState().selectSession(sessionId)
      if (intent !== notificationIntent) return
      current = useAppStore.getState()
      currentTarget = current.profiles.find(profile => profile.id === profileId)
      if (current.activeProfileId !== profileId || current.switchingProfileId || current.selectedSessionId !== sessionId || !currentTarget || profileNamespace(currentTarget) !== serverIdentity) return
      openMobileChat()
    }
    const subscription = Notifications.addNotificationResponseReceivedListener(response => { void openNotification(response).catch(() => undefined) })
    void Notifications.getLastNotificationResponseAsync().then(response => { if (response) void openNotification(response).catch(() => undefined) })
    return () => subscription.remove()
  }, [openMobileChat])

  useEffect(() => {
    if (!initialized) return
    const needsSetup = isServerSetupRequired({ serverConfigured, serverURL })
    const patch = welcomeWorkspacePatch(useAppStore.getState(), needsSetup)
    if (patch) useAppStore.setState(patch)
  }, [initialized, serverConfigured, serverURL])

  if (!initialized) return <View style={[styles.fill, { backgroundColor: colors.background }]}><Loading label="Starting AgentsDock" /></View>

  const sidebar = <Sidebar key={`sidebar:${connectionKey}`} profiles={serverProfileItems} activeProfileId={activeProfileId} switchingProfileId={switchingProfileId} onSwitchServer={switchServer} onSetupServer={() => openServers('edit-active')} onManageServers={() => openServers('manage')} onSettings={openSettings} onTeamNetwork={openTeamNetwork} onNewChat={() => void quickNewChat()} onResumeChat={() => { setResumeChat(true); requestAnimationFrame(dismissAppKeyboard) }} onNewChatIn={(folder, backend) => void quickNewChat({ folder, backend })} onNewSurfaceIn={(folder, kind) => void quickNewSurface(folder, kind)} onNewGroupChatIn={folder => void quickNewGroupChat(folder)} onOpenChat={() => { trackEvent('chat_opened'); openMobileChat() }} />
  // The collapsed rail stays mounted (see sidebarWidth), so it must also leave
  // the accessibility tree or screen readers land on invisible controls.
  const sidebarRail = <View style={{ width: sidebarWidth(width, sidebarCollapsed), overflow: 'hidden' }} accessibilityElementsHidden={sidebarCollapsed} importantForAccessibility={sidebarCollapsed ? 'no-hide-descendants' : 'auto'}>{sidebar}</View>
  const chat = selected
    ? <ChatScreen key={`${connectionKey}:${selected.id}`} sessionId={selected.id} compact={compact} inlineInspectorAvailable={chatLayout.inlineInspectorAvailable} sidebarCollapsed={sidebarCollapsed} onToggleSidebar={toggleSidebar} onBack={closeMobileChat} onOptions={openOptions} onSearch={openSearch} onToggleInspector={() => setInspectorVisible(value => !value)} onReview={openReview} onChanges={() => openInspectorAction({ kind: 'changes' })} onSetupServer={() => openServers('edit-active')} onOpenMcp={() => openClaudeMcp(selected.id)} onShellAction={action => { if (action === 'details') openOptions(); else if (action === 'new-chat') void quickNewChat(); else openInspectorAction({ kind: action }) }} />
    : <NoChat connecting={connecting} onSettings={() => openServers('manage')} onShowChatList={!compact && sidebarCollapsed ? toggleSidebar : undefined} />
  // A selected terminal, browser tab, or group chat takes the chat's place until a chat is opened again.
  const content = selectedSurface
    ? terminalInFront ? null : <SurfaceScreen key={`${connectionKey}:${selectedSurface.id}`} surface={selectedSurface} active compact={compact} sidebarCollapsed={sidebarCollapsed} onToggleSidebar={toggleSidebar} onBack={closeMobileChat} />
    : selectedGroupChat
      ? <GroupChatScreen key={`${connectionKey}:group:${selectedGroupChat.id}`} group={selectedGroupChat} compact={compact} sidebarCollapsed={sidebarCollapsed} onToggleSidebar={toggleSidebar} onBack={closeMobileChat} />
      : chat
  // Kept terminal tabs, in a fixed order so that switching tabs never moves a web view; the hidden ones stay laid
  // out at full size, so their shells keep their width.
  const terminalLayer = keptTerminals.map(surface => {
    const front = surface.id === terminalInFront
    return <View key={`${connectionKey}:${surface.id}`} style={[styles.terminalLayer, !front && styles.hiddenTerminal]} pointerEvents={front ? 'auto' : 'none'} accessibilityElementsHidden={!front} importantForAccessibility={front ? 'auto' : 'no-hide-descendants'}>
      <SurfaceScreen surface={surface} active={front} compact={compact} sidebarCollapsed={sidebarCollapsed} onToggleSidebar={toggleSidebar} onBack={closeMobileChat} />
    </View>
  })
  const mobilePaneOpen = mobileChatOpen && Boolean(selectedSurface || selectedGroupChat || selected)

  return <View style={[styles.fill, { backgroundColor: colors.background }]}>
    <AndroidUpdateCoordinator />
    {error && !showServerSetup ? <View testID="global-error-slot" style={styles.errorSlot}><View style={[styles.error, { backgroundColor: colors.surface, borderColor: colors.red }]}><AlertCircle size={17} color={colors.red} /><View style={styles.errorContent}><Text style={[styles.errorText, { color: colors.text }]} numberOfLines={canCancelPendingServerUpdate ? 4 : 3}>{error}</Text>{canCancelPendingServerUpdate ? <Pressable accessibilityRole="button" accessibilityLabel="Cancel scheduled server update" accessibilityHint="Cancels the pending update so messages can be sent again" accessibilityState={{ disabled: cancelingServerUpdate, busy: cancelingServerUpdate }} testID="error-cancel-server-update" disabled={cancelingServerUpdate} onPress={() => { void cancelCurrentServerUpdate() }} style={({ pressed }) => [styles.errorAction, { backgroundColor: colors.raised, borderColor: colors.border, opacity: cancelingServerUpdate ? 0.45 : pressed ? 0.68 : 1 }]}>{cancelingServerUpdate ? <ActivityIndicator size="small" color={colors.blue} /> : <Text style={[styles.errorActionText, { color: colors.blue }]}>Cancel update</Text>}</Pressable> : null}</View>{!canCancelPendingServerUpdate ? <IconButton icon={Settings} size={15} onPress={openSettings} label="Settings" testID="error-settings" /> : null}<IconButton icon={X} size={15} onPress={clearError} disabled={cancelingServerUpdate} label="Dismiss" testID="error-dismiss" /></View></View> : null}
    {!showServerSetup ? <WaitingForYouBanner onScreenSessionId={onScreenSessionId} onOpen={sessionId => { void useAppStore.getState().selectSession(sessionId); openMobileChat() }} /> : null}
    {compact ? <View style={styles.fill}>{sidebar}{modalScopeCurrent && (mobilePaneOpen || terminalLayer.length) ? <MobileChatPane open={mobilePaneOpen} width={width} backgroundColor={colors.background} onClose={closeMobileChat}>{mobilePaneOpen ? content : null}{terminalLayer}</MobileChatPane> : null}</View> : <View style={styles.workspace}>{sidebarRail}<View style={styles.chat}>{content}{terminalLayer}</View>{showInspector && selected && !selectedSurface && !selectedGroupChat && !isWelcomeSession(selected.id) ? <View style={{ width: Math.min(350, width * 0.29) }}><Inspector key={`inspector:${connectionKey}:${selected.id}`} sessionId={selected.id} onDigest={() => openInspectorAction({ kind: 'digest' })} onJob={jobId => openInspectorAction({ kind: 'job', jobId })} onTerminal={() => openInspectorAction({ kind: 'terminal' })} onProcesses={() => openInspectorAction({ kind: 'processes' })} onTmux={() => openInspectorAction({ kind: 'tmux' })} onChanges={() => openInspectorAction({ kind: 'changes' })} /></View> : null}</View>}

    <ServerSetupDialog
      visible={showServerSetup}
      onClose={() => {
        setupNextMode.current = null
        setSetupDismissed(true)
      }}
      onConfigure={() => {
        setupNextMode.current = 'edit-active'
        setSetupDismissed(true)
        if (Platform.OS !== 'ios') requestAnimationFrame(finishSetupDismissal)
      }}
      onDidDismiss={finishSetupDismissal}
    />
    <ServerProfilesSheet
      key={`servers:${servers ?? 'closed'}`}
      visible={servers != null}
      initialMode={servers ?? 'manage'}
      profiles={serverProfileItems}
      activeProfileId={activeProfileId}
      switchingProfileId={switchingProfileId}
      onClose={closeServers}
      onSwitchProfile={switchServer}
      onTestConnection={async input => {
        try {
          const health = await testServerProfile({ profileId: input.profileId, serverURL: input.serverUrl, accessToken: input.accessToken })
          trackEvent('connection_tested', { success: health.ok === true })
          const version = health.server_version ?? health.version
          return { ok: health.ok, server_identity: health.server_identity ?? null, version: typeof version === 'string' ? version : null }
        } catch (error) {
          trackEvent('connection_tested', { success: false })
          throw error
        }
      }}
      onUpdateProfile={(profileId, patch) => updateServerProfile(profileId, {
        name: patch.name,
        serverURL: patch.serverUrl,
        accessToken: patch.accessToken,
        serverIdentity: patch.serverIdentity,
        resetServerIdentity: patch.resetServerIdentity,
        secondServerURL: patch.secondServerUrl,
      })}
      onReorderProfiles={reorderServerProfiles}
      onRemoveProfile={removeServerProfile}
      hubAvailable={hubAvailable}
      onDeployRemote={deployHubRemoteServer}
      onCancelDeploy={cancelHubDeploy}
      onRedeployRemote={redeployHubRemote}
      onMoveRemote={moveHubRemote}
      onSetRemoteHidden={setHubRemoteHidden}
      onRenameRemote={renameHubRemote}
      onUpdateCli={updateServerCli}
      onUpdateAll={updateAndRedeployAll}
      onFollowRunningJob={followRunningHubJob}
      onGetDelegatedHub={getDelegatedHub}
      onSetDelegatedHub={setDelegatedHub}
      onClearDelegatedHub={clearDelegatedHub}
      onSyncDelegatedHubAuth={syncDelegatedHubAuth}
    />
    <SettingsDialog key={`settings:${connectionKey}`} visible={modalScopeCurrent && settings} onClose={() => setSettings(false)} />
    {TEAM_NETWORK_UI_ENABLED ? <TeamNetwork key={`team-network:${connectionKey}`} visible={modalScopeCurrent && teamNetwork} onClose={() => setTeamNetwork(false)} /> : null}
    <ClaudeMcpDialog key={`claude-mcp:${connectionKey}:${mcpSessionId ?? 'closed'}`} visible={modalScopeCurrent && mcpSessionId != null && mcpSessionId === selected?.id} sessionId={mcpSessionId} onClose={() => setMcpSessionId(null)} />
    <SearchDialog visible={modalScopeCurrent && search && !isWelcomeSession(selected?.id)} sessionId={selected?.id} onClose={() => setSearch(false)} />
    <ResumeChatDialog visible={modalScopeCurrent && resumeChat} onClose={() => setResumeChat(false)} onOpened={() => { if (compact) openMobileChat() }} />
    <DigestDialog visible={modalScopeCurrent && digest} source={selected} onClose={() => setDigest(false)} />
    <JobDialog key={`job:${connectionKey}:${selected?.id ?? 'none'}`} visible={modalScopeCurrent && jobEditor != null} session={selected} jobId={jobEditor === 'new' ? null : jobEditor} onClose={() => setJobEditor(null)} />
    <ProcessDialog key={`processes:${connectionKey}:${selected?.id ?? 'none'}`} visible={modalScopeCurrent && processes} sessionId={selected?.id ?? null} onClose={() => setProcesses(false)} />
    <TmuxDialog visible={modalScopeCurrent && tmux} sessionId={selected?.id ?? null} onClose={() => setTmux(false)} />
    <CodeReview sessionId={selected?.id ?? ''} runId={modalScopeCurrent ? reviewRun : null} onClose={closeReview} />
    <WorkspaceChanges sessionId={selected?.id ?? ''} visible={modalScopeCurrent && changes && Boolean(selected) && !isWelcomeSession(selected?.id)} onClose={closeChanges} />
    <Modal visible={optionsModalVisible} animationType="slide" presentationStyle="fullScreen" onRequestClose={closeOptions} onDismiss={finishOptionsDismissal}>{selected && !isWelcomeSession(selected.id) ? <ModalSafeArea style={[styles.fill, { backgroundColor: colors.background }]} edges={['bottom']}><View style={[styles.modalGrabber, { backgroundColor: colors.selected }]} /><View style={styles.modalTop}><Text style={[styles.modalTitle, { color: colors.text }]}>Chat details</Text><SheetCloseButton onPress={closeOptions} label="Close chat details" testID="chat-details-close" /></View><Inspector key={`options-inspector:${connectionKey}:${selected.id}`} sessionId={selected.id} onDigest={() => queueInspectorAction({ kind: 'digest' })} onJob={jobId => queueInspectorAction({ kind: 'job', jobId })} onTerminal={() => queueInspectorAction({ kind: 'terminal' })} onProcesses={() => queueInspectorAction({ kind: 'processes' })} onTmux={() => queueInspectorAction({ kind: 'tmux' })} onChanges={() => queueInspectorAction({ kind: 'changes' })} onFileViewerRequested={closeOptions} onOpenCanvas={name => queueInspectorAction({ kind: 'canvas', name, sessionId: selected.id })} /></ModalSafeArea> : null}</Modal>
    {modalScopeCurrent && terminal && selected && !isWelcomeSession(selected.id) ? <Modal visible animationType="slide" presentationStyle="fullScreen" onRequestClose={closeTerminal}><SafeAreaView
      testID="terminal-modal"
      style={[styles.fill, {
        backgroundColor: colors.background,
        // A native full-screen Modal has its own root and can report a zero top
        // inset through SafeAreaView. Keep the toolbar below the status area
        // using the inset captured by AppShell's persistent provider.
        paddingTop: fullscreenModalTopPadding(insets, Platform.OS),
      }]}
      edges={['right', 'bottom', 'left']}
    ><TerminalView terminal={selected} tmux onClose={closeTerminal} /></SafeAreaView></Modal> : null}
  </View>
}

// Closed, the pane stays mounted off screen only while it holds hidden terminal tabs.
function MobileChatPane({ children, open, width, backgroundColor, onClose }: { children: ReactNode; open: boolean; width: number; backgroundColor: string; onClose: () => void }) {
  const translateX = useSharedValue(open ? 0 : width)
  useEffect(() => {
    translateX.value = open ? 0 : width
  }, [open, translateX, width])
  const edgeBackGesture = useMemo(() => Gesture.Pan()
    .enabled(open)
    .hitSlop({ left: 0, width: 28 })
    .activeOffsetX(10)
    .failOffsetY([-18, 18])
    .onUpdate(event => {
      translateX.value = Math.min(width, Math.max(0, event.translationX))
    })
    .onEnd(event => {
      const shouldClose = event.translationX > width * 0.28 || (event.translationX > 24 && event.velocityX > 650)
      if (shouldClose) {
        // Navigation state must not depend on an animation completion callback:
        // iOS can cancel it while backgrounding and leave this absolute pane
        // mounted over the visible selector. Resolve the navigation now.
        translateX.value = width
        runOnJS(onClose)()
        return
      }
      translateX.value = withTiming(0, { duration: 140, easing: Easing.out(Easing.cubic) })
    })
    .onTouchesCancelled(() => {
      translateX.value = withTiming(0, { duration: 140, easing: Easing.out(Easing.cubic) })
    }), [onClose, open, translateX, width])
  const animatedStyle = useAnimatedStyle(() => ({ transform: [{ translateX: translateX.value }] }))

  return <GestureDetector gesture={edgeBackGesture}>
    <Animated.View pointerEvents={open ? 'auto' : 'none'} accessibilityElementsHidden={!open} importantForAccessibility={open ? 'auto' : 'no-hide-descendants'} style={[styles.mobileChatPane, { backgroundColor }, animatedStyle]}>{children}</Animated.View>
  </GestureDetector>
}

function NoChat({ connecting, onSettings, onShowChatList }: { connecting: boolean; onSettings: () => void; onShowChatList?: () => void }) {
  const colors = usePalette()
  return <View style={styles.fill}>{onShowChatList ? <View style={styles.noChatBar}><IconButton icon={PanelLeftOpen} onPress={onShowChatList} label="Show chat list" testID="chat-sidebar-toggle" /></View> : null}{connecting ? <Loading label="Connecting to agent server" /> : <><EmptyState title="No chat selected" body="Choose a chat from the sidebar or connect to a server." /><Pressable accessibilityRole="button" accessibilityLabel="Connection settings" onPress={onSettings} style={[styles.connectionSettings, { backgroundColor: colors.raised, borderColor: colors.border }]}><Settings size={15} color={colors.muted} /><Text style={{ color: colors.text, fontSize: 12, fontWeight: '700' }}>Connection settings</Text></Pressable></>}</View>
}

const styles = StyleSheet.create({
  fill: { flex: 1 }, workspace: { flex: 1, flexDirection: 'row' }, chat: { flex: 1, minWidth: 0 }, mobileChatPane: { position: 'absolute', top: 0, right: 0, bottom: 0, left: 0, zIndex: 2 },
  terminalLayer: { position: 'absolute', top: 0, right: 0, bottom: 0, left: 0 }, hiddenTerminal: { opacity: 0 },
  // Same box as ChatHeader.root so the toggle does not jump when a chat opens.
  noChatBar: { minHeight: 68, paddingHorizontal: 10, paddingVertical: 4, flexDirection: 'row', alignItems: 'center' },
  errorSlot: { flexShrink: 0, paddingHorizontal: 12, paddingVertical: 8 },
  error: { width: '100%', minHeight: 50, maxWidth: 740, alignSelf: 'center', borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, paddingVertical: 4, flexDirection: 'row', alignItems: 'center', gap: 7 },
  errorContent: { flex: 1, minWidth: 0, paddingVertical: 3, gap: 4 }, errorText: { fontSize: 12 },
  errorAction: { minHeight: 44, alignSelf: 'flex-start', minWidth: 112, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, alignItems: 'center', justifyContent: 'center' }, errorActionText: { fontSize: 12, fontWeight: '800' },
  modalGrabber: { alignSelf: 'center', width: 36, height: 5, marginTop: 7, borderRadius: 3 }, modalTop: { minHeight: 64, paddingHorizontal: 14, paddingTop: 8, paddingBottom: 4, flexDirection: 'row', alignItems: 'center' }, modalTitle: { flex: 1, fontSize: 16, fontWeight: '800' }, connectionSettings: { position: 'absolute', alignSelf: 'center', top: '58%', minHeight: 44, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, flexDirection: 'row', alignItems: 'center', gap: 7 },
})
