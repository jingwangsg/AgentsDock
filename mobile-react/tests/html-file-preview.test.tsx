import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import { Linking, Platform } from 'react-native'
import { act, create, type ReactTestInstance, type ReactTestRenderer } from 'react-test-renderer'
import { FilePreview, type LoadedFileText } from '../src/components/file-viewer/FilePreview'
import { pendingImageThumbnails } from '../src/lib/media-viewer-state'
import { resetComponentStore } from './component-mocks/app-store'

const PAGE = '<!doctype html><html><body><button onclick="next()">Next</button><a href="https://example.com/docs">Docs</a><script>function next() {}</script></body></html>'
let tree: ReactTestRenderer | null = null
const opened: string[] = []
const openURL = Linking.openURL
Linking.openURL = async url => { opened.push(url) }

afterEach(async () => {
  await act(async () => { tree?.unmount() })
  tree = null
  opened.length = 0
})
test.after(() => { Linking.openURL = openURL })

async function open(name: string, file: LoadedFileText, props: { contentType?: string; size?: number } = {}) {
  resetComponentStore()
  await act(async () => {
    tree = create(<FilePreview name={name} layout="phone" loadText={async () => file} onDownload={() => {}} {...props} />)
  })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
}
const byTestID = (id: string): ReactTestInstance | undefined => tree!.root.findAll(node => typeof node.type === 'string' && node.props.testID === id)[0]
const press = (id: string) => act(async () => { byTestID(id)!.props.onPress() })
const shownText = () => JSON.stringify(tree!.toJSON())

test('CSV preview keeps quoted fields, newlines, leading zeros and empty cells aligned', async () => {
  const content = '\uFEFFcase,goal,note\r\n000027,"Say ""yes"", please",\r\n02,"two\nlines",ok\r\n'
  await open('Results.CSV', { content })
  const table = byTestID('file-viewer-csv')!
  assert.ok(table)
  assert.deepEqual(table.findAll(node => node.type === 'Text').map(node => node.props.children),
    ['case', 'goal', 'note', '000027', 'Say "yes", please', '', '02', 'two\nlines', 'ok'])
  await press('file-viewer-data-toggle')
  assert.ok(byTestID('file-viewer-text'))
  assert.ok(shownText().includes(JSON.stringify(content).slice(1, -1)))
  await press('file-viewer-data-toggle')
  assert.ok(byTestID('file-viewer-csv'))
})

test('CSV picked from MIME preserves duplicate headers and ragged rows', async () => {
  await open('report', { content: 'id,id\n01\n02,03,04' }, { contentType: 'text/csv; charset=utf-8' })
  const table = byTestID('file-viewer-csv')!
  assert.deepEqual(table.findAll(node => node.type === 'Text').map(node => node.props.children),
    ['id', 'id', '', '01', '', '', '02', '03', '04'])
})

test('JSON opens highlighted, toggles indentation without reserializing values and returns to the original', async () => {
  const raw = '{"id":90071992547409931,"id":1.2300e+05,"name":"a, b: { }","ok":[true,null,{}]}'
  await open('data', { content: raw }, { contentType: 'application/ld+json; charset=UTF-8' })
  const editor = () => tree!.root.find(node => node.type === 'MobileCodeEditor')
  assert.equal(editor().props.value, raw)
  assert.equal(editor().props.readOnly, true)
  assert.equal(editor().props.showToolbar, false)
  assert.match(editor().props.path, /\.json$/)
  await press('file-viewer-data-toggle')
  assert.equal(editor().props.value, '{\n  "id": 90071992547409931,\n  "id": 1.2300e+05,\n  "name": "a, b: { }",\n  "ok": [\n    true,\n    null,\n    {}\n  ]\n}')
  await press('file-viewer-data-toggle')
  assert.equal(editor().props.value, raw)
})

test('invalid and incomplete JSON still opens in source view', async () => {
  await open('invalid.JSON', { content: '{"x":}' })
  await press('file-viewer-data-toggle')
  assert.match(shownText(), /Invalid JSON/)
  assert.equal(tree!.root.find(node => node.type === 'MobileCodeEditor').props.value, '{"x":}')
  await act(async () => { tree!.unmount() })
  await open('partial.json', { content: '{"x":', truncated: true })
  assert.equal(byTestID('file-viewer-data-toggle'), undefined)
  assert.ok(shownText().includes('Showing a memory-bounded preview'))
})

