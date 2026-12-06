// Android platform override: loads the canonical pdf.js viewer HTML from APK assets/webview/
// instead of embedding a 3.7 MiB string (~7.4 MiB UTF-16) inside Hermes index.android.bundle.
import { readBundledWebViewAsset } from 'agentsdock-rust-core'

export const PDF_VIEWER_PDFJS_VERSION = '6.3.289'
export const PDF_VIEWER_ASSET_SHA256 = 'ae2e0e5c632fa65e07f5dabc6f0393918f5609aadc754bdbae40d9830262dec7'
export const PDF_VIEWER_HTML = readBundledWebViewAsset('webview/pdf-viewer.html')
