import type { Palette } from '../theme'
import { fonts, scaleChatFont } from './typography'

export const MARKDOWN_TABLE_MIN_COLUMN_WIDTH = 112
export const MARKDOWN_TABLE_MAX_COLUMN_WIDTH = 320
// Multi-word cells wrap once their one-line width passes this point; a single
// unbreakable token may still widen the column up to the maximum.
const MARKDOWN_TABLE_WRAP_WIDTH = 240
// Body glyphs average ~0.55em of the 15.5pt font; 0.65em keeps digit- and
// capital-heavy tokens such as `jing-debug-1e47:7850` on one line. Wide CJK
// glyphs count as two units.
const MARKDOWN_TABLE_UNIT_WIDTH = 10
const MARKDOWN_TABLE_CELL_PADDING = 12
const WIDE_CHARACTER = /[\u1100-\u115F\u2E80-\uA4CF\uAC00-\uD7A3\uF900-\uFAFF\uFE30-\uFE4F\uFF00-\uFF60\uFFE0-\uFFE6]|[\u{1F300}-\u{1FAFF}\u{20000}-\u{3FFFD}]/u

type MarkdownTableNode = {
  type?: unknown
  content?: unknown
  children?: readonly MarkdownTableNode[]
}

/**
 * Content-sized column widths, like the desktop HTML table: each column is as
 * wide as its longest cell (bounded) and never narrower than its longest word,
 * so cell text wraps only at spaces. One entry per column, at least one.
 */
export function markdownTableColumnWidths(node: MarkdownTableNode, fontScale: number): number[] {
  const widths: number[] = []

  const cellText = (candidate: MarkdownTableNode): string => {
    if (candidate.type === 'text' || candidate.type === 'code_inline') return typeof candidate.content === 'string' ? candidate.content : ''
    if (candidate.type === 'softbreak' || candidate.type === 'hardbreak') return '\n'
    return candidate.children?.map(cellText).join('') ?? ''
  }
  const textUnits = (text: string): number => {
    let units = 0
    for (const character of text) units += WIDE_CHARACTER.test(character) ? 2 : 1
    return units
  }
  // CJK characters can break between glyphs rather than forming one unbreakable word;
  // only contiguous non-whitespace, non-CJK runs (URLs, identifiers, numbers) widen past the wrap target.
  const longestUnbreakableUnits = (text: string): number => {
    let maxUnits = 0
    let runUnits = 0
    for (const character of text) {
      if (/\s/u.test(character) || WIDE_CHARACTER.test(character)) {
        if (runUnits > maxUnits) maxUnits = runUnits
        runUnits = 0
      } else {
        runUnits += 1
      }
    }
    return Math.max(maxUnits, runUnits)
  }
  const visit = (candidate: MarkdownTableNode): void => {
    if (candidate.type !== 'tr') {
      candidate.children?.forEach(visit)
      return
    }
    candidate.children?.filter(child => child.type === 'th' || child.type === 'td').forEach((cell, column) => {
      const lines = cellText(cell).split('\n').map(part => part.trim())
      const longestLineUnits = Math.max(0, ...lines.map(textUnits))
      const line = Math.min(longestLineUnits * MARKDOWN_TABLE_UNIT_WIDTH, MARKDOWN_TABLE_WRAP_WIDTH)
      const longestWord = Math.max(0, ...lines.map(longestUnbreakableUnits)) * MARKDOWN_TABLE_UNIT_WIDTH
      const width = Math.max(line, longestWord) + MARKDOWN_TABLE_CELL_PADDING
      widths[column] = Math.max(widths[column] ?? 0, Math.min(MARKDOWN_TABLE_MAX_COLUMN_WIDTH, Math.max(MARKDOWN_TABLE_MIN_COLUMN_WIDTH, width)))
    })
  }

  visit(node)
  if (widths.length === 0) widths.push(MARKDOWN_TABLE_MIN_COLUMN_WIDTH)
  return widths.map(width => scaleChatFont(width, fontScale))
}

interface MarkdownItCoreLike {
  core: {
    ruler: {
      push: (
        ruleName: string,
        rule: (state: { src: string; tokens: Array<{ type: string; map: [number, number] | null; meta: unknown }> }) => void,
      ) => void
    }
  }
}

