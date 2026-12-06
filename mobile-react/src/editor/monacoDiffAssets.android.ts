// Android platform override: loads the canonical Monaco diff HTML from APK assets/webview/
// instead of embedding a 3.2 MiB string (~6.4 MiB UTF-16) inside Hermes index.android.bundle.
import { readBundledWebViewAsset } from 'agentsdock-rust-core'

export const MONACO_DIFF_VERSION = '0.57.0'
export const MONACO_DIFF_ASSET_SHA256 = 'ea970b2524c7c0826ccaa6360ef3f6cf3a2b4cc868b2ca133615c48966157ce3'
export const MONACO_DIFF_HTML = readBundledWebViewAsset('webview/monaco-diff.html')
