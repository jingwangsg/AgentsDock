import type { AgentFile, Backend, Health } from '../types'

const MAX_QUESTION_CHARS = 8000
export const SIDE_CHAT_MAX_ATTACHMENTS = 20

/** A tool call or interim message of a Codex side answer (Claude side questions have no tools). */
export interface SideChatStep {
  id: string
  kind: 'command' | 'file_change' | 'tool' | 'web_search' | 'message'
  title: string
  status: 'running' | 'completed' | 'failed'
  output?: string
}

export interface SideChatExchange {
  request_id: string
  question: string
  file_ids?: string[]
  files?: AgentFile[]
  status: 'running' | 'completed' | 'cancelled' | 'failed' | 'interrupted'
  answer?: string
  context_note?: string
  error?: string
  steps?: SideChatStep[]
}

/** Server-owned side chat: the desktop shows the same conversation, and it survives restarts. */
export interface SyncedSideChat {
  session_id: string
  side_chat_id: string
  revision: number
  last_request_id: string | null
  exchanges: SideChatExchange[]
}

export interface SideChatRewindInput {
  side_chat_id: string
  to_request_id: string
  expected_revision?: number
}

/** Only the synced side chat is offered; older servers keep their history on the desktop that asked. */
export function sideChatAvailable(health: Health | null, backend: Backend): boolean {
  const capability = health?.capabilities?.side_questions
  // The server lists the backends it can answer for: a backend it adds later needs no change here.
  return capability?.available === true && capability.version === 2
    && capability.native_context === true && capability.sync === true
    && Array.isArray(capability.backends) && capability.backends.includes(backend)
}

export function sideChatRewindAvailable(health: Health | null): boolean {
  const capability = health?.capabilities?.side_questions
  return capability?.available === true && capability.version === 2
    && capability.native_context === true && capability.sync === true
    && capability.rewind === true
}

export function sideChatAttachmentsAvailable(health: Health | null): boolean {
  const capability = health?.capabilities?.side_questions
  return capability?.available === true && capability.version === 2
    && capability.native_context === true && capability.sync === true
    && capability.attachments === true
}

export function sideChatLimit(health: Health | null): number {
  const limit = health?.capabilities?.side_questions?.max_question_chars
  return typeof limit === 'number' && Number.isSafeInteger(limit) && limit > 0 ? Math.min(limit, MAX_QUESTION_CHARS) : MAX_QUESTION_CHARS
}

/** Strip expo-clipboard's `data:image/...;base64,` prefix so the raw base64 can be written to a cache file. */
export function clipboardImageBase64(data: string | null | undefined): { base64: string; extension: 'png' | 'jpg'; mimeType: string } | null {
  if (typeof data !== 'string') return null
  const trimmed = data.trim()
  if (!trimmed) return null
  if (/^data:/i.test(trimmed)) {
    const match = trimmed.match(/^data:(image\/[a-z0-9.+-]+);base64,([\s\S]*)$/i)
    if (!match) return null
    const mime = match[1].toLowerCase()
    const base64 = match[2].trim()
    if (!base64) return null
    const jpeg = mime === 'image/jpeg' || mime === 'image/jpg'
    return { base64, extension: jpeg ? 'jpg' : 'png', mimeType: jpeg ? 'image/jpeg' : 'image/png' }
  }
  return { base64: trimmed, extension: 'png', mimeType: 'image/png' }
}

export type SideChatMessageRole = 'user' | 'assistant'
export type SideChatMessageKey = `${string}:${SideChatMessageRole}`

export interface SideChatMainAttachment {
  markdown: string | null
  filename: string
  files: AgentFile[]
  messageCount: number
}

export function sideChatMessageKey(requestId: string, role: SideChatMessageRole): SideChatMessageKey {
  return `${requestId}:${role}`
}

export function sideChatSelectableMessageKeys(exchanges: readonly SideChatExchange[]): SideChatMessageKey[] {
  const keys: SideChatMessageKey[] = []
  for (const exchange of exchanges) {
    if (exchange.question.trim() || (exchange.files && exchange.files.length > 0)) {
      keys.push(sideChatMessageKey(exchange.request_id, 'user'))
    }
    if (exchange.answer?.trim()) {
      keys.push(sideChatMessageKey(exchange.request_id, 'assistant'))
    }
  }
  return keys
}

