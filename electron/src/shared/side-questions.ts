import type { AgentFile, Backend, Health } from './types'

export const SIDE_QUESTION_MAX_CHARS = 8000
export const SIDE_QUESTION_MAX_ATTACHMENTS = 20
export const SIDE_QUESTION_MAX_HISTORY_ITEMS = 32
export const SIDE_QUESTION_MAX_HISTORY_CHARS = 60000

export interface SideQuestionsCapability {
  available: boolean
  version: number
  backends: Backend[]
  max_question_chars: number
  history?: boolean
  max_history_items?: number
  max_history_chars?: number
  sync?: boolean
  native_context?: boolean
  rewind?: boolean
  attachments?: boolean
}

export interface SideQuestionScope {
  profileId: string
  profileGeneration: number
  serverIdentity?: string | null
}

/** Connection generations authorize new work; a verified server owns its conversation across visits. */
export function sideQuestionOwnerKey(scope: SideQuestionScope): string {
  return JSON.stringify([scope.profileId, scope.serverIdentity || scope.profileGeneration])
}

export interface SideQuestionInput {
  request_id: string
  question: string
  history?: SideQuestionHistoryItem[]
  side_chat_id?: string
  after_request_id?: string
  file_ids?: string[]
}

export interface SideChatRewindInput {
  side_chat_id: string
  to_request_id: string
  expected_revision?: number
}

export interface SideQuestionHistoryItem {
  role: 'user' | 'assistant'
  text: string
}

export interface SideQuestionAnswer {
  request_id: string
  session_id: string
  backend: Backend
  answer: string
  context_note?: string
}

export interface SideQuestionCancellation {
  request_id: string
  status: 'cancelled' | 'not_found'
}

export function sideQuestionsAvailable(health: Health | null | undefined, backend: Backend | undefined): boolean {
  const capability = health?.capabilities?.side_questions
  // The server lists the backends it can answer for: a backend it adds later needs no change here.
  return backend !== undefined
    && capability?.available === true
    && capability.version === 2 && capability.native_context === true
    && Array.isArray(capability.backends)
    && capability.backends.includes(backend)
}

export function sideQuestionLimit(health: Health | null | undefined): number {
  const limit = health?.capabilities?.side_questions?.max_question_chars
  return typeof limit === 'number' && Number.isSafeInteger(limit) && limit > 0
    ? Math.min(limit, SIDE_QUESTION_MAX_CHARS)
    : SIDE_QUESTION_MAX_CHARS
}

function validUnicode(text: string): boolean {
  // A lone surrogate is replaced in transit, changing the request and its
  // receipt identity. Keep frontend and server validation consistent.
  for (const character of text) {
    const code = character.codePointAt(0)!
    if (code >= 0xd800 && code <= 0xdfff) return false
  }
  return true
}

const VALID_ID = /^[a-zA-Z0-9_-]{1,128}$/

