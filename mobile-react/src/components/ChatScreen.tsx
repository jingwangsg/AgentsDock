import { useCallback, useEffect, useReducer, useState, type ReactNode } from 'react'
import { AppState, DeviceEventEmitter, Keyboard, Platform, StyleSheet, View } from 'react-native'
import { Alert } from '../lib/alert'
import { KeyboardAvoidingView, KeyboardController, useGenericKeyboardHandler, useReanimatedKeyboardAnimation } from 'react-native-keyboard-controller'
import Reanimated, { runOnJS, useAnimatedStyle } from 'react-native-reanimated'
import { useSafeAreaInsets } from 'react-native-safe-area-context'
import { initialIOSKeyboardLifecycle, IOS_KEYBOARD_HIDE_FALLBACK_MS, reduceIOSKeyboardLifecycle } from '../lib/keyboard-lifecycle'
import { usePalette } from '../theme'
import { CanvasSheet } from './CanvasSheet'
import { ChatHeader } from './ChatHeader'
import { ChatOutputsPanel } from './ChatOutputsPanel'
import { ClaudeInteractionShelf } from './ClaudeInteractionShelf'
import { ClaudeRuntimeProvider } from './ClaudeRuntimeContext'
import { CodexInteractionShelf } from './CodexInteractionShelf'
import { SessionInteractionShelf } from './SessionInteractionShelf'
import { CodexRuntimeProvider } from './CodexRuntimeContext'
import { CursorRuntimeProvider } from './CursorRuntimeContext'
import { Composer, type ComposerShellAction } from './Composer'
import { Timeline } from './Timeline'
import { RunActivityBar } from './RunActivityBar'
import { RuntimeHealthNotice } from './RuntimeHealth'
import { useAppStore } from '../store/useAppStore'
import { trackEvent } from '../lib/analytics'
import { dismissAppKeyboard } from '../lib/app-keyboard'
import { OPEN_CANVAS_EVENT, type OpenCanvasRequest } from '../lib/canvas-links'
import { workspacePathLinkTarget } from '../lib/file-viewer'
import { OPEN_WORKSPACE_PATH_EVENT, type OpenWorkspacePathRequest } from '../lib/workspace-path-links'
import { isWelcomeSession } from '../lib/welcome-session'
import { useFileViewer } from './file-viewer/FileViewerContext'

function AndroidKeyboardBody({ bottomInset, children }: { bottomInset: number; children: ReactNode }) {
  // Edge-to-edge Android draws the chat body flush to the bottom of the window.
  // Driving paddingBottom directly from KeyboardProvider's live IME height
  // (floored by the navigation-bar safe area) tracks IME toolbar/candidate-strip
  // resizes, foldable geometry changes, and chat switches without stale frames.
  const { height } = useReanimatedKeyboardAnimation()
  const animatedStyle = useAnimatedStyle(() => ({
    paddingBottom: Math.max(-height.value, bottomInset),
  }), [bottomInset])
  return <Reanimated.View style={[styles.body, animatedStyle]}>{children}</Reanimated.View>
}

