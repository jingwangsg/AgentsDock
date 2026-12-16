// Localized display strings use semantic catalog keys.
import { t } from '@shared/i18n'
import { codexFollowupPrompt, rewriteCodexDirectives } from '../lib/codex-directives'
import { useLocale, type Locale } from '../lib/i18n'
import { createContext, memo, useCallback, useContext, useEffect, useMemo, useState, useSyncExternalStore, type KeyboardEvent, type MouseEvent, type ReactNode } from 'react'
import * as ContextMenu from '@radix-ui/react-context-menu'
import * as Dialog from '@radix-ui/react-dialog'
import ReactMarkdown, { defaultUrlTransform, type Components, type Options as ReactMarkdownOptions } from 'react-markdown'
import remarkGfm from 'remark-gfm'
import remarkMath from 'remark-math'
import remarkCjkFriendly from 'remark-cjk-friendly'
import rehypeHighlight from 'rehype-highlight'
import rehypeKatex from 'rehype-katex'
import 'katex/dist/katex.min.css'
import { Check, ChevronDown, ChevronUp, Code, Copy, FileCode2, Maximize2, Workflow, X } from 'lucide-react'
import { isEditorTextFile } from '@shared/file-content-type'
import { internalWorkspaceLinkURL } from '@shared/workspace-link-url'
import { normalizeSecurePeerJoinTarget } from '@shared/secure-peer'
import { DEFAULT_SERVER_URL } from '@shared/server-url'
import { openInZedInput } from '@shared/ssh-host-alias'
import type { AgentFile, ChatReference, TeamReference } from '@shared/types'
import { chatIdToken, chatReferenceDisplayText, liveChatReferenceTitle, parseStoredChatReferences } from '../lib/chat-references'
import { cleanIPCError, saveAgentFile } from '../lib/file-actions'
import { parseStoredTeamReferences, teamReferenceText } from '../lib/team-references'
import { openTeamMessageLink, parseTeamMessageLink } from '../lib/team-message-links'
import { useTransientClose } from '../lib/transient-close'
import {
  parseWorkspaceCodeReference,
  requestOpenAgentFile,
  requestOpenCodeReference,
  type OpenWorkspacePathDetail
} from '../lib/workspace-file-links'
import { useAppStore } from '../store/app-store'

const COLLAPSED_CHARACTERS = 6300
const COLLAPSED_LINES = 72
// remarkCjkFriendly: CommonMark refuses `**…：**Ruijie` as bold because the
// closing `**` sits between CJK punctuation and a letter; models write this constantly.
const REMARK_PLUGINS = [remarkGfm, remarkMath, remarkCjkFriendly, remarkSafeInlineHtml]
const REHYPE_PLUGINS = [rehypeHighlight, rehypeKatex]
const EMPTY_FILES: AgentFile[] = []
const EMPTY_CHAT_REFERENCES: readonly ChatReference[] = []
const EMPTY_TEAM_REFERENCES: readonly TeamReference[] = []
const MarkdownLocaleContext = createContext<Locale>('en')
const InsideLinkContext = createContext(false)

interface MarkdownContentProps {
  text: string
  files?: AgentFile[]
  sessionId?: string
  inlineChatReferences?: readonly ChatReference[]
  inlineTeamReferences?: readonly TeamReference[]
  onChatReferenceClick?: (reference: ChatReference) => void
  compact?: boolean
  fold?: boolean
  rehypePlugins?: NonNullable<ReactMarkdownOptions['rehypePlugins']>
  resolveImageSource?: (source: string) => string | undefined
  preserveEnglishUI?: boolean
}