/**
 * Keep each table's own Markdown on its token so the expanded table view can
 * re-parse just that table: react-native-markdown-display copies `meta`, not
 * `map`, into the AST. Dedented so a table nested in a list still parses as a
 * table on its own instead of an indented code block, and a quoted table loses
 * its `> ` so Copy as Markdown gives a bare table.
 */
export function installMarkdownTableSource<T extends MarkdownItCoreLike>(markdown: T): T {
  markdown.core.ruler.push('agentsdock_table_source', state => {
    let lines: string[] | null = null
    for (const token of state.tokens) {
      if (token.type !== 'table_open' || !token.map) continue
      // Core rules run after normalize, so every line break in `src` is `\n`.
      if (!lines) lines = state.src.split('\n')
      const rows = lines.slice(token.map[0], token.map[1])
      const indent = Math.min(...rows.map(row => /^[ \t>]*/.exec(row)![0].length))
      token.meta = { ...(token.meta as object | null), source: rows.map(row => row.slice(indent)).join('\n') }
    }
  })
  return markdown
}

interface MarkdownItInlineTokenLike {
  content: string
  markup: string
}

interface MarkdownItInlineStateLike {
  src: string
  pos: number
  posMax: number
  env: Record<string, unknown>
  tokens: unknown[]
  md: {
    inline: {
      parse: (src: string, md: unknown, env: Record<string, unknown>, outTokens: unknown[]) => void
    }
  }
  push: (type: string, tag: string, nesting: number) => MarkdownItInlineTokenLike
}

interface MarkdownItInlineRulerLike {
  inline?: {
    ruler?: {
      before: (
        beforeName: string,
        ruleName: string,
        rule: (state: MarkdownItInlineStateLike, silent: boolean) => boolean,
      ) => void
    }
  }
}

const SAFE_INLINE_HTML_BREAK_RE = /^<br\s*\/?>/i
const SAFE_INLINE_HTML_OPEN_RE = /^<(small|b|strong|i|em|s|del|u|sub|sup|code)\s*>/i
const SAFE_INLINE_HTML_TOKEN_MAP: Record<string, string> = {
  small: 'html_small',
  b: 'strong',
  strong: 'strong',
  i: 'em',
  em: 'em',
  s: 's',
  del: 's',
  u: 'html_u',
  sub: 'html_sub',
  sup: 'html_sup',
}

function findMatchingInlineHtmlClose(
  src: string,
  from: number,
  max: number,
  tag: string,
  skipMarkdownCode: boolean,
): { closeStart: number; closeEnd: number } | null {
  const openRe = new RegExp(`^<${tag}\\s*>`, 'i')
  const closeRe = new RegExp(`^<\\/${tag}\\s*>`, 'i')
  let depth = 1
  let cursor = from
  while (cursor < max) {
    const ch = src.charCodeAt(cursor)
    if (skipMarkdownCode && ch === 0x5C && cursor + 1 < max) {
      cursor += 2
      continue
    }
    if (skipMarkdownCode && ch === 0x60) {
      let ticks = 1
      while (cursor + ticks < max && src.charCodeAt(cursor + ticks) === 0x60) ticks += 1
      let scan = cursor + ticks
      let closed = false
      while (scan < max) {
        if (src.charCodeAt(scan) === 0x60) {
          let run = 1
          while (scan + run < max && src.charCodeAt(scan + run) === 0x60) run += 1
          if (run === ticks) {
            cursor = scan + run
            closed = true
            break
          }
          scan += run
          continue
        }
        scan += 1
      }
      if (closed) continue
      cursor += ticks
      continue
    }
    if (ch === 0x3C) {
      const slice = src.slice(cursor, max)
      const closeMatch = closeRe.exec(slice)
      if (closeMatch) {
        depth -= 1
        if (depth === 0) return { closeStart: cursor, closeEnd: cursor + closeMatch[0].length }
        cursor += closeMatch[0].length
        continue
      }
      const openMatch = openRe.exec(slice)
      if (openMatch) {
        depth += 1
        cursor += openMatch[0].length
        continue
      }
    }
    cursor += 1
  }
  return null
}