export function ChatScreen({ sessionId, compact, inlineInspectorAvailable, sidebarCollapsed, onToggleSidebar, onBack, onOptions, onSearch, onToggleInspector, onReview, onChanges, onSetupServer, onOpenMcp, onShellAction }: { sessionId: string; compact: boolean; inlineInspectorAvailable: boolean; sidebarCollapsed: boolean; onToggleSidebar: () => void; onBack: () => void; onOptions: () => void; onSearch: () => void; onToggleInspector: () => void; onReview: (runId: string) => void; onChanges: () => void; onSetupServer: () => void; onOpenMcp: () => void; onShellAction: (action: ComposerShellAction) => void }) {
  const colors = usePalette()
  const insets = useSafeAreaInsets()
  const { openAbsoluteFile, openWorkspace } = useFileViewer()
  const welcome = isWelcomeSession(sessionId)
  const [scrollRequest, setScrollRequest] = useState(0)
  const [outputsOpen, setOutputsOpen] = useState(false)
  const [canvasName, setCanvasName] = useState<string | null>(null)
  const [nonIOSKeyboardVisible, setNonIOSKeyboardVisible] = useState(() => Platform.OS !== 'ios' && KeyboardController.isVisible())
  const [iosKeyboard, dispatchIOSKeyboard] = useReducer(reduceIOSKeyboardLifecycle, AppState.currentState === 'active', initialIOSKeyboardLifecycle)
  const keyboardVisible = Platform.OS === 'ios' ? iosKeyboard.visible : nonIOSKeyboardVisible
  // During interactive iOS dismissal, `visible` clears at willHide while the
  // keyboard-avoidance frame remains active until didHide. Keep the composer
  // in its constrained layout for that full interval so its rails cannot grow
  // into the still keyboard-reduced viewport and hide the toolbar.
  const composerKeyboardConstrained = Platform.OS === 'ios' ? iosKeyboard.avoidanceEnabled : keyboardVisible
  const [keyboardSettleRequest, setKeyboardSettleRequest] = useState(0)
  const backend = useAppStore(state => state.sessions.find(value => value.id === sessionId)?.backend)
  const completeIOSKeyboardControllerHide = useCallback(() => {
    if (Platform.OS !== 'ios') return
    dispatchIOSKeyboard({ type: 'keyboard-did-hide' })
    setKeyboardSettleRequest(value => value + 1)
  }, [])
  const syncNonIOSKeyboardEnd = useCallback((visible: boolean) => {
    if (Platform.OS === 'ios') return
    setNonIOSKeyboardVisible(visible)
    setKeyboardSettleRequest(value => value + 1)
  }, [])
  useGenericKeyboardHandler({
    onEnd: event => {
      'worklet'
      if (event.height <= 0) runOnJS(completeIOSKeyboardControllerHide)()
      runOnJS(syncNonIOSKeyboardEnd)(event.height > 0)
    },
  }, [completeIOSKeyboardControllerHide, syncNonIOSKeyboardEnd])
  useEffect(() => {
    let hideFallbackTimer: ReturnType<typeof setTimeout> | null = null
    const cancelHideFallback = () => {
      if (hideFallbackTimer != null) clearTimeout(hideFallbackTimer)
      hideFallbackTimer = null
    }
    const show = Keyboard.addListener(Platform.OS === 'ios' ? 'keyboardWillShow' : 'keyboardDidShow', () => {
      if (Platform.OS === 'ios') {
        cancelHideFallback()
        dispatchIOSKeyboard({ type: 'keyboard-will-show' })
      } else {
        setNonIOSKeyboardVisible(true)
        setKeyboardSettleRequest(value => value + 1)
      }
    })
    const hide = Keyboard.addListener(Platform.OS === 'ios' ? 'keyboardWillHide' : 'keyboardDidHide', () => {
      if (Platform.OS === 'ios') {
        dispatchIOSKeyboard({ type: 'keyboard-will-hide' })
      } else {
        setNonIOSKeyboardVisible(false)
        setKeyboardSettleRequest(value => value + 1)
      }
      if (Platform.OS === 'ios') {
        cancelHideFallback()
        hideFallbackTimer = setTimeout(() => {
          hideFallbackTimer = null
          dispatchIOSKeyboard({ type: 'keyboard-hide-timeout' })
          setKeyboardSettleRequest(value => value + 1)
        }, IOS_KEYBOARD_HIDE_FALLBACK_MS)
      }
    })
    const didShow = Platform.OS === 'ios' ? Keyboard.addListener('keyboardDidShow', () => {
      cancelHideFallback()
      dispatchIOSKeyboard({ type: 'keyboard-did-show' })
      setKeyboardSettleRequest(value => value + 1)
    }) : null
    const didHide = Platform.OS === 'ios' ? Keyboard.addListener('keyboardDidHide', () => {
      cancelHideFallback()
      dispatchIOSKeyboard({ type: 'keyboard-did-hide' })
      setKeyboardSettleRequest(value => value + 1)
    }) : null
    const appState = AppState.addEventListener('change', state => {
      // iOS can skip its keyboard hide notification while backgrounding. The
      // persistent app shell and native app delegate both end editing whenever
      // the scene resigns active, so revoke avoidance geometry on that exact
      // transition instead of waiting for a hide completion that may not come.
      if (Platform.OS === 'ios') {
        if (state !== 'active') cancelHideFallback()
        if (state === 'active' || state === 'inactive' || state === 'background') {
          dispatchIOSKeyboard({ type: 'app-state', status: state })
        }
        if (state === 'active') setKeyboardSettleRequest(value => value + 1)
      } else if (state !== 'active') setNonIOSKeyboardVisible(false)
    })
    return () => {
      cancelHideFallback()
      show.remove()
      hide.remove()
      didShow?.remove()
      didHide?.remove()
      appState.remove()
    }
  }, [])
  // Canvas links render deep inside the timeline list and reach this screen's sheet through a device event (see canvas-links.ts).
  useEffect(() => {
    const subscription = DeviceEventEmitter.addListener(OPEN_CANVAS_EVENT, (request: OpenCanvasRequest) => {
      if (request.sessionId && request.sessionId !== sessionId) return
      dismissAppKeyboard()
      setCanvasName(request.name)
    })
    return () => subscription.remove()
  }, [sessionId])
  // Path links arrive the same way. Inside this chat's cwd they open in the workspace browser; any other file on the server opens by itself.
  useEffect(() => {
    const subscription = DeviceEventEmitter.addListener(OPEN_WORKSPACE_PATH_EVENT, (request: OpenWorkspacePathRequest) => {
      if (request.sessionId !== sessionId) return
      dismissAppKeyboard()
      const target = workspacePathLinkTarget(request.href, useAppStore.getState().sessions.find(value => value.id === sessionId)?.cwd)
      if (target.kind === 'workspace') openWorkspace(sessionId, target.path)
      else if (target.kind === 'absolute') openAbsoluteFile(sessionId, target.path)
      else Alert.alert('Cannot open this path', `This link does not name a file on the server.\n\n${target.path}`)
    })
    return () => subscription.remove()
  }, [openAbsoluteFile, openWorkspace, sessionId])
  const bodyChildren = (
    <>
      <View style={styles.timeline}>
        <Timeline sessionId={sessionId} scrollRequest={scrollRequest} keyboardVisible={keyboardVisible} keyboardSettleRequest={keyboardSettleRequest} bottomInset={0} onReview={onReview} />
      </View>
      {!welcome ? <RunActivityBar sessionId={sessionId} /> : null}
      {!welcome ? <CodexInteractionShelf /> : null}
      {!welcome ? <ClaudeInteractionShelf /> : null}
      {!welcome ? <SessionInteractionShelf sessionId={sessionId} /> : null}
      <View
        style={[styles.composerDock, {
          paddingBottom: Platform.OS === 'ios'
            ? iosKeyboard.avoidanceEnabled ? 0 : insets.bottom
            : Platform.OS === 'android'
              ? 0
              : keyboardVisible ? 0 : insets.bottom,
        }]}
      >
        <Composer sessionId={sessionId} keyboardVisible={composerKeyboardConstrained} onSent={() => setScrollRequest(value => value + 1)} onOpenMcp={onOpenMcp} onShellAction={onShellAction} />
      </View>
    </>
  )
  const content = (
    <View style={[styles.root, { backgroundColor: colors.background }]}>
      <ChatHeader sessionId={sessionId} compact={compact} inlineInspectorAvailable={inlineInspectorAvailable} sidebarCollapsed={sidebarCollapsed} onToggleSidebar={onToggleSidebar} onBack={onBack} onOptions={onOptions} onSearch={onSearch} onFiles={() => { trackEvent('open_file_clicked'); dismissAppKeyboard(); openWorkspace(sessionId) }} outputsOpen={outputsOpen} onOutputs={() => { dismissAppKeyboard(); setOutputsOpen(true) }} onToggleInspector={onToggleInspector} onSetupServer={onSetupServer} />
      {!welcome && backend ? <RuntimeHealthNotice backend={backend} sessionId={sessionId} /> : null}
      {Platform.OS === 'android' ? (
        <AndroidKeyboardBody bottomInset={insets.bottom}>{bodyChildren}</AndroidKeyboardBody>
      ) : (
        <KeyboardAvoidingView
          style={styles.body}
          behavior={Platform.OS === 'ios' ? 'padding' : undefined}
          enabled={Platform.OS !== 'ios' || iosKeyboard.avoidanceEnabled}
          // App.tsx lays this view out below the top safe area, while iOS reports
          // keyboard frames in full-screen coordinates. Correct that offset or
          // the composer toolbar can remain underneath the keyboard on notched
          // and Dynamic Island phones.
          keyboardVerticalOffset={Platform.OS === 'ios' ? insets.top : 0}
        >
          {bodyChildren}
        </KeyboardAvoidingView>
      )}
      {!welcome ? <ChatOutputsPanel sessionId={sessionId} visible={outputsOpen} onClose={() => setOutputsOpen(false)} onReview={onReview} onChanges={onChanges} onOpenCanvas={setCanvasName} /> : null}
      {!welcome ? <CanvasSheet sessionId={sessionId} name={canvasName} onClose={() => setCanvasName(null)} /> : null}
    </View>
  )
  if (welcome) return content
  return (
    <CodexRuntimeProvider sessionId={sessionId}>
      <ClaudeRuntimeProvider sessionId={sessionId}>
        <CursorRuntimeProvider sessionId={sessionId}>{content}</CursorRuntimeProvider>
      </ClaudeRuntimeProvider>
    </CodexRuntimeProvider>
  )
}
const styles = StyleSheet.create({
  root: { flex: 1, minWidth: 0 },
  body: { flex: 1, minHeight: 0 },
  timeline: { flex: 1, minHeight: 0, overflow: 'hidden' },
  composerDock: { flexShrink: 0 },
})
