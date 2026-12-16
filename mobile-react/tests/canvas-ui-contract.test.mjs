import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'

function source(relativePath) {
  return fs.readFileSync(path.resolve(relativePath), 'utf8')
}

const threads = fs.readFileSync(path.resolve('src/components/CanvasCommentThreads.tsx'), 'utf8')
const composer = source('src/components/CanvasCommentComposer.tsx')
const sheet = source('src/components/CanvasSheet.tsx')
const page = source('src/lib/canvas-page.ts')
const links = source('src/lib/canvas-links.ts')
const markdown = source('src/components/MarkdownContent.tsx')
const chatScreen = source('src/components/ChatScreen.tsx')
const panel = source('src/components/ChatOutputsPanel.tsx')
const collector = source('src/lib/chat-outputs.ts')
const client = source('src/api/AgentServerClient.ts')
const store = source('src/store/useAppStore.ts')
const types = source('src/types.ts')

test('the client exposes the canvas routes with the desktop record types', () => {
  assert.match(types, /export interface CanvasSummary \{\n  name: string\n  path: string\n  revision: number\n  size: number\n  updated_at: string\n\}/)
  assert.match(types, /export interface CanvasRecord extends Omit<CanvasSummary, 'size'> \{[\s\S]*?javascript: string\n  diagnostics: string \| null\n  runtime_version: string \| null\n  state: Record<string, unknown>/)
  assert.match(client, /listCanvases\(sessionId: string\): Promise<\{ canvases: CanvasSummary\[\]; capability\?: \{ runtime_version\?: string \| null \} \}>/)
  assert.match(client, /getCanvas\(sessionId: string, name: string, options\?: RequestDownloadOptions\): Promise<CanvasRecord>/)
  assert.match(client, /putCanvasState\(sessionId: string, name: string, state: Record<string, unknown>\)/)
  assert.match(client, /async canvasRuntimeAsset\(asset: 'shell\.html' \| 'vendor\.js', options\?: RequestDownloadOptions\): Promise<string>/)
  assert.match(client, /`\/api\/canvas-runtime\/\$\{asset\}`/)
})

test('the sheet is a full-screen sheet with the canvas name, a switcher, reload and close', () => {
  assert.match(sheet, /<Modal visible=\{name !== null\} animationType="slide" presentationStyle="fullScreen" onRequestClose=\{onClose\}>/)
  assert.match(sheet, /Canvas · \{name\}/)
  assert.match(sheet, /\{canvases\.length > 1 \? <ScrollView horizontal/, 'the switcher appears only when the chat has several canvases')
  assert.match(sheet, /<IconButton icon=\{RefreshCw\} size=\{16\} label="Reload canvas" testID="canvas-reload"/)
  assert.match(sheet, /<SheetCloseButton onPress=\{onClose\} label="Close canvas" testID="canvas-close" \/>/)
})

test('the WebView renders a page assembled in-app the way the desktop protocol handler does', () => {
  assert.match(sheet, /import WebView, \{ type WebViewMessageEvent \} from 'react-native-webview'/)
  assert.match(sheet, /buildCanvasPage\(\{ shell: runtime\.shell, vendor: runtime\.vendor, javascript: compiled\.javascript, state: stateRef\.current, theme \}\), baseUrl: CANVAS_PAGE_BASE_URL/)
  assert.match(sheet, /const CANVAS_PAGE_BASE_URL = 'about:blank'/)
  assert.match(sheet, /originWhitelist=\{\[CANVAS_PAGE_BASE_URL\]\}/)
  assert.match(sheet, /javaScriptEnabled/)
  assert.match(sheet, /onMessage=\{receive\}/)
  assert.match(sheet, /onShouldStartLoadWithRequest=\{navigation => navigation\.url === CANVAS_PAGE_BASE_URL\}/)
  // vendor.js and shell.html download once per runtime version.
  assert.match(sheet, /const runtimeAssets = new Map<string, Promise<\{ shell: string; vendor: string \}>>\(\)/)
  assert.match(sheet, /client\.canvasRuntimeAsset\('shell\.html',[\s\S]*?client\.canvasRuntimeAsset\('vendor\.js'/)
  // The theme follows the app colour scheme.
  assert.match(sheet, /const scheme = useAppColorScheme\(\)/)
  assert.match(sheet, /accent: colors\.blue, kind: scheme/)
  // Script order and the bridge target live in the pure module.
  assert.match(page, /\[BRIDGE_SHIM, input\.vendor, input\.javascript, mount\]/)
  assert.match(page, /window\.ReactNativeWebView\.postMessage\(JSON\.stringify\(\{ source: PAGE, message \}\)\)/)
  assert.match(page, /data:application\/javascript;base64,/)
})

test('a canvas opened before renders from its cached copy and downloads the record only for another bundle', () => {
  // src/lib/canvas-cache.test.ts covers the storage and the state comparison.
  assert.match(sheet, /const cached = identity \? await cachedCanvas\(identity, sessionId, name\) : null/)
  assert.match(sheet, /if \(cached && live\(\) && recordLive\.current\?\.name !== name\) \{/)
  // A copy that came without its source carries the size; one from a server without the `source` option is measured by its source.
  assert.match(sheet, /bundleCurrent = listed\?\.revision === cached\.revision && listed\.size === \(cached\.size \?\? new TextEncoder\(\)\.encode\(cached\.source \?\? ''\)\.length\)/)
  assert.match(sheet, /const fetchCanvas = \(\) => client\.getCanvas\(sessionId, name,/)
  assert.match(sheet, /current \?\?= await fetchCanvas\(\)/)
  // A runtime is cached only under the version the server's runtime route serves.
  assert.match(sheet, /version === useAppStore\.getState\(\)\.health\?\.capabilities\?\.canvas_v1\?\.runtime_version/)
  // Saved state and saved source update the cached copy, so the next open does not show an older one.
  assert.match(sheet, /cacheCanvasState\(identity, sessionId, pending\.name, saved\.state\)/)
  assert.match(sheet, /if \(identity\) cacheCanvas\(identity, sessionId, name, next\)/)
})

test('runtime messages persist state with a debounce and surface errors with a source fallback', () => {
  assert.match(sheet, /const STATE_SAVE_DELAY_MS = 400/)
  assert.match(sheet, /case 'state':[\s\S]*?pendingSave\.current = \{ name, state: stateRef\.current \}[\s\S]*?setTimeout\(\(\) => \{ void flushSave\(\) \}, STATE_SAVE_DELAY_MS\)/)
  assert.match(sheet, /if \(!pending \|\| connection !== client\) return[\s\S]*?connection\.putCanvasState\(sessionId, pending\.name, pending\.state\)/)
  assert.match(sheet, /useEffect\(\(\) => \(\) => \{ void flushSave\(\) \}, \[flushSave, name\]\)/, 'switching or closing flushes the last change')
  assert.match(sheet, /case 'error':\s+setPageError\(message\.error\)/)
  assert.match(sheet, /<Notice title="The canvas reported an error" detail=\{pageError\} actions=\{\[showSourceAction\]\} \/>/)
  assert.match(sheet, /const showSourceAction = \{ label: 'Show source', onPress: \(\) => setShowSource\(true\) \}/)
  assert.match(sheet, /<Text selectable testID="canvas-source" style=\{\[styles\.code, \{ color: colors\.text \}\]\}>\{sourceText\}<\/Text>/)
  assert.match(sheet, /code: \{ fontFamily: fonts\.mono/)
  // A compile failure shows the diagnostics instead of an empty page.
  assert.match(sheet, /const compiled = record && !record\.diagnostics && record\.javascript \? record : null/)
  // A compile failure can also be handed to the agent, like the desktop pane's "Fix with agent".
  assert.match(sheet, /<Notice title="This canvas did not compile" detail=\{record\.diagnostics \?\? '[^']+'\} actions=\{record\.diagnostics \? \[showSourceAction, \{ label: 'Fix with agent', onPress: fixWithAgent \}\] : \[showSourceAction\]\} \/>/)
})

test('a history rewind re-lists the canvases and closes the sheet when its canvas is gone', () => {
  assert.match(sheet, /if \(events\[index\]\.type === 'history_rewound'\) return events\[index\]\.seq/)
  assert.match(sheet, /const rewoundSeq = useAppStore\(state => lastRewindSeq\(state\.snapshots\[sessionId\]\?\.events \?\? EMPTY_EVENTS\)\)/)
  assert.match(sheet, /\.then\(list => list\.canvases\.some\(canvas => canvas\.name === name\)\)[\s\S]*?\.then\(present => \{ if \(present\) setReloadToken\(token => token \+ 1\); else onClose\(\) \}\)/)
})

test('markdown .canvas.tsx links open the sheet instead of Linking', () => {
  assert.match(markdown, /import \{ openCanvasLink \} from '\.\.\/lib\/canvas-links'/)
  // A Codex follow-up link fills the composer first; canvas and path links follow, Linking last.
  assert.match(markdown, /const openLink = useCallback\(\(url: string\) => \{\n    const followup = codexFollowupPrompt\(url\)/)
  // Web links take the app browser tab between the path check and the Linking fallback.
  assert.match(markdown, /if \(openCanvasLink\(url, sourceSessionId \?\? null\)\) return false\n    if \(openWorkspacePathLink\(url, sourceSessionId \?\? null\)\) return false\n    if \(isWebLink\(url\)[\s\S]{0,300}?void Linking\.openURL\(url\)/)
  assert.match(links, /export const OPEN_CANVAS_EVENT = 'agentsdock:open-canvas'/)
  assert.match(links, /const name = canvasNameFromPath\(href\)\n  if \(!name\) return false\n  openCanvas\(name, sessionId\)/)
  assert.match(links, /export function openCanvas\([^\n]+\n  DeviceEventEmitter\.emit\(OPEN_CANVAS_EVENT, \{ sessionId, name \}/)
  assert.match(page, /if \(!clean\.endsWith\(CANVAS_SUFFIX\)\) return null/)
  assert.match(chatScreen, /DeviceEventEmitter\.addListener\(OPEN_CANVAS_EVENT, \(request: OpenCanvasRequest\) => \{\n\s+if \(request\.sessionId && request\.sessionId !== sessionId\) return\n\s+dismissAppKeyboard\(\)\n\s+setCanvasName\(request\.name\)/)
  assert.match(chatScreen, /\{!welcome \? <CanvasSheet sessionId=\{sessionId\} name=\{canvasName\} onClose=\{\(\) => setCanvasName\(null\)\} \/> : null\}/)
})

test('the sheet searches the rendered canvas by injecting a find script and rendering the count', () => {
  // The WebView needs a ref so the search field can inject JS into it.
  assert.match(sheet, /const webViewRef = useRef<WebView>\(null\)/)
  assert.match(sheet, /ref=\{webViewRef\}/)
  assert.match(sheet, /import \{[^}]*\bbuildCanvasPage,[^}]*\bcanvasFindScript,[^}]*\bparseCanvasPageMessage,/)
  assert.match(sheet, /webViewRef\.current\?\.injectJavaScript\(canvasFindScript\(query, options\)\)/)
  // Typing injects the query; next/prev step the active match; the count comes back over onMessage.
  assert.match(sheet, /onChangeText=\{text => \{ setFindQuery\(text\); injectFind\(text\) \}\}/)
  assert.match(sheet, /injectFind\(findQuery, \{ findNext: true, forward: true \}\)/)
  assert.match(sheet, /injectFind\(findQuery, \{ findNext: true, forward: false \}\)/)
  assert.match(sheet, /case 'find-result':\s+setFindResult\(\{ total: message\.total, active: message\.active \}\)/)
  assert.match(sheet, /testID="canvas-find-count"[\s\S]*?\$\{findResult\.active\}\/\$\{findResult\.total\}/)
  // Closing clears the highlights, and a reload re-runs the open query once the page mounts.
  assert.match(sheet, /const closeFind = \(\) => \{[\s\S]*?injectFind\(''\)/)
  // The fresh page also gets its comment pins and table of contents back.
  assert.match(sheet, /onLoadEnd=\{\(\) => \{ if \(findOpen && findQuery\) injectFind\(findQuery\); injectPins\(\); injectToc\(\) \}\}/)
  // The find script is a pure builder that highlights and reports back over the WebView channel.
  assert.match(page, /export function canvasFindScript\(query: string, options: \{ forward\?: boolean; matchCase\?: boolean; findNext\?: boolean \} = \{\}\): string/)
  assert.match(page, /CSS\.highlights\.set\('canvas-find'/)
  assert.match(page, /message: \{ kind: 'find-result', total: state\.ranges\.length/)
})

test('the Outputs panel lists the chat canvases as Canvas rows that open the sheet', () => {
  assert.match(panel, /client\.listCanvases\(sessionId\)\.then\(list => \{ if \(!stale\) setCanvases\(list\.canvases\) \}\)/)
  assert.match(panel, /\}, \[sessionId, visible\]\)/, 'canvases are listed when the panel opens')
  assert.match(panel, /case 'canvas':\n\s+return <Row key=\{`canvas:\$\{item\.path\}`\} icon=\{Frame\} label=\{item\.label\} secondary="Canvas" onPress=\{\(\) => closeThen\(\(\) => onOpenCanvas\(item\.name\)\)\}\n\s+onLongPress=/)
  assert.match(collector, /const outputs: ChatOutputItem\[\] = canvases\.map\(canvas => \(\{\n\s+kind: 'canvas', label: canvasLinkText\.get\(canvas\.name\) \?\? canvasArtifactTitle\.get\(canvas\.name\) \?\? canvas\.name, name: canvas\.name, path: canvas\.path,/)
  assert.match(chatScreen, /onOpenCanvas=\{setCanvasName\}/)
})

test('comments: pick an element, Ask or Edit it as a stored thread, and pin open threads', () => {
  // Gated on the server, which stores threads and starts each comment's turn itself.
  assert.match(sheet, /const commentsAvailable = canvasCapability\?\.comments === true/)
  assert.match(sheet, /injectJavaScript\(canvasSelectingScript\(next\)\)/)
  assert.match(sheet, /case 'selection':\n\s*if \(message\.elements\.length && !sendingSelection\) setSelection\(message\.elements\[0\]\)/)
  assert.match(sheet, /canvas_id: selection\.id, tag: selection\.tag, text: selection\.text\.slice\(0, 400\), html: selection\.html\.slice\(0, 2000\),/)
  assert.match(sheet, /connection\.createCanvasComment\(sessionId, name, anchor, input\)/)
  assert.match(sheet, /client_capabilities: interactiveClientCapabilities\(session, state\.health\)/)
  assert.match(composer, /const disabled = busy \|\| \(!body && !files\.length\)/)
  // The composer sits at the bottom of a Modal: only keyboard-controller follows the IME in a
  // Modal's window on edge-to-edge Android (React Native's KeyboardAvoidingView let it hide).
  assert.match(sheet, /import \{ KeyboardAvoidingView \} from 'react-native-keyboard-controller'/)
  assert.match(sheet, /<KeyboardAvoidingView behavior="padding" style=\{styles\.fill\}>/)
  // The picking hint floats over the page instead of pushing it down under the finger.
  assert.match(sheet, /selectingHint: \{ position: 'absolute'/)
  assert.match(composer, /onPress=\{\(\) => void submit\('ask'\)\}/)
  assert.match(composer, /onPress=\{\(\) => void submit\('edit'\)\}/)
  // Pins follow the open threads and the page asks for a thread by tapping its pin.
  assert.match(sheet, /thread\.status === 'open' \? \[\{\n\s*id: thread\.id, number: index \+ 1/)
  assert.match(sheet, /const pinScript = useMemo\(\(\) => canvasCommentPinsScript\(pins, activeThread\)[\s\S]*?injectJavaScript\(pinScript\)/)
  assert.match(sheet, /case 'comment-open':[\s\S]*?setCommentsOpen\(true\)\n\s*setActiveThread\(message\.id\)/)
  // A question may be answered in its thread's side chat, without a turn: the client says it can follow that,
  // and reads the threads again on the server's notice or when the chat's stream is live again.
  assert.match(sheet, /client_capabilities: interactiveClientCapabilities\(session, state\.health\), side_chat: true as const, \.\.\.options \}/)
  assert.match(client, /if \(isCanvasCommentsUpdated\(packet\)\) \{\n\s*if \(packet\.session_id === sessionId\) onCanvasCommentsChanged\?\.\(\)/)
  assert.match(store, /syncStatus: 'live',[\s\S]{0,240}?noticeCanvasComments\(\)/)
  assert.match(store, /onCanvasCommentsChanged: \(\) => \{\s*if \(!isLiveEntry\(\)\) return\s*noticeCanvasComments\(\)/)
  assert.match(sheet, /const commentNotice = useAppStore\(state => state\.canvasCommentNotices\[sessionId\] \?\? 0\)/)
  assert.match(sheet, /if \(turnOrReconnect \|\| seen\.current\.commentNotice !== commentNotice\) refreshComments\.current\(\)/)
  // A turn starting or ending refreshes the threads and reloads a canvas the agent changed.
  assert.match(sheet, /const running = useAppStore\(state => state\.activeSessionIds\.has\(sessionId\)\)/)
  assert.match(sheet, /if \(scope\.active && current && \(current\.revision !== recordLive\.current\?\.revision \|\| error\)\) setReloadToken/, 'a failed check is repeated for the same revision')
})

test('a turn or reconnect rechecks revisions, while side-chat progress reads only comments until an Edit ends', () => {
  assert.match(sheet, /const turnOrReconnect = seen\.current\.running !== running \|\| \(live && !seen\.current\.live\)/)
  assert.match(sheet, /if \(turnOrReconnect\) void checkRevision\(\)/)
  // canvas-comments.test.tsx exercises sustained activity, an interrupted Edit and repeated notices.
  assert.match(sheet, /message\.mode === 'edit'\s*&& message\.reply && !\['running', 'queued'\]\.includes\(message\.reply\.status\)/)
  assert.match(sheet, /const current = await connection\.listCanvases\(sessionId\)\n\s*\.then\(list => list\.canvases\.find\(canvas => canvas\.name === name\)\)/)
})

test('comment threads: the active thread shows its messages, another one is its header line with the state of its reply, and the active one collapses from its header', () => {
  // A thread that is not active renders no messages and no reply box.
  assert.match(threads, /\{active \? thread\.messages\.map\(message => <View key=\{message\.id\} style=\{styles\.exchange\}>/)
  assert.match(threads, /const selected = \(showResolved \? numbered : open\)\.find\(item => item\.thread\.id === activeId\)/)
  assert.match(threads, /<\/ScrollView>[\s\S]*?\{selected \? <View style=\{styles\.footer\}>\{composer\(selected\.thread\.id, selected\.number\)\}/)
  // Its header says that a reply is still coming, or how the latest one ended; a completed answer says nothing.
  assert.match(threads, /const noted = active \? undefined : thread\.messages\.find\(message => !message\.reply \|\| message\.reply\.status === 'queued' \|\| message\.reply\.status === 'running'\) \?\? thread\.messages\.at\(-1\)/)
  assert.match(threads, /const status = noted && replyStatus\(noted\.reply\)/)
  assert.match(threads, /\{status \? <Text style=\{\[styles\.status, \{ color: colors\.muted \}\]\}>\{status\}<\/Text> : null\}\n\s*\{thread\.status === 'open'/)
  assert.match(threads, /if \(reply\.status === 'done'\) return null\n\s*return reply\.status === 'stopped' \? 'Stopped' : 'The reply failed'/)
  // The texts are the ones the active thread shows under a question.
  assert.match(threads, /const status = live \? null : replyStatus\(reply\)/)
  // The header button says whether its thread is expanded.
  assert.match(threads, /accessibilityState=\{\{ expanded: active \}\} onPress=\{\(\) => onActivate\(thread\.id\)\}/)
  // Reveal the active thread's new position or its pending reply once.
  assert.match(threads, /scrollRef\.current\?\.scrollTo\(\{ y: Math\.max\(0, rect\.y - 8, bottom\), animated: true \}\)/)
  // The active thread collapses from the right end of its header, after Resolve and Delete.
  // Its reply input may hold the keyboard, which Android leaves on screen when the input is removed.
  assert.match(threads, /label="Delete thread" onPress=\{\(\) => onDelete\(thread\)\} \/>\n\s*\{active \? <IconButton icon=\{X\} size=\{16\} touchSize=\{36\} label="Collapse thread" onPress=\{\(\) => \{/)
  assert.match(threads, /dismissAppKeyboard\(\)\n\s*onDeactivate\(\)\n\s*\}\} \/> : null\}\n\s*<\/View>/)
  assert.match(sheet, /onDeactivate=\{\(\) => setActiveThread\(null\)\}/)
})

test('a check that fails leaves the canvas on screen with the reason above it, unless the server no longer lists it', () => {
  assert.match(sheet, /const deleted = await listing\?\.then\(listed => !listed\.canvases\.some\(canvas => canvas\.name === name\), \(\) => false\)/)
  assert.match(sheet, /if \(deleted \|\| recordLive\.current\?\.name !== name\) setRecord\(null\)/)
  // A compiled canvas whose runtime did not arrive has no page to keep.
  assert.match(sheet, /const onScreen = record !== null && !\(compiled && !source\)/)
  assert.match(sheet, /\{error && onScreen \? <Notice /)
  assert.match(sheet, /\{error && !onScreen\n\s*\? <Notice /)
})

test('the source view reads the source for the record on screen, after a check and not after one that failed', () => {
  assert.match(sheet, /if \(!showSource \|\| checking \|\| error \|\| record\?\.name !== name \|\| record\.source !== undefined\) return/)
  assert.match(sheet, /if \(!wanted \|\| recordLive\.current !== record\) return/)
  assert.match(sheet, /if \(loaded\.revision === record\.revision\) setRecord\(\{ \.\.\.record, source: loaded\.source \}\)\n\s*else setReloadToken\(token => token \+ 1\)/)
  // A draft keeps the editor through a new record whose source is still being read.
  assert.match(sheet, /const sourceText = sourceDraft\?\.text \?\? record\?\.source/)
  assert.match(sheet, /\{sourceText === undefined \? /)
})

test('source: edits save against the revision they started from and confirm before overwriting', () => {
  assert.match(sheet, /const sourceEditable = canvasCapability\?\.source_edit === true/)
  assert.match(sheet, /<MobileCodeEditor\n\s*ref=\{editorRef\}\n\s*testID="canvas-source-editor"/)
  // A draft pins the editor's document so a reload after an agent edit cannot wipe the typing.
  assert.match(sheet, /value=\{sourceDraft \? editorDocument\.current : \(editorDocument\.current = sourceText\)\}/)
  assert.match(sheet, /client\.putCanvasSource\(sessionId, name, sourceDraft\.text, base\)/)
  assert.match(sheet, /const base = overwrite \? \(await client\.getCanvas\(sessionId, name\)\)\.revision : sourceDraft\.baseRevision/)
  assert.match(sheet, /if \(!overwrite && REVISION_CONFLICT\.test\(message\)\) \{\n\s*Alert\.alert\('The canvas changed'/)
  assert.match(sheet, /state\.sendPrompt\(false, state\.profileGeneration, sessionId, \{\n\s*consumeComposer: false,/)
})

test('a floating table of contents toggles from the top bar and remembers the choice', () => {
  assert.match(sheet, /\{compiled && !showSource \? <IconButton icon=\{TableOfContents\} size=\{16\} selected=\{tocVisible\} disabled=\{!tocAvailable\} label="Table of contents" testID="canvas-toc" onPress=\{toggleToc\} \/> : null\}/)
  // The choice reaches the open page on every change, and a fresh page gets it on ready (and onLoadEnd, above).
  assert.match(sheet, /injectJavaScript\(canvasTocScript\(tocVisible\)\)/)
  assert.match(sheet, /useEffect\(\(\) => \{ injectToc\(\) \}, \[injectToc\]\)/)
  assert.match(sheet, /case 'ready':[\s\S]*?injectToc\(\)[\s\S]*?case 'toc':\s+setTocAvailable\(message\.available\)/)
  assert.match(sheet, /useEffect\(\(\) => \{ setTocAvailable\(false\) \}, \[source\?\.html, showSource\]\)/, 'a new page has not reported its headings yet')
  assert.match(sheet, /AsyncStorage\.getItem\(CANVAS_TOC_STORAGE_KEY\)\.then\(value => \{ if \(value === 'false'\) setTocVisible\(false\) \}/)
  assert.match(sheet, /AsyncStorage\.setItem\(CANVAS_TOC_STORAGE_KEY, String\(next\)\)/)
  // One page script for both apps; the desktop test exercises it in a DOM.
  const script = text => text.match(/export const TOC_SCRIPT = `[\s\S]*?\n`\n/)[0]
  assert.equal(script(page), script(source('../electron/src/main/canvas-protocol.ts')))
})
