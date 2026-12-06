#!/usr/bin/env node
// Extracts the canonical offline WebView HTML/JS/CSS strings from src/**/*Assets.ts
// into android/app/src/main/assets/webview/ so Android bundles them as DEFLATE-compressed
// APK assets instead of UTF-16 string tables inside Hermes index.android.bundle.
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const outDir = path.join(root, 'android', 'app', 'src', 'main', 'assets', 'webview')

const ASSETS = [
  { source: 'src/components/mermaidAssets.ts', symbol: 'MERMAID_HTML', dest: 'mermaid.html' },
  { source: 'src/editor/pdfViewerAssets.ts', symbol: 'PDF_VIEWER_HTML', dest: 'pdf-viewer.html' },
  { source: 'src/editor/monacoDiffAssets.ts', symbol: 'MONACO_DIFF_HTML', dest: 'monaco-diff.html' },
  { source: 'src/editor/codeEditorAssets.ts', symbol: 'CODE_EDITOR_HTML', dest: 'code-editor.html' },
  { source: 'src/terminal/xtermAssets.ts', symbol: 'TERMINAL_PAGE_JS', dest: 'terminal-page.js' },
  { source: 'src/terminal/xtermAssets.ts', symbol: 'XTERM_CSS', dest: 'xterm.css' },
]

function extractExportedString(tsSource, symbol, fileLabel) {
  const prefix = `export const ${symbol} = `
  const idx = tsSource.indexOf(prefix)
  if (idx === -1) {
    throw new Error(`Could not find ${prefix} in ${fileLabel}`)
  }
  const lineStart = idx + prefix.length
  const lineEnd = tsSource.indexOf('\n', lineStart)
  const rawLiteral = (lineEnd === -1 ? tsSource.slice(lineStart) : tsSource.slice(lineStart, lineEnd)).trim()
  const parsed = JSON.parse(rawLiteral)
  if (typeof parsed !== 'string' || parsed.length === 0) {
    throw new Error(`Exported ${symbol} in ${fileLabel} is not a non-empty JSON string`)
  }
  return parsed
}

fs.mkdirSync(outDir, { recursive: true })
const cache = new Map()
let written = 0
let unchanged = 0
let totalBytes = 0

for (const item of ASSETS) {
  const srcPath = path.join(root, item.source)
  let tsSource = cache.get(srcPath)
  if (tsSource === undefined) {
    tsSource = fs.readFileSync(srcPath, 'utf8')
    cache.set(srcPath, tsSource)
  }
  const content = extractExportedString(tsSource, item.symbol, item.source)
  const buf = Buffer.from(content, 'utf8')
  totalBytes += buf.length
  const destPath = path.join(outDir, item.dest)
  if (fs.existsSync(destPath)) {
    const prev = fs.readFileSync(destPath)
    if (prev.length === buf.length && createHash('sha256').update(prev).digest('hex') === createHash('sha256').update(buf).digest('hex')) {
      unchanged += 1
      continue
    }
  }
  fs.writeFileSync(destPath, buf)
  written += 1
}

console.log(
  `Synced Android WebView assets (${written} written, ${unchanged} unchanged, ${(totalBytes / 1048576).toFixed(2)} MiB raw -> ${path.relative(root, outDir)})`
)
