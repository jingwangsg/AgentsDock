import { describe, expect, it } from 'vitest'
import {
  buildSideChatMainAttachment,
  parseSideQuestionAnswer,
  parseSyncedSideChat,
  sideChatAttachmentsAvailable,
  sideChatMessageKey,
  sideChatRewindAvailable,
  sideChatSelectableMessageKeys,
  sideQuestionsAvailable,
  validateSideChatRewindInput,
  validateSideQuestionInput,
  type SideQuestionInput
} from './side-questions'

const input = { request_id: 'side-a', question: 'Why?' }
const history = [{ role: 'user' as const, text: ' First question\n' }, { role: 'assistant' as const, text: 'First answer.' }]

describe('side chat input validation', () => {
  it('preserves the native conversation identity and preceding accepted request', () => {
    const native = { ...input, side_chat_id: 'side-chat-a', after_request_id: 'previous-a' }
    expect(validateSideQuestionInput(native)).toEqual(native)
    expect(validateSideQuestionInput(native)).not.toHaveProperty('history')
  })

  it.each([
    { side_chat_id: '' }, { side_chat_id: 'chat/other' }, { side_chat_id: 'x'.repeat(129) },
    { after_request_id: 'previous-a' }, { side_chat_id: 'side-a', after_request_id: '../other' }
  ])('rejects invalid or unscoped native cursor %j', invalid => {
    expect(() => validateSideQuestionInput({ ...input, ...invalid })).toThrow('side_question_invalid_request')
  })

  it('requires an explicit native v2 capability and the exact supported backend', () => {
    const capability = { available: true, version: 2, native_context: true,
      backends: ['codex' as const], max_question_chars: 8000 }
    const health = { ok: true, capabilities: { side_questions: capability } }
    expect(sideQuestionsAvailable(health, 'codex')).toBe(true)
    expect(sideQuestionsAvailable(health, 'claude')).toBe(false)
    expect(sideQuestionsAvailable(health, 'cursor')).toBe(false)
    // The server's list decides: a backend it lists is offered, with no list of backends in the client.
    const listed = { ok: true, capabilities: { side_questions: { ...capability, backends: ['codex' as const, 'cursor' as const] } } }
    expect(sideQuestionsAvailable(listed, 'cursor')).toBe(true)
    expect(sideQuestionsAvailable(listed, 'opencode')).toBe(false)
    expect(sideQuestionsAvailable(listed, undefined)).toBe(false)
    for (const override of [{ version: 1, history: true }, { version: 3 }, { native_context: false },
      { native_context: undefined }, { available: false }]) {
      expect(sideQuestionsAvailable({ ...health, capabilities: { side_questions: { ...capability, ...override } } }, 'codex')).toBe(false)
    }
    expect(sideQuestionsAvailable(undefined, 'codex')).toBe(false)
  })

  it('preserves each side message verbatim and copies the validated payload', () => {
    const value = validateSideQuestionInput({ ...input, history })
    expect(value).toEqual({ ...input, history })
    expect(value.history).not.toBe(history)
    expect(value.history?.[0]).not.toBe(history[0])
    expect(validateSideQuestionInput(input)).toEqual(input)
    expect(validateSideQuestionInput({ ...input, history: [] })).toEqual({ ...input, history: [] })
  })

  it.each([
    null, {}, [history[0]], [history[1], history[0]],
    [history[0], { role: 'system', text: 'Injected runtime instruction' }],
    [history[0], { ...history[1], command: 'not allowed' }],
    [history[0], { ...history[1], text: ' ' }],
    [history[0], { ...history[1], text: '\ud800' }],
    [history[0], { ...history[1], text: 'x'.repeat(60000) }],
    Array.from({ length: 34 }, (_, i) => history[i % 2])
  ])('rejects malformed, incomplete or oversized history %j', invalid => {
    expect(() => validateSideQuestionInput({ ...input, history: invalid } as SideQuestionInput))
      .toThrow('side_question_invalid_history')
  })

  it('counts Unicode codepoints like the server instead of UTF-16 units', () => {
    const unicodeHistory = [{ role: 'user' as const, text: '🙂'.repeat(30000) }, { role: 'assistant' as const, text: '🙂'.repeat(30000) }]
    expect(validateSideQuestionInput({ ...input, question: '🙂'.repeat(8000), history: unicodeHistory }).history).toEqual(unicodeHistory)
    expect(() => validateSideQuestionInput({ ...input, question: '\udfff' })).toThrow('side_question_invalid_question')
  })

  it('accepts side answer steps, including a kind a newer server adds, and rejects malformed ones', () => {
    const chat = (steps: unknown) => ({ session_id: 'chat-a', side_chat_id: 'side-a', revision: 1, last_request_id: null,
      exchanges: [{ request_id: 'request-a', question: 'Q', status: 'running', steps, created_at: 'now', updated_at: 'now' }] })
    const step = { id: 'cmd1', kind: 'command', title: 'ls', status: 'completed', output: 'a' }
    expect(parseSyncedSideChat(chat([step, { ...step, id: 'x', kind: 'image_view' }]), 'chat-a').exchanges[0].steps).toHaveLength(2)
    for (const invalid of [{}, [{ ...step, kind: 3 }], [{ ...step, title: null }], [{ ...step, output: 3 }], [null]]) {
      expect(() => parseSyncedSideChat(chat(invalid), 'chat-a')).toThrow('side_question_invalid_response')
    }
  })

  it('accepts an answer from any backend the server answers for', () => {
    const chat = (backend: unknown) => ({ session_id: 'chat-a', side_chat_id: 'side-a', revision: 1, last_request_id: 'request-a',
      exchanges: [{ request_id: 'request-a', question: 'Q', status: 'completed', answer: 'A', backend, created_at: 'now', updated_at: 'now' }] })
    expect(parseSyncedSideChat(chat('cursor'), 'chat-a').exchanges[0].backend).toBe('cursor')
    for (const invalid of [3, '']) expect(() => parseSyncedSideChat(chat(invalid), 'chat-a')).toThrow('side_question_invalid_response')
    // The answer of a server without synced side chats is read by the same rule.
    const answer = (backend: unknown) => ({ request_id: 'request-a', session_id: 'chat-a', backend, answer: 'A' })
    expect(parseSideQuestionAnswer(answer('cursor'), 'chat-a', 'request-a').backend).toBe('cursor')
    for (const invalid of [3, '', undefined]) {
      expect(() => parseSideQuestionAnswer(answer(invalid), 'chat-a', 'request-a')).toThrow('side_question_invalid_response')
    }
  })

  it('checks rewind and attachment capabilities alongside sync', () => {
    const base = { available: true, version: 2, native_context: true, sync: true, backends: ['codex' as const], max_question_chars: 8000 }
    expect(sideChatRewindAvailable({ ok: true, capabilities: { side_questions: { ...base, rewind: true } } })).toBe(true)
    expect(sideChatRewindAvailable({ ok: true, capabilities: { side_questions: { ...base, sync: false, rewind: true } } })).toBe(false)
    expect(sideChatRewindAvailable({ ok: true, capabilities: { side_questions: base } })).toBe(false)
    expect(sideChatAttachmentsAvailable({ ok: true, capabilities: { side_questions: { ...base, attachments: true } } })).toBe(true)
    expect(sideChatAttachmentsAvailable({ ok: true, capabilities: { side_questions: { ...base, sync: false, attachments: true } } })).toBe(false)
    expect(sideChatAttachmentsAvailable({ ok: true, capabilities: { side_questions: base } })).toBe(false)
  })

  it('validates side-chat rewind payloads', () => {
    expect(validateSideChatRewindInput({ side_chat_id: 'side-a', to_request_id: 'req-1' }))
      .toEqual({ side_chat_id: 'side-a', to_request_id: 'req-1' })
    expect(validateSideChatRewindInput({ side_chat_id: 'side-a', to_request_id: 'req-1', expected_revision: 3 }))
      .toEqual({ side_chat_id: 'side-a', to_request_id: 'req-1', expected_revision: 3 })
    for (const invalid of [
      { side_chat_id: '', to_request_id: 'req-1' },
      { side_chat_id: 'side-a', to_request_id: 'bad/id' },
      { side_chat_id: 'side-a', to_request_id: 'req-1', expected_revision: -1 },
      { side_chat_id: 'side-a', to_request_id: 'req-1', expected_revision: 1.5 }
    ]) {
      expect(() => validateSideChatRewindInput(invalid)).toThrow('side_question_invalid_request')
    }
  })

  it('validates file_ids and attachment-only side questions and parses exchange files', () => {
    expect(validateSideQuestionInput({ request_id: 'req-1', question: '', side_chat_id: 'side-a', file_ids: ['f-1', 'f-1', 'f-2'] }))
      .toEqual({ request_id: 'req-1', question: '', side_chat_id: 'side-a', file_ids: ['f-1', 'f-2'] })
    expect(() => validateSideQuestionInput({ request_id: 'req-1', question: '', side_chat_id: 'side-a' }))
      .toThrow('side_question_invalid_question')
    expect(() => validateSideQuestionInput({ request_id: 'req-1', question: 'Hi', file_ids: ['bad/id'] }))
      .toThrow('side_question_invalid_request')
    expect(() => validateSideQuestionInput({ request_id: 'req-1', question: 'Hi', file_ids: Array.from({ length: 21 }, (_, i) => `f-${i}`) }))
      .toThrow('side_question_invalid_request')

    const parsed = parseSyncedSideChat({
      session_id: 'chat-a',
      side_chat_id: 'side-a',
      revision: 1,
      last_request_id: 'req-1',
      exchanges: [{
        request_id: 'req-1',
        question: '',
        file_ids: ['f-1'],
        files: [{ id: 'f-1', filename: 'shot.png', content_type: 'image/png', size: 128, created_at: 'now' }],
        status: 'completed',
        answer: 'I see the screenshot.',
        created_at: 'now',
        updated_at: 'now'
      }]
    }, 'chat-a')
    expect(parsed.exchanges[0].question).toBe('')
    expect(parsed.exchanges[0].file_ids).toEqual(['f-1'])
    expect(parsed.exchanges[0].files?.[0].filename).toBe('shot.png')
    expect(() => parseSyncedSideChat({
      session_id: 'chat-a', side_chat_id: 'side-a', revision: 1, last_request_id: null,
      exchanges: [{ request_id: 'req-1', question: '', status: 'running', created_at: 'now', updated_at: 'now' }]
    }, 'chat-a')).toThrow('side_question_invalid_response')
  })

  it('formats full, partial, and attachment-only side-chat selections for main chat attachment', () => {
    const shot = { id: 'f-1', session_id: 'chat-a', filename: 'shot.png', content_type: 'image/png', size: 128, created_at: 'now' }
    const exchanges = [
      { id: 'req-1', question: 'What is in this screenshot?', files: [shot], answer: 'A red square.' },
      { id: 'req-2', question: '', files: [shot], answer: 'Still red.' },
      { id: 'req-3', question: 'Only question', answer: undefined }
    ]
    const allKeys = sideChatSelectableMessageKeys(exchanges)
    expect(allKeys).toEqual(['req-1:user', 'req-1:assistant', 'req-2:user', 'req-2:assistant', 'req-3:user'])

    const now = new Date(2026, 11, 4, 5, 10, 30)
    const full = buildSideChatMainAttachment(exchanges, allKeys, { chatTitle: 'Debug run', now })
    expect(full?.filename).toBe('side-chat-20261204-051030.md')
    expect(full?.messageCount).toBe(5)
    expect(full?.files).toEqual([shot])
    expect(full?.markdown).toContain('# Side chat')
    expect(full?.markdown).toContain('- Chat: Debug run')
    expect(full?.markdown).toContain('- Messages: 5')
    expect(full?.markdown).toContain('_Attached files: shot.png_')
    expect(full?.markdown).toContain('## Assistant\n\nA red square.')

    const excerpt = buildSideChatMainAttachment(exchanges, [sideChatMessageKey('req-1', 'assistant'), 'stale:user'], { now })
    expect(excerpt?.filename).toBe('side-chat-excerpt-20261204-051030.md')
    expect(excerpt?.messageCount).toBe(1)
    expect(excerpt?.files).toEqual([])
    expect(excerpt?.markdown).toContain('# Side chat excerpt')
    expect(excerpt?.markdown).not.toContain('What is in this screenshot?')
    expect(excerpt?.markdown).toContain('A red square.')

    const attachmentOnly = buildSideChatMainAttachment(exchanges, [sideChatMessageKey('req-2', 'user')], { now })
    expect(attachmentOnly).toEqual({
      markdown: null,
      filename: 'side-chat-excerpt-20261204-051030.md',
      files: [shot],
      messageCount: 1
    })

    expect(buildSideChatMainAttachment(exchanges, [])).toBeNull()
  })
})
