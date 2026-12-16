import fs from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import test from 'node:test'
import assert from 'node:assert/strict'

const read = relative => fs.readFileSync(path.resolve(relative), 'utf8')
const config = JSON.parse(read('app.json')).expo
const terminal = read('src/components/TerminalView.tsx')
const nativeTerminal = read('src/components/terminal/TerminalViewport.native.tsx')
const terminalPage = read('scripts/terminal-page-entry.ts')
const terminalProtocol = read('src/terminal/terminalProtocol.ts')
const terminalModule = JSON.parse(read('modules/agentsdock-native-terminal/expo-module.config.json'))
const sidebar = read('src/components/Sidebar.tsx')
const workspace = read('src/components/file-viewer/WorkspaceFileViewerModal.tsx')
const preview = read('src/components/file-viewer/FilePreview.tsx')
const appShell = read('src/components/AppShell.tsx')
const dialogs = read('src/components/Dialogs.tsx')
const cleartextPlugin = read('plugins/withAndroidCleartextTraffic.cjs')
const releaseSigningPlugin = read('plugins/withAndroidReleaseSigning.cjs')
const sideloadUpdaterPlugin = read('plugins/withAndroidSideloadUpdater.cjs')
const updaterModule = JSON.parse(read('modules/agentsdock-android-updater/expo-module.config.json'))
const updaterNative = read('modules/agentsdock-android-updater/android/src/main/java/com/zhengyiluo/agentsdock/updater/AgentsDockAndroidUpdaterModule.kt')
const updaterUi = read('src/components/AndroidUpdater.tsx')
const updaterStore = read('src/store/useAndroidUpdaterStore.ts')
const chatScreen = read('src/components/ChatScreen.tsx')
const keyboardControllerPatch = read('patches/react-native-keyboard-controller@1.21.9.patch')

test('Android release identity, LAN access, keyboard resize, icon, and notification metadata are explicit', () => {
  assert.equal(config.android.package, 'com.zhengyiluo.agentsdock')
  assert.equal(config.android.versionCode, 216)
  assert.equal(config.android.usesCleartextTraffic, true)
  assert.equal(config.android.allowBackup, false)
  assert.equal(config.android.softwareKeyboardLayoutMode, 'resize')
  assert.deepEqual(config.android.blockedPermissions, [
    'android.permission.SYSTEM_ALERT_WINDOW',
    'android.permission.READ_EXTERNAL_STORAGE',
    'android.permission.WRITE_EXTERNAL_STORAGE',
  ])
  assert.ok(config.android.adaptiveIcon.foregroundImage)
  const notifications = config.plugins.find(value => Array.isArray(value) && value[0] === 'expo-notifications')
  assert.ok(notifications)
  assert.equal(notifications[1].defaultChannel, 'default')
  assert.ok(config.plugins.includes('./plugins/withAndroidCleartextTraffic.cjs'))
  assert.ok(config.plugins.includes('./plugins/withAndroidReleaseSigning.cjs'))
  assert.ok(config.plugins.includes('./plugins/withAndroidSideloadUpdater.cjs'))
  assert.match(cleartextPlugin, /require\('expo\/config-plugins'\)/)
  assert.doesNotMatch(cleartextPlugin, /require\('@expo\/config-plugins'\)/)
  assert.match(cleartextPlugin, /android:usesCleartextTraffic.*=.*'true'/)
  assert.match(releaseSigningPlugin, /AGENTSDOCK_ANDROID_KEYSTORE_PATH/)
  assert.match(releaseSigningPlugin, /signingConfig signingConfigs\.release/)
  assert.match(releaseSigningPlugin, /Android release signing is required/)
  const unsafeSigningFallback = /process\.env\.[A-Z_]+\s*\?\?\s*['"][^'"]+['"]/
  assert.doesNotMatch(releaseSigningPlugin, unsafeSigningFallback)
  assert.match(sideloadUpdaterPlugin, /flavorDimensions \+= "distribution"/)
  assert.match(sideloadUpdaterPlugin, /REQUEST_INSTALL_PACKAGES/)
})

test('Android AsyncStorage holds the chat snapshot cache instead of its 6 MB default', async () => {
  assert.ok(config.plugins.includes('./plugins/withAndroidAsyncStorageSize.cjs'))
  const plugin = createRequire(import.meta.url)(path.resolve('plugins/withAndroidAsyncStorageSize.cjs'))
  const mod = plugin({ name: 'AgentsDock', slug: 'agentsdock' }).mods.android.gradleProperties
  const modRequest = { platform: 'android', modName: 'gradleProperties', projectRoot: '.', platformProjectRoot: 'android', introspect: true }
  const result = await mod({ modResults: [{ type: 'property', key: 'AsyncStorage_db_size_in_MB', value: '6' }], modRequest })
  assert.deepEqual(result.modResults, [{ type: 'property', key: 'AsyncStorage_db_size_in_MB', value: '64' }])
})