export function validateSideQuestionInput(input: SideQuestionInput, limit = SIDE_QUESTION_MAX_CHARS): SideQuestionInput {
  if (!input || typeof input.request_id !== 'string' || !VALID_ID.test(input.request_id)) {
    throw new Error('side_question_invalid_request')
  }
  let fileIds: string[] | undefined
  if (input.file_ids !== undefined) {
    if (!Array.isArray(input.file_ids) || input.file_ids.length > SIDE_QUESTION_MAX_ATTACHMENTS) {
      throw new Error('side_question_invalid_request')
    }
    const seen = new Set<string>()
    const cleaned: string[] = []
    for (const fileId of input.file_ids) {
      if (typeof fileId !== 'string' || !VALID_ID.test(fileId)) throw new Error('side_question_invalid_request')
      if (!seen.has(fileId)) {
        seen.add(fileId)
        cleaned.push(fileId)
      }
    }
    if (cleaned.length > 0) fileIds = cleaned
  }
  if (typeof input.question !== 'string' || !validUnicode(input.question)
    || Array.from(input.question.trim()).length > limit
    || (!input.question.trim() && !fileIds?.length)) {
    throw new Error('side_question_invalid_question')
  }
  const result: SideQuestionInput = { request_id: input.request_id, question: input.question.trim() }
  if (fileIds?.length) result.file_ids = fileIds
  for (const field of ['side_chat_id', 'after_request_id'] as const) {
    const value = input[field]
    if (value !== undefined) {
      if (typeof value !== 'string' || !VALID_ID.test(value)) throw new Error('side_question_invalid_request')
      result[field] = value
    }
  }
  if (result.after_request_id && !result.side_chat_id) throw new Error('side_question_invalid_request')
  if (input.history !== undefined) {
    if (!Array.isArray(input.history) || input.history.length > SIDE_QUESTION_MAX_HISTORY_ITEMS || input.history.length % 2 !== 0) {
      throw new Error('side_question_invalid_history')
    }
    let characters = 0
    result.history = input.history.map((item, index) => {
      if (!item || typeof item !== 'object' || Array.isArray(item)
        || Object.keys(item).some(key => key !== 'role' && key !== 'text')
        || item.role !== (index % 2 === 0 ? 'user' : 'assistant')
        || typeof item.text !== 'string' || !item.text.trim() || !validUnicode(item.text)) {
        throw new Error('side_question_invalid_history')
      }
      characters += Array.from(item.text).length
      if (characters > SIDE_QUESTION_MAX_HISTORY_CHARS) throw new Error('side_question_invalid_history')
      return { role: item.role, text: item.text }
    })
  }
  return result
}

export function validateSideChatRewindInput(input: SideChatRewindInput): SideChatRewindInput {
  if (!input || typeof input.side_chat_id !== 'string' || !VALID_ID.test(input.side_chat_id)
    || typeof input.to_request_id !== 'string' || !VALID_ID.test(input.to_request_id)) {
    throw new Error('side_question_invalid_request')
  }
  const result: SideChatRewindInput = { side_chat_id: input.side_chat_id, to_request_id: input.to_request_id }
  if (input.expected_revision !== undefined) {
    if (typeof input.expected_revision !== 'number' || !Number.isSafeInteger(input.expected_revision) || input.expected_revision < 0) {
      throw new Error('side_question_invalid_request')
    }
    result.expected_revision = input.expected_revision
  }
  return result
}

export function parseSideQuestionAnswer(value: unknown, sessionId: string, requestId: string): SideQuestionAnswer {
  const answer = value as Partial<SideQuestionAnswer> | null
  if (!answer || answer.request_id !== requestId || answer.session_id !== sessionId
    || typeof answer.backend !== 'string' || !answer.backend
    || typeof answer.answer !== 'string' || !answer.answer.trim()
    || (answer.context_note !== undefined && typeof answer.context_note !== 'string')) {
    throw new Error('side_question_invalid_response')
  }
  return answer as SideQuestionAnswer
}

/** A tool call or interim message of a Codex side answer (Claude side questions have no tools). */
export interface SideChatStep {
  id: string
  kind: 'command' | 'file_change' | 'tool' | 'web_search' | 'message'
  title: string
  status: 'running' | 'completed' | 'failed'
  output?: string
}

/** Server-owned side chat. Revisions survive clear and process restarts. */
export interface SyncedSideChat {
  session_id: string
  side_chat_id: string
  revision: number
  last_request_id: string | null
  exchanges: Array<{
    request_id: string
    question: string
    file_ids?: string[]
    files?: AgentFile[]
    status: 'running' | 'completed' | 'cancelled' | 'failed' | 'interrupted'
    answer?: string
    context_note?: string
    backend?: Backend
    error?: string
    steps?: SideChatStep[]
    created_at: string
    updated_at: string
  }>
}

export function sideChatSyncAvailable(health: Health | null | undefined): boolean {
  return health?.capabilities?.side_questions?.sync === true
}

export function sideChatRewindAvailable(health: Health | null | undefined): boolean {
  return sideChatSyncAvailable(health) && health?.capabilities?.side_questions?.rewind === true
}

export function sideChatAttachmentsAvailable(health: Health | null | undefined): boolean {
  return sideChatSyncAvailable(health) && health?.capabilities?.side_questions?.attachments === true
}

