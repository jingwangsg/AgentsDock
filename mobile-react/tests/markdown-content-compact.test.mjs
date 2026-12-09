import assert from 'node:assert/strict'
import { mkdir, unlink } from 'node:fs/promises'
import path from 'node:path'
import { after, test } from 'node:test'
import { pathToFileURL } from 'node:url'
import React from 'react'
import TestRenderer, { act } from 'react-test-renderer'
import { build } from 'esbuild'

globalThis.IS_REACT_ACT_ENVIRONMENT = true
const mocks = {
  'react-native': `export const View = 'View', Text = 'Text', ScrollView = 'ScrollView', Modal = 'Modal'; export const Platform = { OS: 'ios' }; export const Linking = { openURL: async () => {} }; export const StyleSheet = { create: value => value, flatten: value => Array.isArray(value) ? Object.assign({}, ...value.filter(Boolean)) : value };`,
  'react-native-safe-area-context': `export const SafeAreaView = 'SafeAreaView';`,
  'lucide-react-native': `export const Maximize2 = 'Maximize2';`,
  '@bsky.app/react-native-uitextview': `export const UITextView = 'SelectableText';`,
  'react-native-svg': `export const SvgXml = 'SvgXml';`,
  'react-native-markdown-display': `import React from 'react'; export default 'Markdown'; export class MarkdownIt { core = { ruler: { push() {} } }; inline = { ruler: { before() {} } }; linkify = { set() {} }; use() { return this } } export const renderRules = { image: node => ({ libraryImage: node.attributes.src }), list_item: (node, children) => React.createElement('View', { key: node.key }, React.createElement('Text', null, '\\u00B7'), React.createElement('View', null, children)) };`,
  '../lib/math-markdown': `export const installMathMarkdown = value => value;`,
  '../lib/tex-svg': `export const texToSvg = () => null;`,
  '../lib/canvas-links': `export const openCanvasLink = () => false;`,
  '../lib/action-menu': `export const showActionMenu = (...args) => { globalThis.actionMenus?.push(args) };`,
  'expo-clipboard': `export const setStringAsync = async text => { globalThis.clipboardWrites?.push(text); return true };`,
  // MarkdownContent calls useAppStore as a hook for chip titles and getState for drafts; the mock must be both.
  '../store/useAppStore': `const state = { drafts: {}, setSessionDraft() {} }; export const useAppStore = selector => selector(state); useAppStore.getState = () => state;`,
  './CopyTextButton': `export const CopyTextButton = 'CopyTextButton';`,
  '../lib/workspace-path-links': `export const openWorkspacePathLink = () => false;`,
  '../lib/timeline-inline-references': `export const prepareInlineRouteMarkdown = text => ({ text, markers: [] }); export const restoreInlineRouteMarkerText = text => text; export const splitInlineRouteMarkerText = text => [{ text }]; export const timelineChatReferenceIsRemote = () => false; export const inlineRouteReferenceIsInteractive = () => false; export const liveChatReferenceTitle = reference => reference.display_title_snapshot;`,
  '../theme': `const colors = { text: '#eeeeee', blue: '#2f8cff', muted: '#999999', raised: '#202225', border: '#2b2d31', surface: '#18191b' }; export const usePalette = () => colors; export const useAppColorScheme = () => 'dark';`,
  './AppText': `export const Text = 'Text';`,
  './MermaidDiagram': `export const MermaidDiagram = 'MermaidDiagram';`,
  './ui': `export const IconButton = 'IconButton', SheetCloseButton = 'SheetCloseButton';`,
  './ModalSafeArea': `export const ModalSafeArea = 'ModalSafeArea';`,
}
const outfile = path.resolve('build/tmp', `markdown-content-compact-${process.pid}.mjs`)
await mkdir(path.dirname(outfile), { recursive: true })
await build({
  entryPoints: ['src/components/MarkdownContent.tsx'], outfile,
  bundle: true, format: 'esm', platform: 'node', packages: 'external', jsx: 'automatic', logLevel: 'silent',
  plugins: [{ name: 'markdown-native-hosts', setup(context) {
    context.onResolve({ filter: /.*/ }, args => mocks[args.path] ? { path: args.path, namespace: 'markdown-mock' } : undefined)
    context.onLoad({ filter: /.*/, namespace: 'markdown-mock' }, args => ({ contents: mocks[args.path], loader: 'js', resolveDir: process.cwd() }))
  } }],
})
after(async () => { await unlink(outfile) })
const { MarkdownContent } = await import(pathToFileURL(outfile).href)
const mathNode = { key: 'formula', content: 'x^2', markup: '$' }

test('compact Markdown and math preserve the user font scale and conversation tint', async () => {
  let renderer
  await act(async () => { renderer = TestRenderer.create(React.createElement(MarkdownContent, { value: '**Result** $x^2$', compact: true, color: '#ded6f1', fontScale: 1.2 })) })
  try {
    const { style, rules } = renderer.root.findByType('Markdown').props
    assert.equal(style.body.fontSize, 14.5)
    assert.equal(style.body.lineHeight, 23)
    assert.equal(style.body.color, '#ded6f1')
    for (const rule of ['math_inline', 'math_display']) {
      const formula = rules[rule](mathNode, [], [], {}, {})
      assert.equal(formula.props.fontSize, 14.5)
      assert.equal(formula.props.color, '#ded6f1')
      assert.equal(formula.props.block, rule === 'math_display')
      assert.equal(rules[rule](mathNode, [], [], {}, { fontSize: 21.5 }).props.fontSize, 21.5, 'Math inside a heading must honor inherited typography')
    }
    await act(async () => renderer.update(React.createElement(MarkdownContent, { value: '**Result** $x^2$' })))
    const normal = renderer.root.findByType('Markdown').props
    assert.equal(normal.style.body.fontSize, 15.5)
    assert.equal(normal.style.body.lineHeight, 23)
    assert.equal(normal.style.body.color, '#eeeeee')
    assert.equal(normal.rules.math_inline(mathNode, [], [], {}, {}).props.fontSize, 15.5)
    assert.equal(normal.rules.math_inline(mathNode, [], [], {}, {}).props.color, '#eeeeee')
  } finally { await act(async () => renderer.unmount()) }
})

