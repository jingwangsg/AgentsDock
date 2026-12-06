// Android platform override: loads the canonical xterm.js bundle & CSS from APK assets/webview/
// instead of embedding them inside Hermes index.android.bundle.
import { readBundledWebViewAsset } from 'agentsdock-rust-core'

export const TERMINAL_PAGE_JS = readBundledWebViewAsset('webview/terminal-page.js')
export const XTERM_CSS = readBundledWebViewAsset('webview/xterm.css')