export function parseSyncedSideChat(value: unknown, sessionId: string): SyncedSideChat {
  const chat = value as Partial<SyncedSideChat> | null
  const id = (value: unknown): value is string => typeof value === 'string' && VALID_ID.test(value)
  if (!chat || chat.session_id !== sessionId || !id(chat.side_chat_id)
    || !Number.isSafeInteger(chat.revision) || chat.revision! < 0
    || (chat.last_request_id !== null && !id(chat.last_request_id)) || !Array.isArray(chat.exchanges)) {
    throw new Error('side_question_invalid_response')
  }
  const ids = new Set<string>()
  for (const exchange of chat.exchanges) {
    const hasFiles = (Array.isArray(exchange?.file_ids) && exchange.file_ids.length > 0)
      || (Array.isArray(exchange?.files) && exchange.files.length > 0)
    if (!exchange || !id(exchange.request_id) || ids.has(exchange.request_id)
      || typeof exchange.question !== 'string' || (!exchange.question.trim() && !hasFiles)
      || (exchange.file_ids !== undefined && (!Array.isArray(exchange.file_ids) || !exchange.file_ids.every(id)))
      || (exchange.files !== undefined && (!Array.isArray(exchange.files) || !exchange.files.every(file => file
        && typeof file === 'object' && id(file.id) && typeof file.filename === 'string')))
      || !['running', 'completed', 'cancelled', 'failed', 'interrupted'].includes(exchange.status)
      || (exchange.status === 'completed' && (typeof exchange.answer !== 'string' || !exchange.answer.trim()))
      || (exchange.backend !== undefined && (typeof exchange.backend !== 'string' || !exchange.backend))
      || [exchange.answer, exchange.context_note, exchange.error].some(value => value !== undefined && typeof value !== 'string')
      || typeof exchange.created_at !== 'string' || typeof exchange.updated_at !== 'string'
      // A step kind or status added by a newer server still renders (a generic icon) instead of failing the sync.
      || (exchange.steps !== undefined && (!Array.isArray(exchange.steps) || !exchange.steps.every(step => step
        && typeof step.id === 'string' && typeof step.title === 'string' && typeof step.kind === 'string'
        && typeof step.status === 'string' && (step.output === undefined || typeof step.output === 'string'))))) {
      throw new Error('side_question_invalid_response')
    }
    ids.add(exchange.request_id)
  }
  if (chat.exchanges.filter(exchange => exchange.status === 'running').length > 1) throw new Error('side_question_invalid_response')
  return chat as SyncedSideChat
}

export type SideChatMessageRole = 'user' | 'assistant'
export type SideChatMessageKey = `${string}:${SideChatMessageRole}`

export interface SideChatAttachableExchange {
  id: string
  question: string
  answer?: string
  files?: AgentFile[]
}

export interface SideChatMainAttachment {
  markdown: string | null
  filename: string
  files: AgentFile[]
  messageCount: number
}

export function sideChatMessageKey(exchangeId: string, role: SideChatMessageRole): SideChatMessageKey {
  return `${exchangeId}:${role}`
}

export function sideChatSelectableMessageKeys(exchanges: readonly SideChatAttachableExchange[]): SideChatMessageKey[] {
  const keys: SideChatMessageKey[] = []
  for (const exchange of exchanges) {
    if (exchange.question.trim() || (exchange.files && exchange.files.length > 0)) {
      keys.push(sideChatMessageKey(exchange.id, 'user'))
    }
    if (exchange.answer?.trim()) {
      keys.push(sideChatMessageKey(exchange.id, 'assistant'))
    }
  }
  return keys
}

function attachmentTimestamp(now: Date): string {
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`
}

export function buildSideChatMainAttachment(
  exchanges: readonly SideChatAttachableExchange[],
  selectedKeys: Iterable<string>,
  options: { chatTitle?: string; now?: Date } = {}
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
    if (selected.has(sideChatMessageKey(exchange.id, 'user'))) {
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
    if (selected.has(sideChatMessageKey(exchange.id, 'assistant'))) {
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
