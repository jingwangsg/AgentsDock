import { describe, expect, it } from 'vitest'
import type { Session } from '@shared/types'
import { digestTargetSections, isUntouchedNewChat, navigableSessions, orderedActiveSessions, providerSessionId, rankMentionRows, rankSessionsForSearch, sessionMatchesQuery, sessionNameMatchRank } from './sessions'

const session = (id: string, title: string, patch: Partial<Session> = {}): Session => ({
  id,
  title,
  backend: 'codex',
  ...patch
})

describe('untouched new chat detection', () => {
  const placeholder = (): Session => session('placeholder', 'New chat', {
    backend_locked: false,
    latest_event_seq: 1,
    latest_event_type: 'session_created'
  })

  it('recognizes only a pristine direct-create placeholder', () => {
    expect(isUntouchedNewChat(placeholder())).toBe(true)
    expect(isUntouchedNewChat({ ...placeholder(), latest_event_seq: undefined, latest_event_type: undefined })).toBe(true)
    expect(isUntouchedNewChat({ ...placeholder(), title: 'Renamed' })).toBe(false)
    expect(isUntouchedNewChat({ ...placeholder(), latest_event_seq: 2, latest_event_type: 'user_message' })).toBe(false)
    expect(isUntouchedNewChat({ ...placeholder(), pinned: true })).toBe(false)
  })

  it('preserves a first turn before its provider ID has arrived', () => {
    expect(isUntouchedNewChat({ ...placeholder(), backend_locked: true })).toBe(false)
    expect(isUntouchedNewChat({ ...placeholder(), codex_thread_id: 'thread-1' })).toBe(false)
  })
})

describe('chat search ranking', () => {
  it('ranks exact, prefix, word-prefix, and substring title matches ahead of content matches', () => {
    const sessions = [
      session('content', 'Unrelated chat'),
      session('substring', 'Prerenderer audit'),
      session('word-prefix', 'Audit Renderer'),
      session('prefix', 'Renderer follow-up'),
      session('exact', 'Renderer')
    ]
    expect(rankSessionsForSearch(sessions, 'renderer', new Set(['content'])).map(item => item.id))
      .toEqual(['exact', 'prefix', 'word-prefix', 'substring', 'content'])
  })

  it('places transcript matches before incidental metadata matches', () => {
    const sessions = [
      session('metadata', 'Other', { cwd: '/work/renderer' }),
      session('content', 'Another')
    ]
    expect(rankSessionsForSearch(sessions, 'renderer', new Set(['content'])).map(item => item.id))
      .toEqual(['content', 'metadata'])
  })

  it('finds a chat by its immutable AgentsDock session ID', () => {
    const sessions = [session('sess_abc123', 'Renamed chat'), session('sess_other', 'Other')]
    expect(rankSessionsForSearch(sessions, 'sess_abc123', new Set()).map(item => item.id))
      .toEqual(['sess_abc123'])
  })

  it('preserves the original order without a query', () => {
    const sessions = [session('a', 'B'), session('b', 'A')]
    expect(rankSessionsForSearch(sessions, '', new Set())).toBe(sessions)
    expect(sessionNameMatchRank(sessions[0], '')).toBe(0)
  })

  it('searches archived chats by title only', () => {
    const sessions = [
      session('archived-title', 'Renderer archive', { archived: true }),
      session('archived-content', 'Old work', { archived: true, cwd: '/work/renderer' }),
      session('active-content', 'Current work')
    ]
    expect(rankSessionsForSearch(sessions, 'renderer', new Set(['archived-content', 'active-content'])).map(item => item.id))
      .toEqual(['archived-title', 'active-content'])
  })
})