export const MarkdownContent = memo(function MarkdownContent({
  text,
  files = EMPTY_FILES,
  sessionId,
  inlineChatReferences = EMPTY_CHAT_REFERENCES,
  inlineTeamReferences = EMPTY_TEAM_REFERENCES,
  onChatReferenceClick,
  compact = false,
  fold = true,
  rehypePlugins = REHYPE_PLUGINS,
  resolveImageSource,
  preserveEnglishUI = false
}: MarkdownContentProps) {
  const locale = useLocale()
  const uiLocale = preserveEnglishUI ? 'en' : locale
  const [expanded, setExpanded] = useState(false)
  const preparedChatReferences = useMemo(
    () => prepareInlineChatReferences(text, inlineChatReferences, inlineTeamReferences, sessionId),
    [inlineChatReferences, inlineTeamReferences, sessionId, text]
  )
  // Chips name their chat by its current title; the markers keep the sent text for positions.
  // One joined string: the selector returns a stable primitive, so only a title change re-renders.
  const liveTitles = useAppStore(state => preparedChatReferences.markers
    .map(marker => marker.kind === 'chat' ? liveChatReferenceTitle(marker.reference, state, sessionId) : '')
    .join('\u0000'))
  const chatTitles = useMemo(() => liveTitles.split('\u0000'), [liveTitles])
  const normalized = useMemo(
    // After reference preparation, whose markers are matched against the original text.
    () => normalizeMathDelimiters(stripDecorativeEmojiPrefixes(rewriteCodexDirectives(preparedChatReferences.text))),
    [preparedChatReferences.text]
  )
  const restoredNormalized = useMemo(
    () => restoreInlineChatReferenceText(normalized, preparedChatReferences.markers),
    [normalized, preparedChatReferences.markers]
  )
  const clipped = useMemo(
    () => fold ? clipText(normalized, preparedChatReferences.markers) : null,
    [fold, normalized, preparedChatReferences.markers]
  )
  const shouldFold = clipped !== null && clipped.hidden > 0
  const shown = shouldFold && !expanded ? clipped.text : normalized
  const remarkPlugins = useMemo<NonNullable<ReactMarkdownOptions['remarkPlugins']>>(() => (
    preparedChatReferences.markers.length > 0
      ? [...REMARK_PLUGINS, remarkInlineChatReferences(preparedChatReferences.markers)]
      : REMARK_PLUGINS
  ) as NonNullable<ReactMarkdownOptions['remarkPlugins']>, [preparedChatReferences.markers])
  const onLink = useCallback((event: MouseEvent<HTMLElement>, href?: string) => {
    event.preventDefault()
    if (!href) return
    const followup = codexFollowupPrompt(href)
    if (followup !== null) {
      // A suggestion goes into the composer for review, like Canvas feedback; it is never sent here.
      if (sessionId) {
        const store = useAppStore.getState()
        const current = store.drafts[sessionId] ?? ''
        store.setDraftForSession(sessionId, current.trim() ? `${current.replace(/\s+$/, '')}\n\n${followup}` : followup)
      }
      return
    }
    if (openTeamMessageLink(href)) return
    // Web links open in the app's browser tab; the right-click menu still offers the system browser and Copy link.
    if (/^https?:\/\//i.test(href)) { void useAppStore.getState().openLinkInBrowser(href, sessionId ?? null); return }
    if (/^mailto:/i.test(href)) { void window.agentsDock.native.openExternal(href); return }
    if (/\.canvas\.tsx(?:[?#].*)?$/i.test(href)) {
      window.dispatchEvent(new CustomEvent('agentsdock:open-canvas', { detail: { sessionId: sessionId ?? null, path: href } }))
      return
    }
    if (canonicalSecurePeerInvite(href)) {
      window.dispatchEvent(new CustomEvent('agentsdock:open-secure-peer-invite', { detail: { invite: href } }))
      return
    }
    if (href.startsWith('#')) return
    const decoded = decodeLinkTarget(href)
    const reference = parseWorkspaceCodeReference(decoded)
    const clean = (reference?.path ?? decoded).replace(/^\.\//, '')
    // A path the agent republished has several copies in event order; a link names the newest.
    const file = files.findLast(candidate => (
      candidate.path === clean
      || candidate.source_path === clean
      || candidate.filename === clean
      || candidate.path?.endsWith(`/${clean}`)
      || candidate.source_path?.endsWith(`/${clean}`)
    ))
    if (file) {
      if (!sessionId) return
      if (window.agentsDock.sharedChat) void saveAgentFile(sessionId, file)
      else if (isEditorTextFile(file)) requestOpenAgentFile(sessionId, file, reference ?? {})
      else void window.agentsDock.files.open(sessionId, file)
      return
    }
    if (sessionId && reference) {
      requestOpenCodeReference(sessionId, reference)
      return
    }
    // decodeLinkTarget already dropped file://; any other scheme is not a path.
    // One-letter "schemes" are Windows drive letters. Also strip trailing #L10(-L20)
    // line anchors from non-code files so openLocalPath / open-workspace-path resolves the file.
    const path = decoded.trim().replace(/#L\d+(?:C\d+)?(?:-L?\d+(?:C\d+)?)?$/i, '')
    if (sessionId && path && !window.agentsDock.sharedChat && !/^[a-z][a-z0-9+.-]+:/i.test(path)) {
      const ipcMessage = (error: unknown) => cleanIPCError(error instanceof Error ? error.message : String(error))
      const openByPath = () => {
        const state = useAppStore.getState()
        if (state.profiles.find(profile => profile.id === state.activeProfileId)?.serverUrl === DEFAULT_SERVER_URL) {
          void window.agentsDock.files.openLocalPath(sessionId, path).catch(error => state.setError(ipcMessage(error)))
        } else {
          window.dispatchEvent(new CustomEvent<OpenWorkspacePathDetail>('agentsdock:open-workspace-path', {
            detail: { sessionId, path, mayBeDirectory: true }
          }))
        }
      }
      // A file the agent published elsewhere in this chat still opens through the server's artifact
      // lookup, as before; only "not a registered artifact" (404) makes the link a plain path.
      void window.agentsDock.files.openLinked(sessionId, href).then(undefined, error => {
        if (/Linked file failed: 404\b/.test(ipcMessage(error))) openByPath()
        else useAppStore.getState().setError(ipcMessage(error))
      })
      return
    }
    if (sessionId) void window.agentsDock.files.openLinked(sessionId, href)
  }, [files, sessionId])
  const link = useCallback((href: string | undefined, children: ReactNode) => {
    if (!isWorkspaceLink(href)) return <a href={href} onClick={event => onLink(event, href)}>{children}</a>
    const target = decodeLinkTarget(href!)
    const anchor = <a
      href={internalWorkspaceLinkURL(href!)}
      className="workspace-reference-link"
      title={`Open ${target}`}
      onClick={event => onLink(event, href)}
    >{children}</a>
    // Zed needs a full path on the chat's server, so only an absolute link, such as a worktree the agent
    // created, gets this menu; a shared-chat guest has no native access. The others keep the native Copy Path.
    return sessionId && !window.agentsDock.sharedChat && target.startsWith('/')
      ? <PathLinkMenu sessionId={sessionId} target={target}>{anchor}</PathLinkMenu>
      : anchor
  }, [onLink, sessionId])
  // Locale travels through context so updating labels does not replace these
  // React component types and discard selection, scroll or code-block state.
  const components = useMemo<Components>(() => ({
    a: ({ href, children }) => link(href, <InsideLinkContext.Provider value>{children}</InsideLinkContext.Provider>),
    img: ({ src, alt, node: _node, ...props }) => {
      const insideLink = useContext(InsideLinkContext)
      // Chat has no image source: the page policy blocks remote images and a server path is not a
      // page resource. Inside a link the image is plain text, so a click follows that link alone.
      if (!resolveImageSource) return !src ? null : insideLink ? alt || src : link(src, alt || src)
      const resolved = src ? resolveImageSource(src) : undefined
      return resolved ? <img {...props} src={resolved} alt={alt ?? ''} loading="lazy" /> : null
    },
    code: ({ className, children, node, ...props }) => {
      if (className) return <code className={className} {...props}>{children}</code>
      const value = textFromNode(children)
      const isInline = (
        node?.position?.start.line === node?.position?.end.line
        && !isIndentedCodeBlock(shown, node?.position)
      )
      const isLinkLabel = isCodeInsideMarkdownLink(shown, node?.position)
      const reference = sessionId && isInline && !isLinkLabel
        ? parseWorkspaceCodeReference(value)
        : null
      return reference
        ? <button
          type="button"
          className="inline-code inline-code-link"
          title={`Open ${reference.path}${reference.line ? ` at line ${reference.line}` : ''}`}
          onClick={() => { if (sessionId) requestOpenCodeReference(sessionId, reference) }}
        >{children}</button>
        : <code className="inline-code" {...props}>{children}</code>
    },
    pre: ({ children, node }) => {
      const code = node?.children[0]
      const classes = code?.type === 'element' ? code.properties.className : undefined
      if (!Array.isArray(classes) || !classes.includes('language-mermaid')) {
        return <CodeBlock fullSource={restoredNormalized}>{children}</CodeBlock>
      }
      // A fenced token ends on its closing fence only once that fence has
      // arrived; before that the block is still streaming in.
      const start = node?.position?.start.offset
      const end = node?.position?.end.offset
      const closed = start === undefined || end === undefined
        || /^[ \t]*(?:`{3,}|~{3,})[ \t]*$/.test(shown.slice(start, end).split('\n').at(-1) ?? '')
      const visibleText = textFromNode(children).replace(/\n$/, '')
      return <MermaidBlock source={fullCodeForVisible(restoredNormalized, visibleText)} closed={closed}>{children}</MermaidBlock>
    },
    span: function MarkdownSpan({ className, children, ...props }) {
      const uiLocale = useContext(MarkdownLocaleContext)
      const referenceIndex = inlineChatReferenceIndex(className)
      const marker = referenceIndex === null ? undefined : preparedChatReferences.markers[referenceIndex]
      if (marker) {
        const insideMarkdownLink = className?.split(/\s+/).includes('inside-markdown-link') === true
        if (marker.kind === 'team') {
          const title = insideMarkdownLink
            ? t('teamNetwork.reference.insideLink', { name: marker.displayText }, uiLocale)
            : teamReferenceTitle(marker.reference, uiLocale)
          return <span className={className} title={title} aria-label={title}>{children}</span>
        }
        const chatTitle = (referenceIndex === null ? '' : chatTitles[referenceIndex]) || marker.reference.display_title_snapshot
        const label = `${marker.displayText.startsWith('@@') ? '@@' : '@'}${chatTitle}`
        // What a selection copy puts in place of the label (TimelineRows' copySelectionWithChatTokens).
        const token = chatIdToken(marker.reference) ?? undefined
        const remote = marker.reference.target_kind === 'secure_peer'
        const title = insideMarkdownLink
          ? `${label} · Route hint inside link text`
          : remote
          ? `${label} · Secure route on paired server`
          : `${label} · Route hint`
        if (insideMarkdownLink) {
          return <span className={className} title={title} data-chat-token={token}>{label}</span>
        }
        // Only a chat on this server can be opened from its chip.
        if (marker.reference.target_kind !== undefined || !onChatReferenceClick) {
          return <span className={className} title={title} aria-label={title} data-chat-token={token}>{label}</span>
        }
        const activate = (event: MouseEvent<HTMLElement> | KeyboardEvent<HTMLElement>) => {
          event.preventDefault()
          event.stopPropagation()
          onChatReferenceClick(marker.reference)
        }
        return <span
          className={className}
          role="link"
          tabIndex={0}
          title={title}
          aria-label={t("ui.MarkdownContent.route_hint_for_0284c82", { "chat": chatTitle }, uiLocale)}
          data-chat-token={token}
          onClick={activate}
          onKeyDown={event => {
            if (event.key === 'Enter' || event.key === ' ') activate(event)
          }}
        >{label}</span>
      }
      return className?.split(/\s+/).includes('katex-error')
        ? <code className="math-fallback" title={t("ui.MarkdownContent.this_equation_could_not_be_rendered_0390d07", undefined, uiLocale)}>{children}</code>
        : <span className={className} {...props}>{children}</span>
    },
    table: ({ children, node }) => <MarkdownTable markdown={() => {
      // `shown` is a prefix of `normalized`, so its offsets index both. A table that
      // reaches the end of `shown` may be cut by the fold: copy its rows on from there,
      // up to the first line without a `|` (blank, heading, fence, list item).
      const { start, end } = node!.position!
      const lines = normalized.slice(start.offset!).split(/\r?\n/)
      const pipeless = lines.findIndex(line => !line.includes('|'))
      const count = end.offset! < shown.length ? end.line - start.line + 1 : pipeless < 0 ? lines.length : pipeless
      // Later rows repeat the container prefix before the first one (list indent, `> `),
      // so the copy pastes as a bare table.
      const prefix = start.offset! - (normalized.lastIndexOf('\n', start.offset! - 1) + 1)
      const rows = lines.slice(0, count).map(row => row.slice(Math.min(prefix, /^[ \t>]*/.exec(row)![0].length)))
      return restoreInlineChatReferenceText(rows.join('\n'), preparedChatReferences.markers)
    }}>{children}</MarkdownTable>,
    input: props => <input {...props} readOnly />
  }), [chatTitles, link, normalized, onChatReferenceClick, preparedChatReferences.markers, resolveImageSource, restoredNormalized, sessionId, shown])
  return (
    <div className={`markdown ${compact ? 'compact' : ''}`}>
      <MarkdownLocaleContext.Provider value={uiLocale}>
        <ReactMarkdown
          remarkPlugins={remarkPlugins}
          rehypePlugins={rehypePlugins}
          components={components}
          urlTransform={secureMarkdownURL}
        >{shown}</ReactMarkdown>
      </MarkdownLocaleContext.Provider>
      {shouldFold && (
        <button className="fold-notice" onClick={() => setExpanded(value => !value)}>
          <FileCode2 size={13} />
          <strong>{expanded ? t("ui.MarkdownContent.MarkdownContent.full_text_shown_inline_4b88701", undefined, uiLocale) : t("ui.MarkdownContent.MarkdownContent.characters_hidden_28f43d6", { "count": String(clipped.hidden.toLocaleString()) }, uiLocale)}</strong>
          <span>{t("ui.MarkdownContent.MarkdownContent.copy_always_uses_the_complete_message_a2782f5", undefined, uiLocale)}</span>
          {expanded ? <ChevronUp size={13} /> : <ChevronDown size={13} />}
        </button>
      )}
    </div>
  )
}, markdownContentPropsEqual)

/** Right-click menu of an absolute path link: open it in Zed on the chat's server, or copy it. */
function PathLinkMenu({ sessionId, target, children }: { sessionId: string; target: string; children: ReactNode }) {
  const uiLocale = useContext(MarkdownLocaleContext)
  // A code reference's `#L42` or `:42` places Zed's cursor; the copied path leaves it out.
  const reference = parseWorkspaceCodeReference(target)
  const path = reference?.path ?? target.replace(/#L\d+(?:C\d+)?(?:-L?\d+(?:C\d+)?)?$/i, '')
  const showError = (error: unknown) => useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
  const openInZed = () => {
    const state = useAppStore.getState()
    // openInZedInput reads only the chat id and a directory; giving the link's path as the directory
    // builds the header button's request (ssh host, alias, tunnel) for that path.
    const request = openInZedInput({ id: sessionId, cwd: path }, state.profiles.find(profile => profile.id === state.activeProfileId), state.profileGeneration)
    if (request) window.agentsDock.native.openInZed({ ...request, line: reference?.line, column: reference?.column }).catch(showError)
  }
  return <ContextMenu.Root>
    <ContextMenu.Trigger asChild>{children}</ContextMenu.Trigger>
    <ContextMenu.Portal>
      <ContextMenu.Content className="menu-content">
        <ContextMenu.Item className="menu-item" onSelect={openInZed}><Code size={14} />{t('openInZed.action', undefined, uiLocale)}</ContextMenu.Item>
        <ContextMenu.Item className="menu-item" onSelect={() => window.agentsDock.native.writeClipboard(path).catch(showError)}><Copy size={14} />{t('pathLink.copyPath', undefined, uiLocale)}</ContextMenu.Item>
      </ContextMenu.Content>
    </ContextMenu.Portal>
  </ContextMenu.Root>
}

function canonicalSecurePeerInvite(value: string): boolean {
  if (!value.startsWith('agentsdock://')) return false
  try { return normalizeSecurePeerJoinTarget(value).expectedCaFingerprint !== null } catch { return false }
}

function secureMarkdownURL(value: string, key: string): string {
  // A file:// link renders with the internal workspace URL and opens through onLink as a path;
  // an image must never load a local file.
  if (key === 'href' && /^file:\/\//i.test(value)) return value
  return parseTeamMessageLink(value) || canonicalSecurePeerInvite(value) || (key === 'href' && codexFollowupPrompt(value) !== null) ? value : defaultUrlTransform(value)
}

function markdownContentPropsEqual(previous: MarkdownContentProps, next: MarkdownContentProps): boolean {
  if (previous.text !== next.text || previous.sessionId !== next.sessionId ||
    previous.onChatReferenceClick !== next.onChatReferenceClick ||
    previous.resolveImageSource !== next.resolveImageSource ||
    (previous.preserveEnglishUI ?? false) !== (next.preserveEnglishUI ?? false) ||
    previous.rehypePlugins !== next.rehypePlugins ||
    (previous.compact ?? false) !== (next.compact ?? false) || (previous.fold ?? true) !== (next.fold ?? true) ||
    !chatReferencesEqual(previous.inlineChatReferences ?? [], next.inlineChatReferences ?? []) ||
    !teamReferencesEqual(previous.inlineTeamReferences ?? [], next.inlineTeamReferences ?? [])) return false
  const previousFiles = previous.files ?? []
  const nextFiles = next.files ?? []
  return previousFiles.length === nextFiles.length && previousFiles.every((file, index) => {
    const candidate = nextFiles[index]
    return file.id === candidate?.id
      && file.filename === candidate.filename
      && file.path === candidate.path
      && file.source_path === candidate.source_path
      && file.content_type === candidate.content_type
  })
}

function chatReferencesEqual(previous: readonly ChatReference[], next: readonly ChatReference[]): boolean {
  return previous.length === next.length && previous.every((reference, index) => {
    const candidate = next[index]
    return reference.session_id === candidate?.session_id
      && reference.display_title_snapshot === candidate.display_title_snapshot
      && reference.source_text_start === candidate.source_text_start
      && reference.source_text_end === candidate.source_text_end
      && reference.action === candidate.action
      && reference.grant_intent === candidate.grant_intent
      && reference.route_action === candidate.route_action
      && reference.target_kind === candidate.target_kind
      && reference.target_server_identity === candidate.target_server_identity
      && reference.target_connection_id === candidate.target_connection_id
      && reference.target_route_id === candidate.target_route_id
      && reference.target_route_revision === candidate.target_route_revision
  })
}

function teamReferencesEqual(previous: readonly TeamReference[], next: readonly TeamReference[]): boolean {
  return previous.length === next.length && previous.every((reference, index) => {
    const candidate = next[index]
    return reference.kind === candidate?.kind
      && ('recipient_kind' in reference ? reference.recipient_kind : undefined)
        === (candidate && 'recipient_kind' in candidate ? candidate.recipient_kind : undefined)
      && reference.team_id === candidate.team_id
      && reference.target_id === candidate.target_id
      && reference.display_name_snapshot === candidate.display_name_snapshot
      && reference.source_text_start === candidate.source_text_start
      && reference.source_text_end === candidate.source_text_end
      && reference.grant_intent === candidate.grant_intent
  })
}

function teamReferenceTitle(reference: TeamReference, locale: Locale): string {
  const key = reference.kind === 'skill' ? 'teamNetwork.reference.skill'
    : reference.recipient_kind === 'all_servers' ? 'teamNetwork.reference.allInboxes'
      : reference.recipient_kind === 'server' ? 'teamNetwork.reference.serverInbox'
        : reference.recipient_kind === 'human' ? 'teamNetwork.reference.person' : 'teamNetwork.bulletin'
  return `${teamReferenceText(reference)} · ${t(key, undefined, locale)}`
}

type InlineChatReferenceMarker = {
  marker: string
  displayText: string
  kind: 'chat'
  reference: ChatReference
} | {
  marker: string
  displayText: string
  kind: 'team'
  reference: TeamReference
}

interface MarkdownAstNode {
  type: string
  value?: string
  children?: MarkdownAstNode[]
  data?: {
    hName?: string
    hProperties?: Record<string, unknown>
  }
}

function prepareInlineChatReferences(
  text: string,
  chatReferences: readonly ChatReference[],
  teamReferences: readonly TeamReference[],
  sourceSessionId?: string
): { text: string; markers: InlineChatReferenceMarker[] } {
  const valid: Array<
    { kind: 'chat'; reference: ChatReference }
    | { kind: 'team'; reference: TeamReference }
  > = [
    ...parseStoredChatReferences(chatReferences, text, sourceSessionId)
      .map(reference => ({ kind: 'chat' as const, reference })),
    ...parseStoredTeamReferences(teamReferences, text)
      .map(reference => ({ kind: 'team' as const, reference }))
  ].sort((left, right) => (
    left.reference.source_text_start - right.reference.source_text_start
    || left.reference.source_text_end - right.reference.source_text_end
  ))
  if (valid.length === 0) return { text, markers: [] }

  const markers: InlineChatReferenceMarker[] = []
  let nextMarkerCodePoint = 0xe000
  let output = ''
  let cursor = 0
  for (const item of valid) {
    const { reference } = item
    while (
      nextMarkerCodePoint <= 0xf8ff
      && (text.includes(String.fromCharCode(nextMarkerCodePoint))
        || markers.some(candidate => candidate.marker[0] === String.fromCharCode(nextMarkerCodePoint)))
    ) nextMarkerCodePoint += 1
    if (nextMarkerCodePoint > 0xf8ff) break

    const markerCharacter = String.fromCharCode(nextMarkerCodePoint)
    nextMarkerCodePoint += 1
    const displayText = item.kind === 'chat'
      ? chatReferenceDisplayText(text, item.reference)
      : teamReferenceText(item.reference)
    const marker = markerCharacter.repeat(reference.source_text_end - reference.source_text_start)
    output += text.slice(cursor, reference.source_text_start)
    output += marker
    cursor = reference.source_text_end
    markers.push({ marker, displayText, kind: item.kind, reference } as InlineChatReferenceMarker)
  }
  output += text.slice(cursor)
  return { text: output, markers }
}

const SAFE_INLINE_HTML_BREAK_TAG = /^<br\s*\/?>$/i
const SAFE_INLINE_HTML_OPEN_TAG = /^<(small|b|strong|i|em|s|del|u|sub|sup|code)\s*>$/i
const SAFE_INLINE_HTML_CLOSE_TAG = /^<\/(small|b|strong|i|em|s|del|u|sub|sup|code)\s*>$/i

/**
 * Turn whitelisted zero-attribute inline HTML formatting tags (`<br>`, `<small>`,
 * `<b>`, `<i>`, `<s>`, `<u>`, `<sub>`, `<sup>`, `<code>`) into semantic mdast nodes
 * without enabling arbitrary raw HTML (`<div>`, `<img>`, `<script>`, or any tag with
 * attributes remain literal text in chat Markdown).
 */
function remarkSafeInlineHtml() {
  return (tree: MarkdownAstNode) => {
    if (tree.children) tree.children = transformSafeInlineHtmlChildren(tree.children)
  }
}

function transformSafeInlineHtmlChildren(children: MarkdownAstNode[]): MarkdownAstNode[] {
  const output: MarkdownAstNode[] = []
  let index = 0
  while (index < children.length) {
    const child = children[index]
    if (child.type === 'html' && typeof child.value === 'string') {
      const trimmed = child.value.trim()
      if (SAFE_INLINE_HTML_BREAK_TAG.test(trimmed)) {
        output.push({ type: 'break' })
        index += 1
        continue
      }
      const openMatch = SAFE_INLINE_HTML_OPEN_TAG.exec(trimmed)
      if (openMatch) {
        const tag = openMatch[1].toLowerCase()
        let depth = 1
        let closeIndex = -1
        for (let scan = index + 1; scan < children.length; scan += 1) {
          const candidate = children[scan]
          if (candidate.type !== 'html' || typeof candidate.value !== 'string') continue
          const candidateTrimmed = candidate.value.trim()
          const closeMatch = SAFE_INLINE_HTML_CLOSE_TAG.exec(candidateTrimmed)
          if (closeMatch && closeMatch[1].toLowerCase() === tag) {
            depth -= 1
            if (depth === 0) {
              closeIndex = scan
              break
            }
            continue
          }
          const nestedOpen = SAFE_INLINE_HTML_OPEN_TAG.exec(candidateTrimmed)
          if (nestedOpen && nestedOpen[1].toLowerCase() === tag) depth += 1
        }
        if (closeIndex >= 0) {
          const innerSlice = children.slice(index + 1, closeIndex)
          if (tag === 'code' && innerSlice.every(node => node.type === 'text' && typeof node.value === 'string')) {
            output.push({ type: 'inlineCode', value: innerSlice.map(node => node.value ?? '').join('') })
          } else {
            const inner = transformSafeInlineHtmlChildren(innerSlice)
            if (tag === 'b' || tag === 'strong') output.push({ type: 'strong', children: inner })
            else if (tag === 'i' || tag === 'em') output.push({ type: 'emphasis', children: inner })
            else if (tag === 's' || tag === 'del') output.push({ type: 'delete', children: inner })
            else output.push({ type: 'inlineHtmlFormatting', data: { hName: tag }, children: inner })
          }
          index = closeIndex + 1
          continue
        }
      }
      output.push(child)
      index += 1
      continue
    }
    if (child.children && child.type !== 'code' && child.type !== 'inlineCode') {
      child.children = transformSafeInlineHtmlChildren(child.children)
    }
    output.push(child)
    index += 1
  }
  return output
}

function remarkInlineChatReferences(markers: readonly InlineChatReferenceMarker[]) {
  return () => (tree: MarkdownAstNode) => restoreInlineChatReferenceNodes(tree, markers)
}

function restoreInlineChatReferenceNodes(
  node: MarkdownAstNode,
  markers: readonly InlineChatReferenceMarker[],
  insideMarkdownLink = false
): void {
  if (!node.children) {
    // Code/math leaves cannot contain inline children. Restore the authored
    // marker there as ordinary text so an unusual @Chat inside code never
    // leaks the private placeholder or becomes an interactive route.
    if (typeof node.value === 'string' && node.type !== 'text') {
      node.value = restoreInlineChatReferenceText(node.value, markers)
    }
    return
  }
  node.children = node.children.flatMap(child => {
    if (child.type !== 'text' || typeof child.value !== 'string') {
      restoreInlineChatReferenceNodes(child, markers, insideMarkdownLink || child.type === 'link')
      return [child]
    }
    return splitInlineChatReferenceText(child.value, markers, insideMarkdownLink)
  })
}

function splitInlineChatReferenceText(
  value: string,
  markers: readonly InlineChatReferenceMarker[],
  insideMarkdownLink = false
): MarkdownAstNode[] {
  const output: MarkdownAstNode[] = []
  let cursor = 0
  while (cursor < value.length) {
    let nextIndex = -1
    let nextMarkerIndex = -1
    markers.forEach((candidate, index) => {
      const found = value.indexOf(candidate.marker, cursor)
      if (found >= 0 && (nextIndex < 0 || found < nextIndex)) {
        nextIndex = found
        nextMarkerIndex = index
      }
    })
    if (nextIndex < 0 || nextMarkerIndex < 0) break
    if (nextIndex > cursor) output.push({ type: 'text', value: value.slice(cursor, nextIndex) })
    const candidate = markers[nextMarkerIndex]
    output.push({
      type: 'emphasis',
      children: [{ type: 'text', value: candidate.displayText }],
      data: {
        hName: 'span',
        hProperties: {
          className: [
            'timeline-inline-chat-reference',
            candidate.kind === 'chat' ? 'action-route' : 'action-team',
            ...(candidate.kind === 'team' ? ['team'] : []),
            `chat-reference-${nextMarkerIndex}`,
            ...(candidate.kind === 'chat' && candidate.reference.target_kind === 'secure_peer' ? ['remote'] : []),
            ...(insideMarkdownLink ? ['inside-markdown-link'] : [])
          ]
        }
      }
    })
    cursor = nextIndex + candidate.marker.length
  }
  if (cursor < value.length) output.push({ type: 'text', value: value.slice(cursor) })
  return output.length > 0 ? output : [{ type: 'text', value }]
}

function restoreInlineChatReferenceText(
  value: string,
  markers: readonly InlineChatReferenceMarker[]
): string {
  return markers.reduce(
    (restored, candidate) => restored.replaceAll(candidate.marker, candidate.displayText),
    value
  )
}

function inlineChatReferenceIndex(className?: string): number | null {
  const value = /(?:^|\s)chat-reference-(\d+)(?:\s|$)/u.exec(className ?? '')?.[1]
  if (value === undefined) return null
  const index = Number(value)
  return Number.isSafeInteger(index) && index >= 0 ? index : null
}

function CodeBlock({ children, fullSource }: { children: ReactNode; fullSource: string }) {
  const visibleText = textFromNode(children).replace(/\n$/, '')
  return (
    <div className="code-block">
      <div className="code-toolbar"><span>code</span><CopyCodeButton text={fullCodeForVisible(fullSource, visibleText)} /></div>
      <pre>{children}</pre>
    </div>
  )
}

function CopyCodeButton({ text }: { text: string }) {
  const uiLocale = useContext(MarkdownLocaleContext)
  const [copied, setCopied] = useState(false)
  const copy = async () => {
    try {
      await window.agentsDock.native.writeClipboard(normalizeShellContinuations(text))
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1200)
    } catch (error) {
      useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
    }
  }
  return <button type="button" title={t("ui.MarkdownContent.CodeBlock.copy_full_code_e0bb5a9", undefined, uiLocale)} onClick={() => void copy()}>{copied ? <Check size={13} /> : <Copy size={13} />}</button>
}

let mermaidRenderSequence = 0
// mermaid renders through global config and shared DOM scratch space, so
// diagrams that mount together (one message, several fences) take turns.
let mermaidRenderQueue: Promise<void> = Promise.resolve()

function subscribeDocumentTheme(onChange: () => void): () => void {
  const observer = new MutationObserver(onChange)
  observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] })
  return () => observer.disconnect()
}

function documentTheme(): 'light' | 'dark' {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark'
}

function MermaidBlock({ children, source, closed }: { children: ReactNode; source: string; closed: boolean }) {
  const uiLocale = useContext(MarkdownLocaleContext)
  const theme = useSyncExternalStore(subscribeDocumentTheme, documentTheme)
  const [showSource, setShowSource] = useState(false)
  const [rendered, setRendered] = useState<{ svg?: string; error?: string } | null>(null)
  useEffect(() => {
    let cancelled = false
    const run = () => {
      mermaidRenderQueue = mermaidRenderQueue.then(async () => {
        if (cancelled) return
        try {
          const { default: mermaid } = await import('mermaid')
          mermaid.initialize({ startOnLoad: false, securityLevel: 'strict', suppressErrorRendering: true, theme: theme === 'light' ? 'default' : 'dark' })
          // A fresh id per call: mermaid deletes any element carrying the
          // render id, which would include the SVG already on screen.
          const { svg } = await mermaid.render(`mermaid-${++mermaidRenderSequence}`, source)
          if (!cancelled) setRendered({ svg })
        } catch (error) {
          if (!cancelled) setRendered({ error: error instanceof Error ? error.message : String(error) })
        }
      })
    }
    // An open fence is still streaming; parse it only once the text has been idle.
    const timer = window.setTimeout(run, closed ? 0 : 400)
    return () => { cancelled = true; window.clearTimeout(timer) }
  }, [closed, source, theme])
  const svg = showSource ? undefined : rendered?.svg
  return (
    <div className="code-block mermaid-block">
      <div className="code-toolbar">
        <span>mermaid</span>
        <span className="code-toolbar-actions">
          {rendered?.svg !== undefined && (
            <button
              type="button"
              title={t(showSource ? 'ui.MarkdownContent.MermaidBlock.show_diagram' : 'ui.MarkdownContent.MermaidBlock.show_source', undefined, uiLocale)}
              aria-pressed={showSource}
              onClick={() => setShowSource(value => !value)}
            >{showSource ? <Workflow size={13} /> : <Code size={13} />}</button>
          )}
          <CopyCodeButton text={source} />
        </span>
      </div>
      {svg !== undefined
        ? <div className="mermaid-diagram" role="img" aria-label={t('ui.MarkdownContent.MermaidBlock.diagram', undefined, uiLocale)} dangerouslySetInnerHTML={{ __html: svg }} />
        : <pre>{children}</pre>}
      {rendered?.error !== undefined && (
        <p className="mermaid-error">
          <span>{t('ui.MarkdownContent.MermaidBlock.could_not_render', undefined, uiLocale)}</span>
          <code>{rendered.error}</code>
        </p>
      )}
    </div>
  )
}

function MarkdownTable({ children, markdown }: { children: ReactNode; markdown: () => string }) {
  const uiLocale = useContext(MarkdownLocaleContext)
  const [expanded, setExpanded] = useState(false)
  const [copied, setCopied] = useState(false)
  useTransientClose(expanded, () => setExpanded(false))
  const expandLabel = t('ui.MarkdownContent.expandTable', undefined, uiLocale)
  const copyLabel = t('ui.MarkdownContent.copyTableMarkdown', undefined, uiLocale)
  const copy = async () => {
    try {
      await window.agentsDock.native.writeClipboard(markdown())
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1200)
    } catch (error) {
      useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
    }
  }
  return (
    <div className="table-frame">
      <div className="table-scroll"><table>{children}</table></div>
      <button type="button" className="icon-button table-expand" aria-label={expandLabel} title={expandLabel} onClick={() => setExpanded(true)}><Maximize2 size={13} /></button>
      {expanded && (
        <Dialog.Root open onOpenChange={open => { if (!open) setExpanded(false) }}>
          <Dialog.Portal>
            <Dialog.Overlay className="dialog-overlay" />
            <Dialog.Content className="table-dialog" aria-describedby={undefined}>
              <div className="table-dialog-head">
                <Dialog.Title>{t('ui.MarkdownContent.table', undefined, uiLocale)}</Dialog.Title>
                <button type="button" className="icon-button" aria-label={copyLabel} title={copyLabel} onClick={() => void copy()}>{copied ? <Check size={15} /> : <Copy size={15} />}</button>
                <Dialog.Close asChild><button type="button" className="icon-button" aria-label={t('ui.MarkdownContent.closeTable', undefined, uiLocale)}><X size={16} /></button></Dialog.Close>
              </div>
              {/* `children` are the rows react-markdown already rendered; mounting them again avoids a second parse of the message. */}
              <div className="table-dialog-body markdown"><table>{children}</table></div>
            </Dialog.Content>
          </Dialog.Portal>
        </Dialog.Root>
      )}
    </div>
  )
}

function fullCodeForVisible(source: string, visible: string): string {
  const blocks = [...source.matchAll(/(?:^|\n)[ \t]*(`{3,}|~{3,})[^\n]*\n([\s\S]*?)(?:\n[ \t]*\1(?:\n|$)|$)/g)]
  const match = blocks.find(candidate => {
    const body = candidate[2].replace(/\n$/, '')
    return body === visible || body.startsWith(visible) || visible.startsWith(body)
  })
  return (match?.[2] ?? visible).replace(/\n$/, '')
}

function clipText(
  text: string,
  markers: readonly InlineChatReferenceMarker[] = []
): { text: string; hidden: number } {
  const lines = text.split('\n')
  let visible = lines.slice(0, COLLAPSED_LINES).join('\n')
  if (visible.length > COLLAPSED_CHARACTERS) visible = visible.slice(0, COLLAPSED_CHARACTERS)
  // Never expose a partial private marker at the fold boundary. The complete
  // inline route appears after expansion instead.
  for (const candidate of markers) {
    const start = text.indexOf(candidate.marker)
    if (start >= 0 && start < visible.length && start + candidate.marker.length > visible.length) {
      visible = visible.slice(0, start)
    }
  }
  return { text: visible.trimEnd(), hidden: Math.max(0, text.length - visible.length) }
}

function stripDecorativeEmojiPrefixes(text: string): string {
  return text.replace(/^[ \t]*(?::[A-Za-z0-9_+\-]+:[ \t]*)+/gm, '')
}

function normalizeMathDelimiters(text: string): string {
  let output = ''
  let index = 0
  let lineStart = true
  let fence: { character: string; length: number } | null = null
  let inlineTicks = 0

  while (index < text.length) {
    if (lineStart) {
      const lineEnd = text.indexOf('\n', index)
      const end = lineEnd < 0 ? text.length : lineEnd
      const marker = /^[ \t]*(`{3,}|~{3,})/.exec(text.slice(index, end))?.[1]
      if (fence || marker) {
        if (marker) {
          if (!fence) fence = { character: marker[0], length: marker.length }
          else if (marker[0] === fence.character && marker.length >= fence.length) fence = null
        }
        output += text.slice(index, end)
        if (lineEnd >= 0) output += '\n'
        index = lineEnd < 0 ? text.length : lineEnd + 1
        lineStart = true
        continue
      }
    }

    if (text[index] === '`') {
      let runLength = 1
      while (text[index + runLength] === '`') runLength += 1
      inlineTicks = inlineTicks === 0 ? runLength : runLength === inlineTicks ? 0 : inlineTicks
      output += text.slice(index, index + runLength)
      index += runLength
      lineStart = false
      continue
    }

    if (inlineTicks === 0 && text.startsWith('\\[', index)) {
      const closing = text.indexOf('\\]', index + 2)
      if (closing >= 0) {
        output += `\n\n$$\n${text.slice(index + 2, closing).trim()}\n$$\n\n`
        index = closing + 2
        lineStart = text[index - 1] === '\n'
        continue
      }
    }

    if (inlineTicks === 0 && text.startsWith('$$', index) && text[index - 1] !== '\\') {
      const closing = text.indexOf('$$', index + 2)
      if (closing >= 0) {
        output += `\n\n$$\n${text.slice(index + 2, closing).trim()}\n$$\n\n`
        index = closing + 2
        lineStart = true
        continue
      }
    }

    if (inlineTicks === 0 && text.startsWith('\\(', index)) {
      const closing = text.indexOf('\\)', index + 2)
      if (closing >= 0) {
        output += `$${text.slice(index + 2, closing).trim()}$`
        index = closing + 2
        lineStart = text[index - 1] === '\n'
        continue
      }
    }

    const character = text[index]
    output += character
    index += 1
    lineStart = character === '\n'
  }

  return output
}

function textFromNode(node: ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (Array.isArray(node)) return node.map(textFromNode).join('')
  if (node && typeof node === 'object' && 'props' in node) return textFromNode((node as { props: { children?: ReactNode } }).props.children)
  return ''
}

export function decodeLinkTarget(href: string): string {
  let withoutScheme = href.replace(/^file:\/\/(?:localhost)?/i, '')
  if (/^\/[a-z]:\//i.test(withoutScheme)) withoutScheme = withoutScheme.slice(1)
  try {
    return decodeURIComponent(withoutScheme)
  } catch {
    return withoutScheme
  }
}

function isWorkspaceLink(href?: string): boolean {
  if (!href) return false
  if (/^agentsdock:/i.test(href) || codexFollowupPrompt(href) !== null) return false
  return !/^(?:https?:\/\/|mailto:)/i.test(href)
    && !href.startsWith('#')
}

function isCodeInsideMarkdownLink(
  source: string,
  position?: { start: { offset?: number }; end: { offset?: number } }
): boolean {
  const start = position?.start.offset
  const end = position?.end.offset
  if (typeof start !== 'number' || typeof end !== 'number') return false

  const labelStart = source.lastIndexOf('[', start)
  if (labelStart < 0 || source.slice(labelStart + 1, start).includes(']')) return false
  return /^\s*\]\s*(?:\(|\[)/.test(source.slice(end))
}

function isIndentedCodeBlock(
  source: string,
  position?: { start: { offset?: number } }
): boolean {
  const start = position?.start.offset
  if (typeof start !== 'number') return false
  const lineStart = source.lastIndexOf('\n', Math.max(0, start - 1)) + 1
  return /^(?: {4}|\t)/.test(source.slice(lineStart))
}

function normalizeShellContinuations(text: string): string {
  return text.replace(/\\\\(?=\s*\n)/g, '\\')
}
