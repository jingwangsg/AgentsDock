// Android platform override: loads the canonical CodeMirror HTML from APK assets/webview/
// instead of embedding a 0.73 MiB string (~1.5 MiB UTF-16) inside Hermes index.android.bundle.
import { readBundledWebViewAsset } from 'agentsdock-rust-core'

export const CODE_EDITOR_ASSET_SHA256 = '6aac6ada55b69f8d8b7103c63950107e78200299e5b9ded2cfb0bed3c1859ccd'
export const CODE_EDITOR_HTML = readBundledWebViewAsset('webview/code-editor.html')
