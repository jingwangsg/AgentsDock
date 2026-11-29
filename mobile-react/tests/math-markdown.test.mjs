import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import { realpathSync } from 'node:fs'
import { unlink } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import test from 'node:test'
import { build } from 'esbuild'
import cjkFriendly from 'markdown-it-cjk-friendly'

const outfile = join(tmpdir(), `agentsdock-math-markdown-${process.pid}-${Date.now()}.mjs`)
await build({
  entryPoints: [resolve('src/lib/math-markdown.ts')],
  outfile,
  bundle: true,
  format: 'esm',
  platform: 'node',
  logLevel: 'silent',
})

const { installMathMarkdown, MATH_MARKDOWN_FORMULA_LIMIT } = await import(pathToFileURL(outfile).href)
await unlink(outfile).catch(() => undefined)
const markdownPackage = realpathSync(resolve('node_modules/react-native-markdown-display/package.json'))
const markdownRequire = createRequire(markdownPackage)
const MarkdownIt = markdownRequire('markdown-it')

// Same plugin chain as MarkdownContent.tsx builds for the chat.
function parseInline(source) {
  const markdown = installMathMarkdown(new MarkdownIt({ typographer: true }).use(cjkFriendly))
  return markdown.parse(source, {}).flatMap(token => token.children ?? [token])
}

test('bold closing on CJK punctuation parses as strong, matching the desktop remark-cjk-friendly output', () => {
  const tokens = parseInline('**可以，而且 Jim 很适合说明你在 NVIDIA 的个人贡献。**他是你的直属经理')
  assert.ok(tokens.some(token => token.type === 'strong_open'), 'expected a strong token')
  assert.ok(tokens.every(token => !token.content.includes('**')), 'no literal ** may survive in text')
})

test('math plugin emits inline and display tokens with original source metadata', () => {
  const tokens = parseInline('Inline $x+1$.\n\n$$\\frac{1}{2}$$')
  const inline = tokens.find(token => token.type === 'math_inline')
  const display = tokens.find(token => token.type === 'math_display')
  assert.equal(inline?.content, 'x+1')
  assert.deepEqual(inline?.meta, { raw: '$x+1$', display: false })
  assert.equal(inline?.block, false)
  assert.equal(display?.content, '\\frac{1}{2}')
  assert.deepEqual(display?.meta, { raw: '$$\\frac{1}{2}$$', display: true })
  assert.equal(display?.block, true)
})

test('embedded display delimiters stay inline-safe inside emphasis', () => {
  const tokens = parseInline('*before $$x^2$$ after*')
  const math = tokens.find(token => token.type === 'math_inline')
  assert.equal(math?.content, 'x^2')
  assert.equal(math?.block, false)
  assert.deepEqual(math?.meta, { raw: '$$x^2$$', display: true })
  assert.equal(tokens.some(token => token.type === 'math_display'), false)
  assert.equal(tokens.filter(token => token.type === 'em_open').length, 1)
  assert.equal(tokens.filter(token => token.type === 'em_close').length, 1)
})

test('standalone display math terminates paragraphs and supports multiline legacy delimiters', () => {
  const markdown = installMathMarkdown(new MarkdownIt({ typographer: true }))
  const tokens = markdown.parse('Before\n\\[\n\\sum_{i=1}^n i\n\\]\nAfter', {})
  assert.deepEqual(tokens.map(token => token.type), [
    'paragraph_open', 'inline', 'paragraph_close',
    'math_display',
    'paragraph_open', 'inline', 'paragraph_close',
  ])
  const display = tokens.find(token => token.type === 'math_display')
  assert.equal(display?.content, '\n\\sum_{i=1}^n i\n')
  assert.equal(display?.block, true)
})

test('a lone = or - line inside display math is not a setext heading underline', () => {
  const markdown = installMathMarkdown(new MarkdownIt({ typographer: true }).use(cjkFriendly))
  for (const body of [
    '\\operatorname{JVP}\\big(u_\\theta;(v,0,1)\\big)\n=\n\\frac{\\partial u_\\theta}{\\partial z}v\n+\n\\frac{\\partial u_\\theta}{\\partial t}',
    'a\n-\nb',
  ]) {
    const tokens = markdown.parse(`因此需要计算：\n\n$$\n${body}\n$$\n\n这表示`, {})
    assert.deepEqual(tokens.map(token => token.type), [
      'paragraph_open', 'inline', 'paragraph_close',
      'math_display',
      'paragraph_open', 'inline', 'paragraph_close',
    ])
    assert.equal(tokens.find(token => token.type === 'math_display')?.content, `\n${body}\n`)
  }
})