test('a server-local image is a link that opens it; a loadable one stays an image', async () => {
  let renderer
  await act(async () => { renderer = TestRenderer.create(React.createElement(MarkdownContent, { value: 'Chart' })) })
  try {
    const { rules } = renderer.root.findByType('Markdown').props
    const handlers = ['data:image/png;base64', 'https://', 'http://']
    const image = (src, alt, parents = []) => rules.image({ key: 'img', attributes: { src, alt } }, [], parents, { link: {} }, handlers, 'https://')
    assert.equal(image('../tmp/loss.png', 'Loss chart').props.children, 'Loss chart')
    assert.equal(typeof image('../tmp/loss.png', 'Loss chart').props.onPress, 'function')
    assert.equal(image('../tmp/loss.png', '').props.children, '../tmp/loss.png')
    assert.equal(image('../tmp/loss.png', '', [{ type: 'blocklink' }]).props.onPress, undefined)
    assert.deepEqual(image('https://example.com/a.png', ''), { libraryImage: 'https://example.com/a.png' })
  } finally { await act(async () => renderer.unmount()) }
})

test('long-pressing an absolute path link offers Copy path; web links keep their menu', async () => {
  globalThis.actionMenus = []
  globalThis.clipboardWrites = []
  let renderer
  await act(async () => { renderer = TestRenderer.create(React.createElement(MarkdownContent, { value: 'Worktree' })) })
  try {
    const { rules } = renderer.root.findByType('Markdown').props
    const link = href => rules.link({ key: 'link', attributes: { href } }, [], [], { link: {} })
    // markdown-it percent-encodes the href; the menu shows and copies the path itself.
    link('/home/dev/repo%20wt').props.onLongPress()
    const [[title, actions]] = globalThis.actionMenus
    assert.equal(title, '/home/dev/repo wt')
    assert.deepEqual(actions.map(action => action.text), ['Copy path'])
    actions[0].onPress()
    assert.deepEqual(globalThis.clipboardWrites, ['/home/dev/repo wt'])
    link('/home/dev/repo/src/main.ts#L42').props.onLongPress()
    assert.equal(globalThis.actionMenus[1][0], '/home/dev/repo/src/main.ts')
    assert.equal(link('docs/notes.md').props.onLongPress, undefined)
    link('https://example.com/docs').props.onLongPress()
    assert.deepEqual(globalThis.actionMenus[2][1].map(action => action.text), ['Copy link', 'Open in browser'])
  } finally {
    await act(async () => renderer.unmount())
    delete globalThis.actionMenus
    delete globalThis.clipboardWrites
  }
})

test('iOS draws list bullets with the Android glyph', async () => {
  let renderer
  await act(async () => { renderer = TestRenderer.create(React.createElement(MarkdownContent, { value: '- item' })) })
  try {
    const { rules } = renderer.root.findByType('Markdown').props
    const bullet = rules.list_item({ key: 'li' }, ['item'], [{ type: 'bullet_list' }], {}, {})
    assert.equal(bullet.key, 'li')
    assert.equal(bullet.props.children[0].props.children, '\u2022')
    assert.deepEqual(bullet.props.children[1].props.children, ['item'])
    const numbered = rules.list_item({ key: 'li' }, ['item'], [{ type: 'ordered_list' }], {}, {})
    assert.equal(numbered.props.children[0].props.children, '\u00B7', 'other lists keep the library item')
  } finally { await act(async () => renderer.unmount()) }
})

test('inline html formatting rules render and leaf text lets inherited styles override base text style', async () => {
  let renderer
  await act(async () => { renderer = TestRenderer.create(React.createElement(MarkdownContent, { value: 'Note' })) })
  try {
    const { rules, style } = renderer.root.findByType('Markdown').props
    const smallEl = rules.html_small({ key: 'sm' }, ['subnote'], [], style)
    assert.equal(smallEl.props.style, style.html_small)
    assert.equal(smallEl.props.style.color, '#999999')
    assert.ok(smallEl.props.style.fontSize < style.body.fontSize)
    const leaf = rules.text({ key: 't1', content: 'subnote' }, [], [], style, { color: '#999999', fontSize: 13 })
    assert.deepEqual(leaf.props.style, [style.text, { color: '#999999', fontSize: 13 }])
    assert.equal(rules.html_u({ key: 'u1' }, ['u'], [], style).props.style, style.html_u)
    assert.equal(rules.html_sub({ key: 'sub1' }, ['2'], [], style).props.style, style.html_sub)
    assert.equal(rules.html_sup({ key: 'sup1' }, ['2'], [], style).props.style, style.html_sup)
  } finally { await act(async () => renderer.unmount()) }
})