/**
 * Render safe zero-attribute inline HTML formatting tags (`<br>`, `<small>`, `<b>`, `<i>`,
 * `<s>`, `<u>`, `<sub>`, `<sup>`, `<code>`) without enabling arbitrary raw HTML.
 * `<br>` emits `softbreak` (not `hardbreak`) because react-native-markdown-display marks
 * `hardbreak` as `block: true`, which splits `textgroup` and breaks nested inline tags.
 */
export function installInlineHtmlMarkdown<T extends MarkdownItInlineRulerLike>(markdown: T): T {
  markdown.inline?.ruler?.before('html_inline', 'agentsdock_inline_html', (state, silent) => {
    const pos = state.pos
    if (state.src.charCodeAt(pos) !== 0x3C) return false
    const slice = state.src.slice(pos, state.posMax)

    const brMatch = SAFE_INLINE_HTML_BREAK_RE.exec(slice)
    if (brMatch) {
      if (!silent) state.push('softbreak', 'br', 0)
      state.pos = pos + brMatch[0].length
      return true
    }

    const openMatch = SAFE_INLINE_HTML_OPEN_RE.exec(slice)
    if (!openMatch) return false
    const tag = openMatch[1]!.toLowerCase()
    const openEnd = pos + openMatch[0].length
    const close = findMatchingInlineHtmlClose(state.src, openEnd, state.posMax, tag, tag !== 'code')
    if (!close) return false

    if (!silent) {
      if (tag === 'code') {
        const token = state.push('code_inline', 'code', 0)
        token.markup = openMatch[0]
        token.content = state.src.slice(openEnd, close.closeStart)
      } else {
        const tokenBase = SAFE_INLINE_HTML_TOKEN_MAP[tag]!
        const openToken = state.push(`${tokenBase}_open`, tag, 1)
        openToken.markup = openMatch[0]
        const innerTokens: unknown[] = []
        state.md.inline.parse(state.src.slice(openEnd, close.closeStart), state.md, state.env, innerTokens)
        state.tokens.push(...innerTokens)
        const closeToken = state.push(`${tokenBase}_close`, tag, -1)
        closeToken.markup = state.src.slice(close.closeStart, close.closeEnd)
      }
    }
    state.pos = close.closeEnd
    return true
  })
  return markdown
}

/**
 * Agents such as Antigravity emit `[file.ts](file:///abs/path#L10-L20)`.
 * markdown-it blocks `file:` by default; allow `file://` so openCanvasLink /
 * openWorkspacePathLink can handle them while keeping javascript:/vbscript:/data: blocked.
 */
export function installChatMarkdownLinks<T extends { validateLink: (url: string) => boolean }>(markdown: T): T {
  const defaultValidateLink = markdown.validateLink
  markdown.validateLink = (url: string) => /^file:\/\//i.test(url.trim()) || defaultValidateLink(url)
  return markdown
}

export function markdownTableSource(table: { type?: unknown; sourceMeta?: unknown }): string {
  return (table.sourceMeta as { source: string }).source
}