describe('@ picker ranking', () => {
  const rows = [
    { title: 'Launch agent team 负载均衡检查', folder: 'General', server: 'osmo_dev_l40', model: 'opus' },
    { title: 'OSMO 定制功能与负载均衡', folder: 'AgentsDock', server: '', model: 'fable' },
    { title: 'Launch check', folder: 'General', server: '', model: 'sonnet' },
    { title: 'Slack 搜索 OSMO GitLab', folder: 'General', server: '', model: 'gpt' },
    { title: 'Launch nightly check', folder: 'General', server: '', model: 'haiku' }
  ]
  const rank = (query: string) => rankMentionRows(rows, query, row => [row.title, row.folder, row.server], () => [], row => row.model.includes(query))
    .map(row => row.title)

  it('ranks a title match as the sidebar search does, before fuzzy matches', () => {
    expect(rank('launch check')).toEqual(['Launch check', 'Launch nightly check'])
    expect(rank('osmo')[0]).toBe('OSMO 定制功能与负载均衡')
  })

  it('matches every term on its own, in any field and with gaps', () => {
    expect(rank('launch 负载')).toEqual(['Launch agent team 负载均衡检查'])
    expect(rank('l40 负载检查')).toEqual(['Launch agent team 负载均衡检查'])
  })

  it('puts a title match above a server-tag match and keeps other fields last', () => {
    expect(rank('osmo')).toEqual(['OSMO 定制功能与负载均衡', 'Slack 搜索 OSMO GitLab', 'Launch agent team 负载均衡检查'])
    expect(rank('fable')).toEqual(['OSMO 定制功能与负载均衡'])
    expect(rank('zzz')).toEqual([])
    expect(rank('')).toEqual(rows.map(row => row.title))
  })

  it('finds a chat by a part of an id after title matches, and puts the chat a complete id names first', () => {
    const sessionId = '7f3e9c1a-4b2d-4e8a-9c1f-2a3b4c5d6e7f'
    const chats = [
      { title: `Investigate ${sessionId}`, chatId: 'sess_00000000000000a1', sessionId: null },
      { title: 'Planner notes', chatId: 'sess_00000000000000a2', sessionId },
      // A chat on a server older than the session id field.
      { title: 'Build runner', chatId: 'sess_00000000000000a3', sessionId: undefined }
    ]
    const rankChats = (query: string) => rankMentionRows(chats, query, chat => [chat.title], chat => [chat.chatId, chat.sessionId], () => false)
      .map(chat => chat.title)
    // A part of the id: the title that quotes it is a title match and stays above the chat that owns the id.
    expect(rankChats('7F3E9C1A')).toEqual([`Investigate ${sessionId}`, 'Planner notes'])
    // The complete id, in any letter case, names its chat: without the first tier the quoting title would lead.
    expect(rankChats(sessionId.toUpperCase())).toEqual(['Planner notes', `Investigate ${sessionId}`])
    expect(rankChats(' sess_00000000000000a3 ')).toEqual(['Build runner'])
    expect(rankChats('00a')).toEqual(chats.map(chat => chat.title))
  })

  it('reads provider_session_id and matches every backend session id field in sessionMatchesQuery', () => {
    const uuid = '4c841ea8-d82d-4fc3-bff0-4f6f3168602d'
    expect(providerSessionId(session('s1', 'Rust resumed', { provider_session_id: uuid }))).toBe(uuid)
    expect(sessionMatchesQuery(session('s1', 'Rust resumed', { provider_session_id: uuid }), uuid.toUpperCase())).toBe(true)
    expect(sessionMatchesQuery(session('s2', 'Gemini', { backend: 'gemini', gemini_session_id: uuid }), '4c841ea8')).toBe(true)
    expect(sessionMatchesQuery(session('s3', 'Cursor', { backend: 'cursor', cursor_session_id: uuid }), '4f6f3168602d')).toBe(true)
    expect(sessionMatchesQuery(session('s4', 'OpenCode', { backend: 'opencode', opencode_session_id: 'ses_abc123' }), 'ses_abc123')).toBe(true)
  })
})

describe('chat order with nested folders', () => {
  const sessions = [
    session('lab', 'Lab', { folder: 'Lab' }),
    session('old', 'Old', { folder: 'Work/Papers/2026' }),
    session('work', 'Work', { folder: 'Work' }),
    session('papers', 'Papers', { folder: 'Work/Papers' }),
    session('pinned', 'Pinned', { folder: 'Work/Papers', pinned: true })
  ]

  it('follows the sidebar: a folder, then its subfolders', () => {
    expect(orderedActiveSessions(sessions, ['Work', 'Lab']).map(item => item.id)).toEqual(['pinned', 'work', 'papers', 'old', 'lab'])
  })

  it('skips the chats of a collapsed folder and of its subfolders, but not pinned ones', () => {
    expect(navigableSessions(sessions, ['Work', 'Lab'], new Set(['Work/Papers'])).map(item => item.id)).toEqual(['pinned', 'work', 'lab'])
    expect(navigableSessions(sessions, ['Work', 'Lab'], new Set(['Work'])).map(item => item.id)).toEqual(['pinned', 'lab'])
  })
})

describe('digest target sections', () => {
  it('matches sidebar order while excluding archived and source chats', () => {
    const sessions = [
      session('source', 'Source', { pinned: true }),
      session('pinned', 'Pinned target', { pinned: true, folder: 'Research' }),
      session('general', 'General target', { folder: 'General' }),
      session('research', 'Research target', { folder: 'Research' }),
      session('archived', 'Archived target', { folder: 'Research', archived: true })
    ]

    expect(digestTargetSections(sessions, ['Research', 'General'], 'source')).toEqual([
      { id: 'pinned', title: 'Pinned', sessions: [sessions[1]] },
      { id: 'folder:Research', title: 'Research', sessions: [sessions[3]] },
      { id: 'folder:General', title: 'General', sessions: [sessions[2]] }
    ])
  })

  it('filters targets without changing their section order', () => {
    const sessions = [
      session('a', 'Renderer audit', { folder: 'Research' }),
      session('b', 'Training status', { folder: 'Jobs' })
    ]
    expect(digestTargetSections(sessions, ['Jobs', 'Research'], null, 'render').flatMap(section => section.sessions).map(item => item.id))
      .toEqual(['a'])
  })
})