test('Android chat body consumes edge-to-edge IME insets instead of sitting under the keyboard', () => {
  assert.equal(config.android.softwareKeyboardLayoutMode, 'resize')
  assert.match(chatScreen, /function AndroidKeyboardBody\(\{ bottomInset, children \}: \{ bottomInset: number; children: ReactNode \}\) \{[\s\S]*?useReanimatedKeyboardAnimation\(\)[\s\S]*?paddingBottom: Math\.max\(-height\.value, bottomInset\)/)
  assert.match(chatScreen, /Platform\.OS === 'android' \? \(\s*<AndroidKeyboardBody bottomInset=\{insets\.bottom\}>\{bodyChildren\}<\/AndroidKeyboardBody>/)
  assert.match(chatScreen, /paddingBottom: Platform\.OS === 'ios'[\s\S]*?: Platform\.OS === 'android'[\s\S]*?\? 0[\s\S]*?: keyboardVisible \? 0 : insets\.bottom/)
  assert.match(keyboardControllerPatch, /src\/components\/KeyboardAvoidingView\/hooks\.ts/)
  assert.match(keyboardControllerPatch, /e\.height > 0 && e\.progress === 1[\s\S]*?heightWhenOpened\.value = e\.height/)
})

test('Android sideload updater is signer-pinned while the Play flavor has no install permission', () => {
  assert.deepEqual(updaterModule.platforms, ['android'])
  assert.match(updaterNative, /EXPECTED_PACKAGE_NAME = "com\.zhengyiluo\.agentsdock"/)
  assert.match(updaterNative, /EXPECTED_SIGNER_SHA256 = "3ff67f11c62187c52f18e48e7ecd3cf25aa1fcf21ba0477c9eb9e3feeab82e5a"/)
  assert.match(updaterNative, /PackageInstaller\.SessionParams/)
  assert.match(updaterNative, /canRequestPackageInstalls/)
  assert.match(updaterNative, /actualSha256\.equals/)
  assert.match(updaterNative, /archiveVersionCode != request\.versionCode/)
  assert.match(updaterUi, /AndroidUpdateCoordinator/)
  assert.match(updaterUi, /AndroidUpdateSettings/)
  assert.match(updaterStore, /latestAndroidUpdate/)
  assert.match(updaterStore, /installAndroidPackageAsync/)
})

test('Android and iOS both use the bundled xterm WebView', () => {
  assert.deepEqual(terminalModule.platforms, ['apple'])
  assert.match(terminal, /<TerminalViewport/)
  assert.ok(!fs.existsSync(path.resolve('src/components/terminal/TerminalViewport.ios.tsx')))
  assert.ok(!fs.existsSync(path.resolve('src/components/terminal/TerminalViewport.android.tsx')))
  assert.match(nativeTerminal, /TERMINAL_PAGE_JS/)
  assert.match(terminalPage, /url: config\.socketURL/)
  assert.match(terminalProtocol, /new WebSocket\(url\)/)
  assert.match(nativeTerminal, /Content-Security-Policy/)
  assert.match(nativeTerminal, /onShouldStartLoadWithRequest/)
  assert.match(nativeTerminal, /onRenderProcessGone/)
  assert.match(nativeTerminal, /Clipboard\.setStringAsync/)
  assert.doesNotMatch(terminal, /from 'agentsdock-native-terminal'/)
})

test('file and folder text entry no longer depends on iOS-only Alert.prompt', () => {
  assert.doesNotMatch(sidebar, /Alert\.prompt/)
  assert.doesNotMatch(workspace, /Alert\.prompt/)
  assert.match(sidebar, /useTextPrompt\(\)/)
  assert.match(workspace, /useTextPrompt\(\)/)
})

test('PDFs render in the bundled pdf.js page on both platforms and build metadata has platform-safe fallbacks', () => {
  // Android's WebView has no PDF renderer; iOS shows the same PdfDocumentView page.
  assert.match(preview, /kind === 'pdf' && !error && !tooLargeForPdf && \(localPreview \|\| \(Platform\.OS === 'android' && loading\)\)/)
  assert.match(preview, /<PdfDocumentView [^>]*uri=\{localPreview\} onError=\{setError\}>/)
  assert.doesNotMatch(preview, /testID="file-viewer-pdf"/)
  assert.match(dialogs, /Platform\.OS === 'android' \? appConfig\.expo\.android\.versionCode : appConfig\.expo\.ios\.buildNumber/)
})

test('closing Chat details unblocks file previews on Android without waiting for iOS-only Modal onDismiss', () => {
  assert.match(appShell, /const closeOptions = useCallback\(\(\) => \{[\s\S]*?scheduleOptionsDismissal\(\)/)
  assert.match(appShell, /if \(Platform\.OS !== 'ios'\) \{[\s\S]*?requestAnimationFrame\(\(\) => \{[\s\S]*?finishOptionsDismissalRef\.current\(\)/)
})
