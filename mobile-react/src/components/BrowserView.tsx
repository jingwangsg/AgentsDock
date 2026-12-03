import { useEffect, useRef, useState } from 'react'
import { BackHandler, Platform, Pressable, StyleSheet, View } from 'react-native'
import WebView, { type WebViewMessageEvent, type WebViewNavigation, type WebViewProps } from 'react-native-webview'
import { ArrowLeft, ArrowRight, RotateCw } from 'lucide-react-native'
import { releaseBrowserRouting, routeBrowserThroughServer, suspendBrowserRouting } from 'agentsdock-browser-loopback'
import { browserAddressURL } from '../lib/surfaces'
import { client, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import type { Surface } from '../types'
import { Text, TextInput } from './AppText'
import { IconButton, Loading } from './ui'

const RENDERER_CRASH_WINDOW_MS = 10_000
// Suppress react-native-webview's built-in opaque white loading/error overlays: its reload()
// unconditionally forces viewState='LOADING' on Android and iOS, covering the page with a
// hardcoded white screen and default ActivityIndicator that stays stuck forever if reload()
// is a no-op (for example after Android kills a backgrounded or large-page render process).
const renderNoNativeOverlay = () => <></>

// Reports document.title after a page loads and whenever it retitles itself. The web view runs
// injected script only for pages that loaded, so its own error page never names the tab.
const REPORT_PAGE_TITLE = `(function () {
  var reported = null;
  function report() {
    if (document.title === reported) return;
    reported = document.title;
    window.ReactNativeWebView.postMessage(JSON.stringify({ agentsdockPageTitle: reported }));
  }
  report();
  new MutationObserver(report).observe(document.head || document.documentElement, { childList: true, subtree: true, characterData: true });
})();
true;`

function isAllowedBrowserRequest(url: string): boolean {
  if (url === 'about:blank') return true
  try {
    const parsed = new URL(url)
    return (parsed.protocol === 'http:' || parsed.protocol === 'https:') && Boolean(parsed.hostname)
  } catch {
    return false
  }
}

function safeBrowserURL(raw: string | null | undefined): string {
  const trimmed = raw?.trim() ?? ''
  return trimmed && isAllowedBrowserRequest(trimmed) ? trimmed : ''
}

/** A browser tab: a web view with an address bar; the tab record follows the page so other devices see where it is. */
export function BrowserView({ surface }: { surface: Surface }) {
  const colors = usePalette()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const updateSurface = useAppStore(state => state.updateSurface)
  // The tab's own cookies, web storage and service workers, as a desktop tab has its own partition: in the shared
  // storage a localhost cookie reaches every port on every server, and the incognito web views elsewhere delete every
  // cookie. A deleted tab's profile stays on disk: the web view cannot delete a profile this process loaded.
  const webViewProfile = `agentsdock-browser-${encodeURIComponent(activeProfileId ?? 'none')}-${surface.id}`
  const view = useRef<WebView>(null)
  // Later navigation changes `uri`; the web view reloads only when it changes.
  const [uri, setUri] = useState(() => safeBrowserURL(surface.url))
  const [currentUrl, setCurrentUrl] = useState(() => safeBrowserURL(surface.url))
  const [address, setAddress] = useState(() => safeBrowserURL(surface.url))
  const [history, setHistory] = useState({ canGoBack: false, canGoForward: false })
  const [webViewInstance, setWebViewInstance] = useState(0)
  const [loadProgress, setLoadProgress] = useState<number | null>(null)
  const [pageCommitted, setPageCommitted] = useState(false)
  const [pageError, setPageError] = useState<string | null>(null)
  const [rendererCrashed, setRendererCrashed] = useState(false)
  const hasPageError = useRef(false)
  const lastRendererCrashAt = useRef(0)
  // Pages load through the selected server's network, its localhost included as on the desktop;
  // the page waits until that routing is in place. A server that cannot dial a named host gets
  // localhost only, as before.
  const allHosts = useAppStore(state => state.health?.capabilities?.browser_tunnel_hosts_v1?.available === true)
  const [routingState, setRoutingState] = useState<{ profile: string; status: 'pending' | 'routed' | 'unavailable' }>(() => ({
    profile: webViewProfile,
    status: 'pending',
  }))
  const routing = routingState.profile === webViewProfile ? routingState.status : 'pending'
  // A new connection (another address of the server) is unvalidated until its health check: route once it is.
  const connected = useAppStore(state => state.connected)
  const validationRevision = useAppStore(state => state.validationRevision)
  // Release the process-wide Android proxy override only when this tab unmounts or switches profile.
  useEffect(() => {
    hasPageError.current = false
    setPageCommitted(false)
    setLoadProgress(null)
    setPageError(null)
    setRendererCrashed(false)
    lastRendererCrashAt.current = 0
    return () => {
      void releaseBrowserRouting(webViewProfile)
    }
  }, [webViewProfile])
  useEffect(() => {
    if (!connected || !client.isValidated) {
      // Keep the fail-closed proxy installed while this WebView stays mounted, so background requests
      // from a server localhost page cannot fall through directly to the phone's own localhost.
      void suspendBrowserRouting(webViewProfile)
      return
    }
    let current = true
    const tunnel = new URL(client.url(`/api/sessions/${encodeURIComponent(surface.id)}/ports/`))
    // The server's own address stays direct: the app's other web views load from it. Not when it is a
    // loopback literal (adb reverse): a page's localhost must stay the server's, as on the desktop.
    // Read from the string: React Native's URL.hostname stops at the first colon of an IPv6 literal.
    const serverHost = tunnel.toString().match(/^https?:\/\/(?:[^@/]+@)?(\[[^\]]+\]|[^:/?#]+)/)?.[1] ?? ''
    const directHosts = serverHost && !/^(localhost|127\.\d+\.\d+\.\d+|\[::1\])$/i.test(serverHost) ? [serverHost] : []
    tunnel.protocol = tunnel.protocol === 'https:' ? 'wss:' : 'ws:'
    const token = client.authHeaders()['X-ZenithDock-Token'] ?? ''
    routeBrowserThroughServer(webViewProfile, tunnel.toString(), token, directHosts, allHosts)
      .then(routed => { if (current) setRoutingState({ profile: webViewProfile, status: routed ? 'routed' : 'unavailable' }) })
      .catch(() => { if (current) setRoutingState({ profile: webViewProfile, status: 'unavailable' }) })
    return () => {
      current = false
    }
  }, [webViewProfile, allHosts, connected, validationRevision])
  useEffect(() => {
    if (Platform.OS !== 'android' || !history.canGoBack || rendererCrashed) return
    const subscription = BackHandler.addEventListener('hardwareBackPress', () => {
      hasPageError.current = false
      setPageError(null)
      view.current?.goBack()
      return true
    })
    return () => subscription.remove()
  }, [history.canGoBack, rendererCrashed])
  const navigated = (state: WebViewNavigation) => {
    setHistory({ canGoBack: state.canGoBack, canGoForward: state.canGoForward })
    if (!state.url || state.url === 'about:blank' || !isAllowedBrowserRequest(state.url)) return
    setCurrentUrl(state.url)
    setAddress(state.url)
    if (connected && client.isValidated && !state.loading && state.url !== surface.url) {
      void updateSurface(surface.id, { url: state.url }, profileGeneration)
    }
  }
  const titled = (event: WebViewMessageEvent) => {
    let title: unknown
    try {
      title = (JSON.parse(event.nativeEvent.data) as { agentsdockPageTitle?: unknown }).agentsdockPageTitle
    } catch {
      return
    }
    const trimmed = typeof title === 'string' ? title.trim() : ''
    if (connected && client.isValidated && trimmed && trimmed !== surface.page_title) {
      void updateSurface(surface.id, { page_title: trimmed }, profileGeneration)
    }
  }
  const isPendingInitialBlank = (url?: string) => url === 'about:blank' && uri !== 'about:blank'

  const restartWebView = (targetUrl?: string) => {
    const next = targetUrl || currentUrl || uri
    if (next && next !== uri) setUri(next)
    if (next) setCurrentUrl(next)
    hasPageError.current = false
    setRendererCrashed(false)
    setPageError(null)
    setPageCommitted(false)
    setLoadProgress(next ? 0.1 : null)
    setHistory({ canGoBack: false, canGoForward: false })
    setWebViewInstance(value => value + 1)
  }

  const goBack = () => {
    hasPageError.current = false
    setPageError(null)
    view.current?.goBack()
  }

  const goForward = () => {
    hasPageError.current = false
    setPageError(null)
    view.current?.goForward()
  }

  const reload = () => {
    if (!uri) return
    const hadErrorWithoutHistory = hasPageError.current && !history.canGoBack
    hasPageError.current = false
    setPageError(null)
    if (rendererCrashed) {
      lastRendererCrashAt.current = 0
      restartWebView()
      return
    }
    if (!pageCommitted || hadErrorWithoutHistory) {
      restartWebView()
      return
    }
    setLoadProgress(0.1)
    view.current?.reload()
  }

  const handleLoadStart: NonNullable<WebViewProps['onLoadStart']> = event => {
    // On Android, Chromium loads an internal error document right after onReceivedError,
    // which fires doUpdateVisitedHistory -> onLoadStart with the failing URL. Keep our
    // themed error overlay active until the user explicitly retries or navigates away.
    if (isPendingInitialBlank(event.nativeEvent.url) || hasPageError.current) return
    setLoadProgress(prev => (prev !== null && prev > 0.1 ? prev : 0.1))
    // On Android, RNCWebViewClient fires onLoadStart from doUpdateVisitedHistory once response
    // headers commit; iOS fires it before headers arrive, so iOS waits for load progress / end.
    if (Platform.OS === 'android') setPageCommitted(true)
  }

  const handleLoadProgress: NonNullable<WebViewProps['onLoadProgress']> = event => {
    if (isPendingInitialBlank(event.nativeEvent.url) || hasPageError.current) return
    const progress = event.nativeEvent.progress
    if (progress >= 0.25) setPageCommitted(true)
    setLoadProgress(progress >= 1 ? null : Math.max(0.08, progress))
  }

  const handleLoadEnd: NonNullable<WebViewProps['onLoadEnd']> = event => {
    if (isPendingInitialBlank(event.nativeEvent.url)) return
    setLoadProgress(null)
    if (!('code' in event.nativeEvent) && !hasPageError.current) setPageCommitted(true)
  }

  const handleError: NonNullable<WebViewProps['onError']> = event => {
    event.preventDefault?.()
    const { code, description } = event.nativeEvent
    // -3 (Android ERR_ABORTED) and -999 (iOS NSURLErrorCancelled): a newer load replaced this one.
    if (code === -3 || code === -999) return
    hasPageError.current = true
    setLoadProgress(null)
    setPageCommitted(false)
    setPageError(description || 'Could not load this page.')
  }

  const handleRendererGone = () => {
    const now = Date.now()
    if (now - lastRendererCrashAt.current < RENDERER_CRASH_WINDOW_MS) {
      hasPageError.current = false
      setLoadProgress(null)
      setPageError(null)
      setPageCommitted(true)
      setRendererCrashed(true)
      return
    }
    lastRendererCrashAt.current = now
    restartWebView()
  }

  const submit = () => {
    const next = browserAddressURL(address)
    if (!next) return
    if (rendererCrashed) {
      lastRendererCrashAt.current = 0
      restartWebView(next)
      return
    }
    if (next === uri && currentUrl === next) {
      reload()
      return
    }
    hasPageError.current = false
    setPageError(null)
    setLoadProgress(0.1)
    if (next === uri && currentUrl !== next) {
      view.current?.injectJavaScript(`window.location.href = ${JSON.stringify(next)}; true;`)
    } else {
      setUri(next)
    }
    setCurrentUrl(next)
  }
  // An unrouted page loads from the phone, so its localhost is the phone's. On iOS the loopback addresses always
  // are: WebKit sends 127.x and [::1] past any proxy, and only the name localhost reaches the server.
  const displayedUrl = currentUrl || uri
  const loopbackHost = /^https?:\/\/(localhost|127\.\d+\.\d+\.\d+|\[::1\])(:|\/|\?|#|$)/i.exec(displayedUrl)?.[1]
  const localhostOnPhone = loopbackHost !== undefined && (routing === 'unavailable' || (Platform.OS === 'ios' && loopbackHost.toLowerCase() !== 'localhost'))
  const showInitialLoading = Boolean(uri) && routing !== 'pending' && !pageCommitted && !pageError && !rendererCrashed
  const overlayMessage = rendererCrashed
    ? 'The browser render process stopped unexpectedly.'
    : pageError
  return <View style={styles.root}>
    <View style={[styles.toolbar, { borderColor: colors.border, backgroundColor: colors.background }]}>
      <IconButton icon={ArrowLeft} size={16} label="Back" disabled={!history.canGoBack || rendererCrashed} onPress={goBack} />
      <IconButton icon={ArrowRight} size={16} label="Forward" disabled={!history.canGoForward || rendererCrashed} onPress={goForward} />
      <TextInput
        value={address}
        onChangeText={setAddress}
        onSubmitEditing={submit}
        placeholder="Enter a URL or search"
        placeholderTextColor={colors.muted}
        autoCapitalize="none"
        autoCorrect={false}
        keyboardType="url"
        returnKeyType="go"
        selectTextOnFocus
        accessibilityLabel="Address"
        testID="browser-address"
        style={[styles.address, { color: colors.text, backgroundColor: colors.raised, borderColor: colors.border }]}
      />
      <IconButton icon={RotateCw} size={16} label="Reload" testID="browser-reload" disabled={!uri} onPress={reload} />
    </View>
    {localhostOnPhone
      ? <Text style={[styles.notice, { color: colors.muted, borderColor: colors.border }]}>This phone's web view cannot reach the server's localhost; localhost here is the phone.</Text>
      : null}
    {!uri
      ? <View style={styles.empty}><Text style={{ color: colors.muted, fontSize: 13 }}>Enter an address above to open a page.</Text></View>
      : routing === 'pending'
        ? <View testID="browser-connecting" style={[styles.empty, { backgroundColor: colors.background }]}><Loading label="Connecting…" /></View>
        : <View style={[styles.viewport, { backgroundColor: colors.background }]}>
            {!rendererCrashed
              ? <WebView
                  // A web view takes its profile once, before its first load; bumping webViewInstance
                  // mounts a fresh view with the same profile if the render process terminates.
                  key={`${webViewProfile}:${webViewInstance}`}
                  webViewProfile={webViewProfile}
                  ref={view}
                  source={{ uri }}
                  originWhitelist={['http://*', 'https://*', 'about:blank']}
                  onShouldStartLoadWithRequest={request => isAllowedBrowserRequest(request.url)}
                  // Without profile support Android web views share one HTTP cache keyed by URL, so a tab would show, and
                  // take the title of, the page another server returned for the same address, such as one localhost port
                  // on two servers. No effect on iOS, where the profile's data store has its own cache.
                  cacheEnabled={false}
                  onNavigationStateChange={navigated}
                  onLoadStart={handleLoadStart}
                  onLoadProgress={handleLoadProgress}
                  onLoadEnd={handleLoadEnd}
                  onError={handleError}
                  onRenderProcessGone={handleRendererGone}
                  onContentProcessDidTerminate={handleRendererGone}
                  renderLoading={renderNoNativeOverlay}
                  renderError={renderNoNativeOverlay}
                  injectedJavaScript={REPORT_PAGE_TITLE}
                  onMessage={titled}
                  setSupportMultipleWindows={false}
                  // As on Android: an edge swipe does not walk the page history; Back and Forward are the buttons.
                  allowsBackForwardNavigationGestures={false}
                  style={styles.web}
                />
              : null}
            {showInitialLoading
              ? <View testID="browser-loading" style={[styles.overlay, { backgroundColor: colors.background }]}>
                  <Loading label="Loading page…" />
                </View>
              : null}
            {overlayMessage
              ? <View testID="browser-error" style={[styles.overlay, { backgroundColor: colors.background }]}>
                  <Text style={[styles.errorTitle, { color: colors.text }]}>
                    {rendererCrashed ? 'Page stopped unexpectedly' : 'Could not load page'}
                  </Text>
                  <Text selectable style={[styles.errorDetail, { color: colors.muted }]}>{overlayMessage}</Text>
                  <Pressable
                    testID="browser-retry"
                    accessibilityRole="button"
                    accessibilityLabel="Reload page"
                    onPress={reload}
                    style={({ pressed }) => [styles.retryButton, { backgroundColor: colors.blue, opacity: pressed ? 0.7 : 1 }]}
                  >
                    <RotateCw size={14} color={colors.textOnAccent} />
                    <Text style={[styles.retryLabel, { color: colors.textOnAccent }]}>Reload</Text>
                  </Pressable>
                </View>
              : null}
            {loadProgress !== null && !overlayMessage
              ? <View pointerEvents="none" testID="browser-progress-track" style={styles.progressTrack}>
                  <View style={[styles.progressFill, { backgroundColor: colors.blue, width: `${Math.round(loadProgress * 100)}%` }]} />
                </View>
              : null}
          </View>}
  </View>
}

const styles = StyleSheet.create({
  root: { flex: 1, minHeight: 0 },
  toolbar: { minHeight: 48, borderBottomWidth: StyleSheet.hairlineWidth, paddingHorizontal: 6, paddingVertical: 4, flexDirection: 'row', alignItems: 'center', gap: 2 },
  address: { flex: 1, minHeight: 36, marginHorizontal: 4, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, paddingVertical: 0, fontSize: 14 },
  notice: { paddingHorizontal: 12, paddingVertical: 6, borderBottomWidth: StyleSheet.hairlineWidth, fontSize: 12 },
  viewport: { flex: 1, minHeight: 0 },
  web: { flex: 1 },
  empty: { flex: 1, alignItems: 'center', justifyContent: 'center', padding: 24 },
  overlay: { position: 'absolute', top: 0, right: 0, bottom: 0, left: 0, alignItems: 'center', justifyContent: 'center', padding: 24, gap: 10 },
  errorTitle: { fontSize: 16, fontWeight: '700', textAlign: 'center' },
  errorDetail: { fontSize: 13, textAlign: 'center', maxWidth: 340 },
  retryButton: { marginTop: 4, minHeight: 38, paddingHorizontal: 16, borderRadius: 8, flexDirection: 'row', alignItems: 'center', gap: 6 },
  retryLabel: { fontSize: 13, fontWeight: '700' },
  progressTrack: { position: 'absolute', top: 0, left: 0, right: 0, height: 2 },
  progressFill: { height: 2 },
})