test('workspace CSV table previews the latest unsaved draft without replacing its editor', async () => {
  resetComponentStore()
  const saved = { content: 'key,value\na,1', writable: true, revision: 'b'.repeat(64) }
  await act(async () => {
    tree = create(<FilePreview name="table.csv" layout="phone" loadText={async () => saved}
      saveText={async () => assert.fail('preview must not save')} onDownload={() => {}} />)
  })
  const editor = tree!.root.find(node => node.type === 'MobileCodeEditor')
  assert.ok(byTestID('file-viewer-csv'))
  await press('file-viewer-data-toggle')
  await act(async () => { editor.props.onChange('key,value\na,unsaved') })
  await press('file-viewer-data-toggle')
  assert.ok(byTestID('file-viewer-csv')!.find(node => node.type === 'Text' && node.props.children === 'unsaved'))
  assert.equal(tree!.root.find(node => node.type === 'MobileCodeEditor'), editor)
  assert.equal(byTestID('workspace-file-edit-save')!.props.disabled, false)
})

test('an HTML file opens as its page and one control switches to the source and back', async () => {
  await open('tutorial.html', { content: PAGE })
  const page = byTestID('file-viewer-html')
  assert.ok(page, 'the rendered page is the default view')
  assert.equal(page.props.source.baseUrl, 'about:blank')
  assert.match(page.props.source.html, /^<!doctype html><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline';/)
  assert.ok(page.props.source.html.endsWith(PAGE.slice('<!doctype html>'.length)), 'the file follows the policy unchanged')
  assert.equal(byTestID('file-viewer-text'), undefined)
  assert.equal(byTestID('file-viewer-html-blocked'), undefined, 'a self-contained page shows no notice')
  assert.equal(byTestID('file-viewer-html-toggle')!.props.accessibilityLabel, 'Show HTML source')

  await press('file-viewer-html-toggle')
  assert.equal(byTestID('file-viewer-html'), undefined)
  assert.ok(byTestID('file-viewer-text'), 'the source is the existing text view')
  assert.ok(shownText().includes('function next() {}'))
  assert.equal(byTestID('file-viewer-html-toggle')!.props.accessibilityLabel, 'Show rendered page')

  await press('file-viewer-html-toggle')
  assert.ok(byTestID('file-viewer-html'))
  assert.equal(byTestID('file-viewer-text'), undefined)
})

test('the page has no channel into the app and cannot navigate the viewer', async () => {
  await open('export', { content: PAGE }, { contentType: 'text/html; charset=utf-8' })
  const page = byTestID('file-viewer-html')!
  assert.equal(page.props.onMessage, undefined, 'no message handler means no window.ReactNativeWebView in the page')
  assert.equal(page.props.injectedJavaScript, undefined)
  assert.deepEqual(page.props.originWhitelist, ['*'], 'every navigation reaches the viewer, none is opened by the library')
  for (const [prop, value] of [['incognito', true], ['domStorageEnabled', false], ['cacheEnabled', false], ['allowFileAccess', false], ['allowUniversalAccessFromFileURLs', false], ['setSupportMultipleWindows', false], ['mixedContentMode', 'never']] as const) {
    assert.equal(page.props[prop], value, prop)
  }
  const navigate = (url: string): boolean => page.props.onShouldStartLoadWithRequest({ url })
  assert.equal(navigate('about:blank'), true, "the page's own load")
  assert.equal(navigate('about:blank#chapter-2'), true, 'a link inside the page')
  assert.deepEqual(opened, [])
  assert.equal(navigate('https://example.com/docs'), false, 'a web link does not load in the viewer')
  assert.deepEqual(opened, ['https://example.com/docs'], 'it opens in the system browser')
  for (const url of ['mailto:someone@example.com', 'intent://scan/#Intent;scheme=zxing;end', 'file:///data/data/app/files/token', 'javascript:alert(1)', 'about:srcdoc']) {
    assert.equal(navigate(url), false, url)
  }
  assert.deepEqual(opened, ['https://example.com/docs'], 'other schemes open nothing')
  assert.ok(byTestID('file-viewer-html'), 'the viewer still shows the page')
})

test('a page that names resources outside the file says they are not loaded', async () => {
  await open('chart.htm', { content: '<!doctype html><script src="https://cdn.example.com/chart.js"></script><canvas id="chart"></canvas>' })
  assert.equal(byTestID('file-viewer-html-blocked')!.props.children, 'External resources in this page are not loaded.')
  assert.ok(byTestID('file-viewer-html'), 'the page still renders what it holds itself')
})

test('an editable HTML file keeps its editor mounted behind the page and renders the draft', async () => {
  resetComponentStore()
  const saved = { content: PAGE, writable: true, revision: 'a'.repeat(64) }
  await act(async () => {
    tree = create(<FilePreview name="index.html" path="site/index.html" layout="phone" loadText={async () => saved} saveText={async content => ({ ...saved, content })} onDownload={() => {}} />)
  })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  const editor = () => tree!.root.findAll(node => node.type === 'MobileCodeEditor')[0]
  assert.ok(byTestID('file-viewer-html'), 'the rendered page is the default view of a workspace file too')
  assert.equal(editor().parent!.props.accessibilityElementsHidden, true, 'the editor is mounted and hidden, so a draft survives the switch')

  await press('file-viewer-html-toggle')
  assert.equal(byTestID('file-viewer-html'), undefined)
  assert.equal(editor().parent!.props.accessibilityElementsHidden, false)
  await act(async () => { editor().props.onChange('<p>edited</p>') })

  await press('file-viewer-html-toggle')
  assert.ok(byTestID('file-viewer-html')!.props.source.html.endsWith('<p>edited</p>'), 'the page shows the unsaved text')
  assert.equal(editor().parent!.props.accessibilityElementsHidden, true)
})

test('phone HTML files up to 8 MiB render in WebView while larger HTML files stay memory bounded', async () => {
  await open('big.html', { content: '<!doctype html><p>cut', truncated: true })
  assert.equal(byTestID('file-viewer-html'), undefined, 'a cut-off file is not rendered')
  assert.equal(byTestID('file-viewer-html-toggle'), undefined)
  assert.ok(byTestID('file-viewer-text'))
  assert.ok(shownText().includes('Showing a memory-bounded preview'))

  await act(async () => { tree!.unmount() })
  let requestedLimit = 0
  await act(async () => {
    tree = create(
      <FilePreview
        name="robota_v022_build_tower_l3_trajectory.html"
        size={2_434_814}
        layout="phone"
        loadText={async limit => {
          requestedLimit = limit
          return { content: PAGE, truncated: false }
        }}
        onDownload={() => {}}
      />,
    )
  })
  // Frame 0 starts in loading state instead of flashing "No in-app preview for this file".
  assert.equal(shownText().includes('No in-app preview for this file'), false)
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  assert.equal(requestedLimit, 8 * 1024 * 1024, 'phone HTML preview requests the 8 MiB WebView budget')
  assert.ok(byTestID('file-viewer-html'), 'a 2.32 MiB HTML file renders in WebView on phone')

  await act(async () => { tree!.unmount() })
  await open('huge.html', { content: PAGE }, { size: 9 * 1024 * 1024 })
  assert.equal(byTestID('file-viewer-html'), undefined)
  assert.ok(shownText().includes('Preview is memory bounded'), 'HTML files over the 8 MiB bound remain refused')
})

test('other text files keep their views', async () => {
  await open('report.canvas.tsx', { content: 'export default function Report() { return null }' })
  assert.equal(byTestID('file-viewer-html'), undefined)
  assert.equal(byTestID('file-viewer-html-toggle'), undefined)
  assert.ok(byTestID('file-viewer-text'), 'a Canvas source opened as a file shows its source')

  await act(async () => { tree!.unmount() })
  await open('notes.md', { content: '# Notes' })
  assert.equal(byTestID('file-viewer-html'), undefined)
  assert.ok(byTestID('file-viewer-markdown'))
})

test('large Android text keeps the whole preview selectable without laying it out in one native Text', async t => {
  const os = Platform.OS
  Object.assign(Platform, { OS: 'android' })
  t.after(() => { Object.assign(Platform, { OS: os }) })
  const content = 'File preview test run'.padEnd(1023).concat('\n').repeat(2047) + '最后一行'
  await open('large.txt', { content, truncated: true })
  assert.equal(tree!.root.findAll(node => node.type === 'Text' && node.props.children === content).length, 0)
  const viewer = byTestID('file-viewer-text')!
  assert.equal(viewer.props.readOnly, true)
  assert.equal(viewer.props.showToolbar, false)
  assert.equal(viewer.props.value, content)
  assert.ok(shownText().includes('Showing a memory-bounded preview'))
  assert.equal(byTestID('workspace-file-edit-save'), undefined)

  await act(async () => { tree!.unmount() })
  await open('small.csv', { content: 'apple,24' })
  assert.ok(byTestID('file-viewer-csv'))
  await press('file-viewer-data-toggle')
  assert.ok(tree!.root.find(node => node.type === 'Text' && node.props.children === 'apple,24').props.selectable)
})

test('HTML preview displays a download progress bar and transfer speed while loading', async () => {
  resetComponentStore()
  let finish!: (value: LoadedFileText) => void
  let reportProgress: ((progress: { loadedBytes: number; totalBytes: number | null; bytesPerSecond: number | null; label?: string }) => void) | undefined
  await act(async () => {
    tree = create(
      <FilePreview
        name="robota_trajectory.html"
        size={2_400_000}
        layout="pad"
        loadText={async (_limit, options) => {
          reportProgress = options?.onProgress
          return await new Promise<LoadedFileText>(resolve => { finish = resolve })
        }}
        onDownload={() => {}}
      />,
    )
  })
  assert.ok(byTestID('download-progress-view'), 'progress view renders while downloading')
  assert.ok(byTestID('download-progress-bar'), 'progress bar renders while downloading')

  await act(async () => {
    reportProgress?.({
      loadedBytes: 1_200_000,
      totalBytes: 2_400_000,
      bytesPerSecond: 600 * 1024,
      label: 'Opening robota_trajectory.html…',
    })
  })
  const metrics = byTestID('download-progress-metrics')
  assert.ok(metrics, 'download metrics render during transfer')
  assert.match(String(metrics.props.children), /50%/)
  assert.match(String(metrics.props.children), /600 KB\/s/)

  await act(async () => { finish({ content: PAGE }) })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  assert.equal(byTestID('download-progress-view'), undefined, 'progress view clears once loaded')
  assert.ok(byTestID('file-viewer-html'), 'HTML renders after download completes')
})

test('an Android image joins only its own thumbnail read, not a live workspace URL', async t => {
  resetComponentStore()
  const os = Platform.OS
  const key = 'server/chat/image'
  const url = 'https://example.invalid/artifact'
  Object.assign(Platform, { OS: 'android' })
  t.after(() => { pendingImageThumbnails.delete(key); Object.assign(Platform, { OS: os }) })
  let finish!: () => void
  pendingImageThumbnails.set(key, new Promise<void>(resolve => { finish = resolve }))
  const preview = (uri: string) => <FilePreview key={uri} name="image.png" layout="phone" previewURL={uri} imageCacheKeys={{ [url]: key }} onDownload={() => {}} />
  const images = () => tree!.root.findAll(node => node.type === 'Image' && node.props.source?.uri)
  await act(async () => { tree = create(preview('https://example.invalid/workspace')) })
  assert.equal(images()[0].props.source.uri, 'https://example.invalid/workspace')
  await act(async () => { tree!.update(preview(url)) })
  assert.equal(images().length, 0, 'a second native image would download the same bytes twice')
  assert.ok(byTestID('download-progress-view'))
  assert.doesNotMatch(shownText(), /Connecting…/, 'waiting for a thumbnail does not imply a new connection')
  await act(async () => { pendingImageThumbnails.delete(key); finish() })
  assert.equal(images()[0].props.source.cacheKey, key)
})

test('Android starts the offline PDF viewer during the download and keeps that same WebView', async t => {
  resetComponentStore()
  const os = Platform.OS
  Object.assign(Platform, { OS: 'android' })
  t.after(() => { Object.assign(Platform, { OS: os }) })
  let finish!: (uri: string) => void
  await act(async () => {
    tree = create(<FilePreview name="first.pdf" layout="phone" onDownload={() => {}}
      loadLocalPreview={() => new Promise<string>(resolve => { finish = resolve })} />)
  })
  const page = byTestID('file-viewer-pdf')
  assert.ok(page, 'viewer startup should overlap the download')
  assert.ok(byTestID('download-progress-view'))
  await act(async () => { finish('file:///cache/first.pdf') })
  assert.equal(byTestID('file-viewer-pdf'), page)
  assert.equal(byTestID('download-progress-view'), undefined)
})

test('PDF preview loads unknown-size and x-pdf files into PdfDocumentView and bounds files over 64 MiB', async () => {
  resetComponentStore()
  let finish!: (uri: string) => void
  await act(async () => {
    tree = create(
      <FilePreview
        name="report.pdf"
        contentType="application/x-pdf"
        layout="phone"
        loadLocalPreview={async () => await new Promise<string>(resolve => { finish = resolve })}
        onDownload={() => {}}
      />,
    )
  })
  assert.equal(shownText().includes('No in-app preview for this file'), false, 'Frame 0 shows loading instead of unsupported fallback')
  assert.ok(byTestID('download-progress-view'), 'PDF starts downloading immediately')

  await act(async () => { finish('file:///cache/report.pdf') })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  assert.ok(byTestID('file-viewer-pdf'), 'PdfDocumentView mounts once local PDF is ready')

  await act(async () => { tree!.unmount() })
  let called = false
  await act(async () => {
    tree = create(
      <FilePreview
        name="huge.pdf"
        size={65 * 1024 * 1024}
        layout="phone"
        loadLocalPreview={async () => { called = true; return 'file:///cache/huge.pdf' }}
        onDownload={() => {}}
      />,
    )
  })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  assert.equal(called, false, 'PDFs above the 64 MiB limit do not start downloading')
  assert.ok(shownText().includes('Preview is memory bounded'), 'oversized PDFs show a clear size-limit notice')
  assert.ok(shownText().includes('64 MiB PDF preview limit'))
})

test('FilePreview keeps unsaved dirty draft and avoids re-reading when saveText callback identity changes (R1-17)', async () => {
  resetComponentStore()
  let loadCalls = 0
  let dirtyState = false
  const rev = 'a'.repeat(64)
  const loadText = async () => {
    loadCalls += 1
    return { content: 'initial content\n', truncated: false, revision: rev, writable: true }
  }
  const saveTextV1 = async (content: string) => ({ content, truncated: false, revision: 'b'.repeat(64), writable: true })
  const saveTextV2 = async (content: string) => ({ content, truncated: false, revision: 'c'.repeat(64), writable: true })
  await act(async () => {
    tree = create(
      <FilePreview
        name="notes.txt"
        path="notes.txt"
        contentType="text/plain"
        layout="phone"
        loadText={loadText}
        saveText={saveTextV1}
        onDirtyChange={next => { dirtyState = next }}
        onDownload={() => {}}
      />,
    )
  })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  assert.equal(loadCalls, 1)
  assert.equal(dirtyState, false)

  // Edit the text inside the real MobileCodeEditor so draft becomes dirty.
  const editorNode = tree!.root.findAll(node => node.type === 'MobileCodeEditor')[0]
  assert.ok(editorNode, 'expected MobileCodeEditor inside FilePreview')
  await act(async () => { editorNode.props.onChange('initial content\nunsaved local edit\n') })
  assert.equal(dirtyState, true)

  // Re-render with a brand new saveText function identity (and new onDirtyChange identity).
  await act(async () => {
    tree!.update(
      <FilePreview
        name="notes.txt"
        path="notes.txt"
        size={7}
        contentType="text/plain"
        layout="phone"
        loadText={loadText}
        saveText={saveTextV2}
        onDirtyChange={next => { dirtyState = next }}
        onDownload={() => {}}
      />,
    )
  })
  await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
  assert.equal(loadCalls, 1, 'changing saveText callback identity must not trigger a second loadText read')
  assert.equal(dirtyState, true, 'changing saveText callback identity must preserve dirty=true draft state')

  for (const size of [8, 3 * 1024 * 1024, 8]) {
    await act(async () => {
      tree!.update(
        <FilePreview
          name="notes.txt"
          path="notes.txt"
          size={size}
          contentType="text/plain"
          layout="phone"
          loadText={loadText}
          saveText={saveTextV2}
          onDirtyChange={next => { dirtyState = next }}
          onDownload={() => {}}
        />,
      )
    })
    await act(async () => { for (let turn = 0; turn < 10; turn += 1) await Promise.resolve() })
    assert.equal(loadCalls, 1, 'size metadata change must not reload FilePreview over an active draft')
    assert.equal(dirtyState, true, 'size metadata change must keep dirty=true unsaved draft intact')
    assert.equal(tree!.root.findAll(node => node.type === 'MobileCodeEditor')[0], editorNode, 'keep the original editor across remote size changes')
  }
})
