import type { AgentFile, Event } from '../types'
import { filesNewestFirst, formatChatDateTime, formatDateTime, hasInjectedProviderAuthority, isImage, messageText, normalizeServerURL } from './format'

function assert(value: unknown, message: string): asserts value {
  if (!value) throw new Error(message)
}

export function runFormatTests(): void {
  assert(normalizeServerURL('100.64.0.10:7850') === 'http://100.64.0.10:7850', 'short server addresses must normalize')
  assert(normalizeServerURL('https://dock.example/api/health/?x=1#status') === 'https://dock.example', 'health URLs must normalize to their server origin')
  // The hub always listens on 7850; a bare Tailscale hostname or IP must
  // resolve to it without the user typing the port. https is left alone.
  assert(normalizeServerURL('nvmac.tail46daa8.ts.net') === 'http://nvmac.tail46daa8.ts.net:7850', 'a bare http hostname must default to the hub port')
  assert(normalizeServerURL('100.81.112.90') === 'http://100.81.112.90:7850', 'a bare IP must default to the hub port')
  assert(normalizeServerURL('https://dock.example') === 'https://dock.example', 'https addresses must not gain a default port')
  // The edit-server form live-normalizes the address on every keystroke, so
  // an empty-host intermediate value (e.g. backspacing "http://127.0.0.1"
  // down to "http://", or pasting over an existing address) must not throw
  // during render - see crash report on editing a saved server's address.
  assert(normalizeServerURL('http://') === 'http://', 'an empty-host URL must not throw while a user is mid-edit')
  assert(normalizeServerURL('https://') === 'https://', 'an empty-host https URL must not throw while a user is mid-edit')
  // A hub proxy path (server/remote_servers.py `/api/remote/{id}`) is the
  // whole address for a remote profile, not just a server origin - it must
  // survive normalization so reconcileHubProfiles saves a reachable URL.
  assert(normalizeServerURL('http://127.0.0.1:7850/api/remote/abc123/') === 'http://127.0.0.1:7850/api/remote/abc123', 'a hub proxy path prefix must be kept, only the trailing slash removed')
  assert(normalizeServerURL('http://127.0.0.1:7850/api/remote/abc123') === 'http://127.0.0.1:7850/api/remote/abc123', 'a hub proxy path prefix without a trailing slash must be unchanged')

  const full = formatDateTime('2026-07-16T19:42:00Z')
  assert(/2026/.test(full), `full timestamp must include a year: ${full}`)
  assert(/Jul|7/.test(full), `full timestamp must include a date: ${full}`)
  assert(/\d/.test(full), `full timestamp must include a time: ${full}`)

  const compact = formatChatDateTime('2026-07-16T19:42:00Z')
  assert(/Jul|7/.test(compact), `chat timestamp must include a date: ${compact}`)
  assert(/\d/.test(compact), `chat timestamp must include a time: ${compact}`)
  assert(formatDateTime('not-a-date') === '', 'invalid full timestamps must be empty')
  assert(formatChatDateTime(null) === '', 'missing chat timestamps must be empty')
  assert(isImage({ id: 'image-1', filename: 'export.AVIF' }), 'AVIF uploads must retain their image preview after upload')
  assert(isImage({ id: 'image-2', filename: 'scan.TIFF?download=1' }), 'query-suffixed TIFF uploads must retain their image preview after upload')
  assert(isImage({ id: 'image-3', filename: 'picker-item', content_type: 'image/heif' }), 'image MIME metadata must enable a preview without a filename extension')
  assert(!isImage({ id: 'file-1', filename: 'report.pdf', content_type: 'application/pdf' }), 'documents must keep the file treatment')

  const file = (id: string, created_at?: string | null, seq?: number | null, event_seq?: number | null): AgentFile => ({ id, filename: `${id}.png`, created_at, seq, event_seq })
  const files = [
    file('middle', '2026-07-23T18:02:00Z', 20),
    file('oldest', '2026-07-23T18:01:00Z', 10),
    file('newest', '2026-07-23T18:03:00Z', 30),
  ]
  const newestFirst = filesNewestFirst(files)
  assert(newestFirst.map(value => value.id).join(',') === 'newest,middle,oldest', 'file viewers must show newest files first')
  assert(files.map(value => value.id).join(',') === 'middle,oldest,newest', 'display ordering must not mutate snapshot state')
  const seqFallback = filesNewestFirst([file('seq-old', null, 40), file('seq-new', null, 41)])
  assert(seqFallback.map(value => value.id).join(',') === 'seq-new,seq-old', 'file viewers must fall back to descending event sequence')
  const serverSeqFallback = filesNewestFirst([file('server-old', null, null, 50), file('server-new', null, null, 51)])
  assert(serverSeqFallback.map(value => value.id).join(',') === 'server-new,server-old', 'server file event_seq metadata must also sort newest first')
  const mixedMetadata = filesNewestFirst([
    file('undated-high-seq', null, 99),
    file('dated-low-seq', '2026-07-23T18:00:00Z', 1),
    file('invalid-date', 'not-a-date', 50),
  ])
  assert(mixedMetadata.map(value => value.id).join(',') === 'dated-low-seq,undated-high-seq,invalid-date', 'valid timestamps must form a stable ordering tier before sequence-only files')
  const equalTimestamp = filesNewestFirst([
    file('equal-old', '2026-07-23T18:00:00Z', null, 60),
    file('equal-new', '2026-07-23T18:00:00Z', null, 61),
  ])
  assert(equalTimestamp.map(value => value.id).join(',') === 'equal-new,equal-old', 'equal timestamps must use server event sequence')
  const stableUnknowns = filesNewestFirst([file('unknown-a'), file('unknown-b')])
  assert(stableUnknowns.map(value => value.id).join(',') === 'unknown-a,unknown-b', 'files without recency metadata must preserve server order')
}

runFormatTests()
{
  const steer: Event = { id: 'steer', seq: 9, session_id: 'chat', type: 'turn_steered', ts: '2026-09-28T00:00:00Z', prompt: 'raw @@server text', display_prompt: 'shown text' }
  assert(messageText(steer) === 'shown text', 'a goal steer is user input and prefers its display prompt')
  assert(messageText({ ...steer, display_prompt: null }) === 'raw @@server text', 'without a display prompt the steer prompt is shown')
  const authority = 'Hello\n\n[AgentsDock provider authority]\nThis authority file is bound to this server, chat, and live run.\nDo not read, print, quote, or expose the authority file.\n[End AgentsDock provider authority]'
  assert(hasInjectedProviderAuthority(authority), 'the generated authority suffix is recognized')
  assert(!hasInjectedProviderAuthority('Hello [AgentsDock provider authority] inline mention'), 'an inline mention is not a generated suffix')
  const timedOutFinished: Event = {
    id: 'evt-timeout-done', seq: 1342, session_id: 'chat', type: 'turn_finished',
    ts: '2026-12-04T14:50:03Z', backend: 'gemini', run_id: 'run-timeout',
    is_error: true, stopped: false, exit_code: 0, result_text: '', message: 'Antigravity CLI timed out.',
  }
  assert(messageText(timedOutFinished) === 'Antigravity CLI timed out.', 'empty result_text on turn_finished must fall back to message')
  assert(messageText({ id: 'space', seq: 10, session_id: 'chat', type: 'assistant_text', ts: '2026-12-04T14:50:03Z', delta: true, text: ' ' }) === ' ', 'single-space delta chunks must be preserved')
  assert(messageText({ ...steer, display_prompt: '' }) === '', 'explicit empty display_prompt must not leak raw prompt')
}
console.log('date and timestamp formatting regressions passed')