function attachmentTimestamp(now: Date): string {
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`
}

export function buildSideChatMainAttachment(
  exchanges: readonly SideChatExchange[],
  selectedKeys: Iterable<string>,
  options: { chatTitle?: string; now?: Date } = {},
): SideChatMainAttachment | null {
  const selected = new Set(selectedKeys)
  const allKeys = sideChatSelectableMessageKeys(exchanges)
  const chosenCount = allKeys.filter(key => selected.has(key)).length
  if (chosenCount === 0) return null

  const blocks: string[] = []
  const carriedFiles: AgentFile[] = []
  const seenFileIds = new Set<string>()
  let hasTextContent = false

  for (const exchange of exchanges) {
    if (selected.has(sideChatMessageKey(exchange.request_id, 'user'))) {
      const text = exchange.question.trim()
      const files = exchange.files ?? []
      if (text || files.length > 0) {
        for (const file of files) {
          if (!seenFileIds.has(file.id)) {
            seenFileIds.add(file.id)
            carriedFiles.push(file)
          }
        }
        const parts: string[] = ['## User']
        if (text) {
          hasTextContent = true
          parts.push(text)
        }
        if (files.length > 0) {
          parts.push(`_Attached files: ${files.map(file => file.filename).join(', ')}_`)
        }
        blocks.push(parts.join('\n\n'))
      }
    }
    if (selected.has(sideChatMessageKey(exchange.request_id, 'assistant'))) {
      const answer = exchange.answer?.trim()
      if (answer) {
        hasTextContent = true
        blocks.push(`## Assistant\n\n${answer}`)
      }
    }
  }

  if (blocks.length === 0) return null
  const isFullChat = chosenCount === allKeys.length
  const stamp = attachmentTimestamp(options.now ?? new Date())
  const filename = isFullChat ? `side-chat-${stamp}.md` : `side-chat-excerpt-${stamp}.md`

  if (!hasTextContent && carriedFiles.length > 0) {
    return { markdown: null, filename, files: carriedFiles, messageCount: chosenCount }
  }

  const title = options.chatTitle?.trim()
  const headerLines = [
    isFullChat ? '# Side chat' : '# Side chat excerpt',
    '',
    ...(title ? [`- Chat: ${title}`] : []),
    `- Messages: ${chosenCount}`,
  ]
  return {
    markdown: `${headerLines.join('\n')}\n\n${blocks.join('\n\n')}\n`,
    filename,
    files: carriedFiles,
    messageCount: chosenCount,
  }
}

export function parseSyncedSideChat(value: unknown, sessionId: string): SyncedSideChat {
  const chat = value as Partial<SyncedSideChat> | null
  if (!chat || chat.session_id !== sessionId || typeof chat.side_chat_id !== 'string'
    || !Number.isSafeInteger(chat.revision) || !Array.isArray(chat.exchanges)) {
    throw new Error('side_question_invalid_response')
  }
  return chat as SyncedSideChat
}

/** The desktop's wording for request failures (`status`) and failed exchanges (`side_question_*` codes). */
export function sideChatErrorMessage(cause: unknown): string {
  const status = cause && typeof cause === 'object' && 'status' in cause ? (cause as { status: unknown }).status : undefined
  const code = typeof status === 'number' ? `side_question_http_${status}` : cause instanceof Error ? cause.message : String(cause)
  if (/side_chat_rewind_failed/.test(code)) return 'Could not rewind this side chat. Try again.'
  if (/side_chat_upload_failed/.test(code)) return 'Could not attach one or more files. Try again.'
  if (/side_chat_attach_main_failed/.test(code)) return 'Could not attach side chat to main chat. Try again.'
  if (/side_question_interrupted/.test(code)) return 'This response was interrupted when the server restarted.'
  if (/side_question_http_(?:404|405|501)/.test(code)) return 'Native Side chat requires an updated AgentsServer and a supported provider.'
  if (/side_question_http_(?:401|403)/.test(code)) return 'This connection is not authorized to ask side questions.'
  if (/side_question_http_409/.test(code)) return 'Native conversation context is not available yet, or another side question is running. Wait for it to finish before asking again.'
  if (/side_question_http_410/.test(code)) return 'This native side conversation has ended. Clear Side chat to start again from the current main conversation.'
  if (/side_question_http_429/.test(code)) return 'The server is already answering the maximum number of side questions. Try again after one finishes.'
  if (/side_question_http_503/.test(code)) return 'The provider could not answer a side question. Check its connection and try again.'
  if (/side_question_http_504|timeout|timed out/i.test(code)) return 'The side question timed out before an answer arrived. Your main task continues.'
  return 'The side question could not be answered. Check the server connection and try again. Your main task continues.'
}

interface SideChatChangedNotification {
  profileId: string
  profileGeneration: number
  sessionId: string
  revision: number
}

type SideChatListener = (notification: SideChatChangedNotification) => void

const listeners = new Set<SideChatListener>()

/** `side_chat_updated` packets only invalidate: an open side chat reads the new revision. */
export function publishSideChatChanged(notification: SideChatChangedNotification): void {
  for (const listener of [...listeners]) listener(notification)
}

export function subscribeSideChatChanged(listener: SideChatListener): () => void {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}