export function createMarkdownStyle(colors: Palette, fontScale: number, compact = false): Record<string, Record<string, string | number>> {
  const bodySize = scaleChatFont(compact ? 12 : 15.5, fontScale)
  const bodyLineHeight = scaleChatFont(compact ? 19 : 23, fontScale)
  const smallSize = scaleChatFont(compact ? 10.5 : 13, fontScale)
  const smallLineHeight = scaleChatFont(compact ? 15.5 : 19, fontScale)
  const scriptSize = scaleChatFont(compact ? 9.5 : 11.5, fontScale)
  const codeSize = scaleChatFont(compact ? 11 : 12.5, fontScale)
  const codeLineHeight = scaleChatFont(compact ? 16 : 18, fontScale)
  const blockSpacing = compact ? 6 : 10

  return {
    body: {
      color: colors.text,
      fontFamily: fonts.ui,
      fontSize: bodySize,
      lineHeight: bodyLineHeight,
    },
    paragraph: {
      color: colors.text,
      fontSize: bodySize,
      lineHeight: bodyLineHeight,
      marginTop: 0,
      marginBottom: blockSpacing,
      minWidth: 0,
    },
    heading1: {
      color: colors.text,
      fontSize: scaleChatFont(compact ? 18 : 23, fontScale),
      lineHeight: scaleChatFont(compact ? 24 : 30, fontScale),
      fontWeight: '800',
      marginTop: compact ? 8 : 10,
      marginBottom: compact ? 6 : 8,
    },
    heading2: {
      color: colors.text,
      fontSize: scaleChatFont(compact ? 15 : 19, fontScale),
      lineHeight: scaleChatFont(compact ? 21 : 26, fontScale),
      fontWeight: '800',
      marginTop: compact ? 8 : 10,
      marginBottom: compact ? 5 : 7,
    },
    heading3: {
      color: colors.text,
      fontSize: scaleChatFont(compact ? 13.5 : 17, fontScale),
      lineHeight: scaleChatFont(compact ? 20 : 24, fontScale),
      fontWeight: '700',
      marginTop: compact ? 6 : 8,
      marginBottom: compact ? 4 : 6,
    },
    heading4: {
      color: colors.text,
      fontSize: bodySize,
      lineHeight: bodyLineHeight,
      fontWeight: '700',
      marginTop: compact ? 6 : 8,
      marginBottom: compact ? 4 : 6,
    },
    heading5: { color: colors.text, fontSize: bodySize, lineHeight: bodyLineHeight, fontWeight: '700' },
    heading6: { color: colors.text, fontSize: bodySize, lineHeight: bodyLineHeight, fontWeight: '700' },
    text: { color: colors.text, fontSize: bodySize, lineHeight: bodyLineHeight },
    // react-native-markdown-display places list content in a flex row. Without
    // an explicit shrinkable width, iOS can measure the selectable UITextView
    // against the unindented paragraph width and then render it in the narrower
    // list slot. UIKit responds by tail-truncating the final wrapped line even
    // though numberOfLines is unlimited.
    textgroup: { flexShrink: 1, minWidth: 0, maxWidth: '100%', width: '100%' },
    link: { color: colors.blue, textDecorationLine: 'underline' },
    strong: { color: colors.text },
    em: { color: colors.text },
    html_small: { color: colors.muted, fontSize: smallSize, lineHeight: smallLineHeight },
    html_u: { textDecorationLine: 'underline' },
    html_sub: { fontSize: scriptSize, lineHeight: smallLineHeight },
    html_sup: { fontSize: scriptSize, lineHeight: smallLineHeight },
    code_inline: {
      color: colors.text,
      backgroundColor: colors.raised,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 4,
      paddingHorizontal: 4,
      paddingVertical: 1,
      fontFamily: fonts.mono,
      fontSize: codeSize,
    },
    code_block: {
      color: colors.text,
      backgroundColor: colors.raised,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 6,
      padding: compact ? 8 : 10,
      fontFamily: fonts.mono,
      fontSize: codeSize,
      lineHeight: codeLineHeight,
      marginBottom: blockSpacing,
    },
    fence: {
      color: colors.text,
      backgroundColor: colors.raised,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 6,
      padding: compact ? 8 : 10,
      fontFamily: fonts.mono,
      fontSize: codeSize,
      lineHeight: codeLineHeight,
      marginBottom: blockSpacing,
    },
    blockquote: {
      backgroundColor: colors.raised,
      borderColor: colors.blue,
      borderLeftWidth: 3,
      paddingHorizontal: compact ? 8 : 10,
      marginBottom: blockSpacing,
    },
    list_item: { flexDirection: 'row', justifyContent: 'flex-start', minWidth: 0, width: '100%' },
    bullet_list_icon: { color: colors.muted, marginLeft: 8, marginRight: 8 },
    bullet_list_content: { flex: 1, flexShrink: 1, minWidth: 0 },
    ordered_list_icon: { color: colors.muted, marginLeft: 8, marginRight: 8 },
    ordered_list_content: { flex: 1, flexShrink: 1, minWidth: 0 },
    hr: {
      backgroundColor: colors.border,
      height: 1,
      marginTop: compact ? 6 : 8,
      marginBottom: compact ? 8 : 12,
    },
    table: {
      borderColor: colors.border,
      borderWidth: 1,
      marginBottom: 0,
    },
    tr: { borderBottomWidth: 1, borderColor: colors.border, flexDirection: 'row' },
    th: { flex: 1, padding: compact ? 4 : 6, backgroundColor: colors.raised },
    td: { flex: 1, padding: compact ? 4 : 6, backgroundColor: colors.surface },
  }
}
