// Android platform override: loads the canonical Mermaid HTML from APK assets/webview/
// instead of embedding a 5.5 MiB string (~11 MiB UTF-16) inside Hermes index.android.bundle.
import { readBundledWebViewAsset } from 'agentsdock-rust-core'

export const MERMAID_VERSION = '12.0.0'
export const MERMAID_ASSET_SHA256 = 'f475463e95a6b3774217248baf5cbee86b5915baf876693d39464bbf92ad213c'
export const MERMAID_HTML = readBundledWebViewAsset('webview/mermaid.html')
