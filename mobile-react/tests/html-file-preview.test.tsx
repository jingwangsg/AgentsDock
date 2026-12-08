import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import { Linking } from 'react-native'
import { act, create, type ReactTestInstance, type ReactTestRenderer } from 'react-test-renderer'
import { FilePreview, type LoadedFileText } from '../src/components/file-viewer/FilePreview'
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

test('the text view bounds apply to an HTML file unchanged', async () => {
  await open('big.html', { content: '<!doctype html><p>cut', truncated: true })
  assert.equal(byTestID('file-viewer-html'), undefined, 'a cut-off file is not rendered')
  assert.equal(byTestID('file-viewer-html-toggle'), undefined)
  assert.ok(byTestID('file-viewer-text'))
  assert.ok(shownText().includes('Showing a memory-bounded preview'))

  await act(async () => { tree!.unmount() })
  await open('huge.html', { content: PAGE }, { size: 3 * 1024 * 1024 })
  assert.equal(byTestID('file-viewer-html'), undefined)
  assert.ok(shownText().includes('Preview is memory bounded'), 'a file the text view refuses is refused the same way')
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
