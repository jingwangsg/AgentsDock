import {
  HTML_PREVIEW_BYTES,
  PAD_TEXT_PREVIEW_BYTES,
  PDF_PREVIEW_MAX_BYTES,
  PHONE_TEXT_PREVIEW_BYTES,
  inferredMobileFileContentType,
  joinWorkspacePath,
  mobileFileViewerKind,
  mobileFileViewerLayout,
  mobileFileViewerPaneVisibility,
  mobilePreviewByteLimit,
  mobileTextPreviewLimit,
  normalizeChatPathLink,
  parentWorkspacePath,
  sortFileViewerEntries,
  workspacePathSegments,
  workspacePathLinkTarget,
  workspaceRelativeSourcePath,
} from './file-viewer'

function assertEqual<T>(actual: T, expected: T, message: string): void {
  if (actual !== expected) throw new Error(`${message}: expected ${String(expected)}, received ${String(actual)}`)
}

assertEqual(mobileFileViewerLayout(390, 844), 'phone', 'portrait iPhone uses the compact viewer')
assertEqual(mobileFileViewerLayout(844, 390), 'phone', 'rotated iPhone remains compact')
assertEqual(mobileFileViewerLayout(820, 1180), 'pad', 'portrait iPad uses the split viewer')
assertEqual(mobileFileViewerLayout(1024, 768), 'pad', 'landscape iPad uses the split viewer')
assertEqual(JSON.stringify(mobileFileViewerPaneVisibility('phone', false)), JSON.stringify({ browser: true, preview: false }), 'an iPhone without a selection shows only the browser pane')
assertEqual(JSON.stringify(mobileFileViewerPaneVisibility('phone', true)), JSON.stringify({ browser: false, preview: true }), 'an iPhone selection drills into the preview pane')
assertEqual(JSON.stringify(mobileFileViewerPaneVisibility('pad', false)), JSON.stringify({ browser: true, preview: true }), 'iPad keeps both stable panes mounted without a selection')
assertEqual(JSON.stringify(mobileFileViewerPaneVisibility('pad', true)), JSON.stringify({ browser: true, preview: true }), 'iPad keeps both stable panes mounted with a selection')
assertEqual(mobileTextPreviewLimit('phone'), PHONE_TEXT_PREVIEW_BYTES, 'phone text previews stay memory bounded')
assertEqual(mobileTextPreviewLimit('pad'), PAD_TEXT_PREVIEW_BYTES, 'iPad receives the larger text preview budget')
assertEqual(mobilePreviewByteLimit('phone', 'html'), HTML_PREVIEW_BYTES, 'phone HTML WebView previews share the 8 MiB budget')
assertEqual(mobilePreviewByteLimit('phone', 'text'), PHONE_TEXT_PREVIEW_BYTES, 'phone plain text previews stay at 2 MiB')
assertEqual(mobilePreviewByteLimit('pad', 'html'), HTML_PREVIEW_BYTES, 'pad HTML previews use the 8 MiB budget')
assertEqual(inferredMobileFileContentType('favicon.ico'), 'image/x-icon', 'ICO inference matches the server preview capability')
assertEqual(inferredMobileFileContentType('scan.tif'), 'image/tiff', 'TIF inference matches the server preview capability')
assertEqual(inferredMobileFileContentType('scan.tiff'), 'image/tiff', 'TIFF inference matches the server preview capability')

for (const [name, contentType, expected] of [
  ['photo.PNG', null, 'image'],
  ['clip.mov', 'application/octet-stream', 'video'],
  ['report.pdf', null, 'pdf'],
  ['REPORT.PDF', 'application/octet-stream', 'pdf'],
  ['scan.pdf', 'application/x-pdf', 'pdf'],
  ['paper.pdf', 'application/force-download', 'pdf'],
  ['download', 'application/x-pdf', 'pdf'],
  ['README.md', null, 'markdown'],
  ['tutorial.html', 'text/html', 'html'],
  ['index.HTM', 'text/plain', 'html'],
  ['export', 'text/html; charset=utf-8', 'html'],
  ['report.canvas.tsx', null, 'text'],
  ['package.json', 'application/octet-stream', 'text'],
  ['diagram.svg', 'image/svg+xml', 'text'],
  ['archive.zip', 'application/zip', 'unsupported'],
] as const) assertEqual(mobileFileViewerKind(name, contentType), expected, `${name} should choose the correct viewer`)