test('math plugin leaves code and currency literal and supports spaced legacy math', () => {
  const tokens = parseInline('Cost $5; code `$x$`; actual \\( x + y \\), arithmetic $2+2=4$.')
  const math = tokens.filter(token => token.type === 'math_inline')
  assert.equal(math.length, 2)
  assert.deepEqual(math.map(token => token.content), [' x + y ', '2+2=4'])
  assert.equal(tokens.find(token => token.type === 'code_inline')?.content, '$x$')
  assert.match(tokens.filter(token => token.type === 'text').map(token => token.content).join(''), /Cost \$5/)
})

test('math plugin preserves unmatched legacy delimiters verbatim', () => {
  const tokens = parseInline('Broken \\( formula and stray \\].')
  assert.equal(tokens.filter(token => token.type.startsWith('math_')).length, 0)
  assert.match(tokens.filter(token => token.type === 'text').map(token => token.content).join(''), /\\\( formula and stray \\\]/)
})

test('a message with 150 formulas renders every one of them', () => {
  const items = Array.from({ length: 49 }, (_, index) => `- **第 ${index} 项** $x$、$o_{1:${index}}$ 与 $p(a_{${index}} \\mid o)$`)
  const source = [
    ...items.slice(0, 20), '', '$$\\sum_{t=1}^{T} a_t$$', '',
    ...items.slice(20, 40), '', '\\[\nx^2\n\\]', '',
    ...items.slice(40), '', '$$y$$',
  ].join('\n')
  const tokens = parseInline(source)
  assert.equal(tokens.filter(token => token.type === 'math_inline').length, 147)
  assert.equal(tokens.filter(token => token.type === 'math_display').length, 3)
  assert.ok(tokens.filter(token => token.type.startsWith('math_')).every(token => token.content.trim()), 'every formula keeps its TeX for the renderer')
  assert.ok(tokens.filter(token => token.type === 'text').every(token => !token.content.includes('$')), 'no formula may stay source text')
  assert.equal(tokens.some(token => token.type === 'math_limit'), false)
})

test('formulas past the limit stay TeX source under a notice, inline and display alike', () => {
  assert.equal(MATH_MARKDOWN_FORMULA_LIMIT, 400)
  const notice = { type: 'math_limit', block: true, content: 'Formulas after the first 400 are shown as TeX source.' }
  const atLimit = parseInline(Array.from({ length: MATH_MARKDOWN_FORMULA_LIMIT }, (_, index) => `$x_${index}$`).join(' '))
  assert.equal(atLimit.filter(token => token.type === 'math_inline').length, MATH_MARKDOWN_FORMULA_LIMIT)
  assert.equal(atLimit.some(token => token.type === 'math_limit'), false)

  const inline = parseInline(Array.from({ length: MATH_MARKDOWN_FORMULA_LIMIT + 2 }, (_, index) => `$x_${index}$`).join(' '))
  assert.equal(inline.filter(token => token.type === 'math_inline').length, MATH_MARKDOWN_FORMULA_LIMIT)
  const text = inline.filter(token => token.type === 'text').map(token => token.content).join('')
  assert.ok(text.endsWith(`$x_${MATH_MARKDOWN_FORMULA_LIMIT}$ $x_${MATH_MARKDOWN_FORMULA_LIMIT + 1}$`))
  assert.deepEqual((({ type, block, content }) => ({ type, block, content }))(inline.at(-1)), notice)
  assert.equal(inline.filter(token => token.type === 'math_limit').length, 1)

  // Blocks are parsed before inline content, so display formulas count first. Past the limit
  // the token carries no TeX and the renderer shows meta.raw.
  const blocks = Array.from({ length: MATH_MARKDOWN_FORMULA_LIMIT + 1 }, (_, index) => `$$y_${index}$$`).join('\n\n')
  const tokens = parseInline(`${blocks}\n\nthen $z$`)
  const display = tokens.filter(token => token.type === 'math_display')
  assert.equal(display.length, MATH_MARKDOWN_FORMULA_LIMIT + 1)
  assert.equal(display.at(-2).content, `y_${MATH_MARKDOWN_FORMULA_LIMIT - 1}`)
  assert.equal(display.at(-1).content, '')
  assert.deepEqual(display.at(-1).meta, { raw: `$$y_${MATH_MARKDOWN_FORMULA_LIMIT}$$`, display: true })
  assert.equal(tokens.some(token => token.type === 'math_inline'), false)
  assert.match(tokens.filter(token => token.type === 'text').map(token => token.content).join(''), /then \$z\$$/)
  assert.deepEqual((({ type, block, content }) => ({ type, block, content }))(tokens.at(-1)), notice)
})
