import { ServerError } from '../api/AgentServerClient'
import type { Health } from '../types'
import {
  buildSideChatMainAttachment,
  clipboardImageBase64,
  parseSyncedSideChat,
  sideChatAttachmentsAvailable,
  sideChatAvailable,
  sideChatErrorMessage,
  sideChatLimit,
  sideChatMessageKey,
  sideChatRewindAvailable,
  sideChatSelectableMessageKeys,
} from './side-chat'

function assert(value: unknown, message: string): asserts value {
  if (!value) throw new Error(message)
}

const capability = { available: true, version: 2, native_context: true, sync: true, backends: ['codex', 'claude'], max_question_chars: 4000 }
const health = (sideQuestions: object) => ({ ok: true, capabilities: { side_questions: sideQuestions } }) as unknown as Health

assert(sideChatAvailable(health(capability), 'codex') && sideChatAvailable(health(capability), 'claude'), 'Codex and Claude chats get side chat')
assert(!sideChatAvailable(health(capability), 'cursor'), 'a backend the server does not list gets none')
assert(sideChatAvailable(health({ ...capability, backends: ['codex', 'claude', 'cursor'] }), 'cursor'), 'a backend the server lists gets side chat')
assert(!sideChatAvailable(health({ ...capability, sync: false }), 'codex'), 'a server without synced side chat does not')
assert(!sideChatAvailable(null, 'codex'), 'no health, no side chat')
assert(sideChatLimit(health(capability)) === 4000 && sideChatLimit(null) === 8000, 'the server limit applies, capped at 8000')

assert(!sideChatRewindAvailable(health(capability)), 'rewind requires explicit capability')
assert(sideChatRewindAvailable(health({ ...capability, rewind: true })), 'rewind enabled when advertised with sync')
assert(!sideChatRewindAvailable(health({ ...capability, sync: false, rewind: true })), 'rewind requires sync')
assert(!sideChatAttachmentsAvailable(health(capability)), 'attachments require explicit capability')
assert(sideChatAttachmentsAvailable(health({ ...capability, attachments: true })), 'attachments enabled when advertised with sync')
assert(!sideChatAttachmentsAvailable(health({ ...capability, sync: false, attachments: true })), 'attachments require sync')

const pastedPng = clipboardImageBase64('data:image/png;base64,iVBORw0KGgo=')
assert(pastedPng?.base64 === 'iVBORw0KGgo=' && pastedPng.extension === 'png' && pastedPng.mimeType === 'image/png', 'strips png data URI prefix')
const pastedJpg = clipboardImageBase64('data:image/jpeg;base64,/9j/4AAQ')
assert(pastedJpg?.base64 === '/9j/4AAQ' && pastedJpg.extension === 'jpg' && pastedJpg.mimeType === 'image/jpeg', 'strips jpeg data URI prefix')
const pastedRaw = clipboardImageBase64('AQIDBA==')
assert(pastedRaw?.base64 === 'AQIDBA==' && pastedRaw.extension === 'png', 'accepts raw base64 payload')
assert(clipboardImageBase64('') === null && clipboardImageBase64('data:image/png;base64, ') === null && clipboardImageBase64(null) === null, 'rejects empty clipboard image data')

const chat = {
  session_id: 'chat',
  side_chat_id: 'side',
  revision: 3,
  last_request_id: 'req-1',
  exchanges: [{
    request_id: 'req-1',
    question: '',
    file_ids: ['f-1'],
    files: [{ id: 'f-1', filename: 'shot.png', content_type: 'image/png', size: 128, created_at: 'now' }],
    status: 'completed' as const,
    answer: 'Looks good.',
  }],
}
const parsed = parseSyncedSideChat(chat, 'chat')
assert(parsed === chat && parsed.exchanges[0].file_ids?.[0] === 'f-1' && parsed.exchanges[0].files?.[0].filename === 'shot.png', 'a snapshot with attachments for this chat is accepted')
let rejected = false
try { parseSyncedSideChat(chat, 'other') } catch { rejected = true }
assert(rejected, "another chat's snapshot is rejected")

// Request failures carry an HTTP status; failed exchanges carry the server's code.
assert(/maximum number of side questions/.test(sideChatErrorMessage(new ServerError(429, 'busy'))), 'a 429 reads as busy')
assert(/not authorized/.test(sideChatErrorMessage(new ServerError(403, 'forbidden'))), 'a 403 reads as unauthorized')
assert(/interrupted when the server restarted/.test(sideChatErrorMessage('side_question_interrupted')), 'an interrupted exchange says so')
assert(/timed out/.test(sideChatErrorMessage('side_question_http_504')), 'a 504 exchange reads as a timeout')
assert(/rewind/.test(sideChatErrorMessage('side_chat_rewind_failed')), 'rewind failure uses dedicated wording')
assert(/attach/.test(sideChatErrorMessage('side_chat_upload_failed')), 'upload failure uses dedicated wording')
assert(/attach/.test(sideChatErrorMessage('side_chat_attach_main_failed')), 'attach-to-main failure uses dedicated wording')
assert(/could not be answered/.test(sideChatErrorMessage('side_question_failed')), 'anything else is the generic failure')

const shotFile = { id: 'f-1', filename: 'shot.png', content_type: 'image/png', size: 128, created_at: 'now' }
const sampleExchanges = [
  { request_id: 'r1', question: 'Check this?', files: [shotFile], status: 'completed' as const, answer: 'Looks green.' },
  { request_id: 'r2', question: '', files: [shotFile], status: 'completed' as const, answer: 'Still green.' },
]
const keys = sideChatSelectableMessageKeys(sampleExchanges)
assert(keys.join(',') === 'r1:user,r1:assistant,r2:user,r2:assistant', 'collects selectable user and assistant keys')
const fullPayload = buildSideChatMainAttachment(sampleExchanges, keys, { chatTitle: 'Mobile', now: new Date(2026, 11, 4, 5, 10, 30) })
assert(
  fullPayload !== null
  && fullPayload.filename === 'side-chat-20261204-051030.md'
  && fullPayload.files.length === 1
  && fullPayload.markdown?.includes('# Side chat') === true
  && fullPayload.markdown?.includes('Looks green.') === true,
  'builds full side chat markdown attachment with deduplicated files',
)
const partialPayload = buildSideChatMainAttachment(sampleExchanges, [sideChatMessageKey('r1', 'assistant')])
assert(
  partialPayload !== null
  && partialPayload.filename.startsWith('side-chat-excerpt-')
  && partialPayload.files.length === 0
  && partialPayload.markdown?.includes('Looks green.') === true
  && !partialPayload.markdown?.includes('Check this?'),
  'builds partial excerpt without unselected user prompts or files',
)
const attachmentOnlyPayload = buildSideChatMainAttachment(sampleExchanges, [sideChatMessageKey('r2', 'user')])
assert(
  attachmentOnlyPayload !== null
  && attachmentOnlyPayload.markdown === null
  && attachmentOnlyPayload.files.length === 1
  && attachmentOnlyPayload.files[0].id === 'f-1',
  'carries attachment-only user message directly without empty markdown',
)
console.log('side chat regressions passed')