assertEqual(inferredMobileFileContentType('screen.jpeg'), 'image/jpeg', 'JPEG inference is normalized')
assertEqual(joinWorkspacePath('src/components/', '/App.tsx'), 'src/components/App.tsx', 'workspace paths join safely')
assertEqual(parentWorkspacePath('src/components/App.tsx'), 'src/components', 'workspace parent is stable')
assertEqual(parentWorkspacePath('README.md'), '', 'root file returns the workspace root')
assertEqual(workspaceRelativeSourcePath('/Volumes/Work/repo/src/App.tsx', '/Volumes/Work/repo'), 'src/App.tsx', 'workspace artifact sources resolve inside the root')
assertEqual(workspaceRelativeSourcePath('/Volumes/Work/repository/secret.txt', '/Volumes/Work/repo'), null, 'workspace source containment requires a path boundary')
assertEqual(workspaceRelativeSourcePath('../repo/src/App.tsx', '/Volumes/Work/repo'), null, 'relative artifact sources are rejected')
assertEqual(workspaceRelativeSourcePath('C:\\Work\\Repo\\src\\App.tsx', 'c:\\work\\repo'), 'src/App.tsx', 'Windows workspace sources compare case-insensitively')
assertEqual(workspaceRelativeSourcePath('C:\\src\\App.tsx', 'c:\\'), 'src/App.tsx', 'Windows drive roots retain one path separator')
assertEqual(workspaceRelativeSourcePath('/repo/../outside/file.txt', '/repo'), null, 'normalized traversal cannot escape the workspace root')
assertEqual(workspacePathSegments('src/components').map(value => value.path).join('|'), '|src|src/components', 'breadcrumbs retain each navigable prefix')

for (const [href, cwd, expected, message] of [
  ['/Users/dev/project/O-1%20refs', '/Users/dev/project', { kind: 'workspace', path: 'O-1 refs' }, 'an encoded absolute folder inside cwd becomes workspace-relative'],
  ['/Users/dev/project/', '/Users/dev/project', { kind: 'workspace', path: '' }, 'a link to cwd itself opens the workspace root'],
  ['out/run/../run/report.csv', '/Users/dev/project', { kind: 'workspace', path: 'out/run/report.csv' }, 'relative links resolve dot segments against cwd'],
  ['./', '/Users/dev/project', { kind: 'workspace', path: '' }, 'a relative link to . is the workspace root'],
  ['../other/notes.pdf', '/Users/dev/project', { kind: 'absolute', path: '/Users/dev/other/notes.pdf' }, 'a relative climb out of cwd resolves to the file it names'],
  ['/Users/dev/Library/CloudStorage/OneDrive/O-1%20refs', '/Users/dev/project', { kind: 'absolute', path: '/Users/dev/Library/CloudStorage/OneDrive/O-1 refs' }, 'absolute paths outside cwd are reported with their decoded text'],
  ['/Users/dev/project-other/a.txt', '/Users/dev/project', { kind: 'absolute', path: '/Users/dev/project-other/a.txt' }, 'cwd containment requires a path boundary'],
  ['~/notes', '/home/dev', { kind: 'absolute', path: '~/notes' }, 'server-home paths cannot be compared with cwd on the phone'],
  ['/srv/data/file.bin', null, { kind: 'absolute', path: '/srv/data/file.bin' }, 'a chat without cwd has no workspace'],
  ['../other/notes.pdf', null, { kind: 'outside', path: '../other/notes.pdf' }, 'a climb out of a chat without cwd names no file'],
  ['file:///Users/dev/project/src/lib/timeline-memory.ts#L6-L8', '/Users/dev/project', { kind: 'workspace', path: 'src/lib/timeline-memory.ts' }, 'file:// links with #L ranges inside cwd resolve to workspace paths'],
  ['file://localhost/Users/dev/other/notes.md#L10C2-L20C5', '/Users/dev/project', { kind: 'absolute', path: '/Users/dev/other/notes.md' }, 'file://localhost links with line/column ranges resolve to clean absolute paths'],
  ['src/app.ts#L42', '/Users/dev/project', { kind: 'workspace', path: 'src/app.ts' }, 'relative links with #L line numbers resolve cleanly'],
  ['out/slides.pdf#page=3', '/Users/dev/project', { kind: 'workspace', path: 'out/slides.pdf' }, 'relative PDF links with #page fragments resolve cleanly'],
  ['file:///Users/dev/other/deck.pdf#page=2&zoom=100', '/Users/dev/project', { kind: 'absolute', path: '/Users/dev/other/deck.pdf' }, 'absolute PDF links with #page fragments resolve cleanly'],
] as const) assertEqual(JSON.stringify(workspacePathLinkTarget(href, cwd)), JSON.stringify(expected), message)

assertEqual(PDF_PREVIEW_MAX_BYTES, 64 * 1024 * 1024, 'PDF preview budget stays at 64 MiB')
assertEqual(normalizeChatPathLink('file:///Users/dev/a%20b.ts#L10-L20'), '/Users/dev/a b.ts', 'normalizeChatPathLink strips file://, decodes, and removes line ranges')
assertEqual(normalizeChatPathLink('file:///Users/dev/talk%20v5.pdf#page=12'), '/Users/dev/talk v5.pdf', 'normalizeChatPathLink strips PDF page fragments')

const sorted = sortFileViewerEntries([
  { name: 'z.txt', path: 'z.txt', kind: 'file' },
  { name: '.hidden', path: '.hidden', kind: 'file', hidden: true },
  { name: 'src', path: 'src', kind: 'directory' },
  { name: 'a.txt', path: 'a.txt', kind: 'file' },
])
assertEqual(sorted.map(value => value.name).join('|'), 'src|a.txt|z.txt|.hidden', 'directories and visible files sort first')

console.log('adaptive mobile file viewer regressions passed')
