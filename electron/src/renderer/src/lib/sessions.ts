import { folderIsWithin, sidebarFolders } from '@shared/folders'
import { fuzzyScore } from '@shared/fuzzy'
import type { Session } from '@shared/types'

// In shared/ because main sends this list to a server that has no shared folder order yet.
export { sidebarFolders }

/**
 * Cheap preflight for a possible direct-create placeholder. Callers must also
 * prove its direct-create marker and one-event timeline before removing it.
 * `backend_locked` is the authoritative first-turn fence even while a
 * provider has not returned its own session ID yet.
 */
export function isUntouchedNewChat(session: Session): boolean {
  const latestEventSequence = session.latest_event_seq ?? 0
  return session.title === 'New chat'
    && session.backend_locked === false
    && !session.session_id
    && !session.claude_session_id
    && !session.codex_thread_id
    && !session.gemini_session_id
    && !session.cursor_session_id
    && !session.parent_id
    && !session.pinned
    && !session.archived
    && !session.codex_goal
    && (session.pending_interaction_count ?? 0) === 0
    && !session.needs_user_action
    && (session.codex_pending_interaction_count ?? 0) === 0
    && !session.codex_needs_user_action
    && (session.claude_pending_interaction_count ?? 0) === 0
    && !session.claude_needs_user_action
    && !session.manual_unread
    && !session.emergency_alert
    && (session.unacknowledged_emergency_count ?? 0) === 0
    && latestEventSequence <= 1
    && (!session.latest_event_type || session.latest_event_type === 'session_created')
    && (session.latest_agent_event_seq ?? 0) === 0
}

/**
 * The provider's session id, as the chat header shows it. The chat list omits it until the chat is opened.
 * Same as providerSessionId in mobile-react/src/lib/session-order.ts, which has no OpenCode field; change both.
 */
export function providerSessionId(session: Session): string | null | undefined {
  return session.session_id || session.provider_session_id || session.codex_thread_id || session.claude_session_id || session.gemini_session_id || session.cursor_session_id || session.opencode_session_id
}

export function sessionMatchesQuery(session: Session, query: string): boolean {
  const needle = query.trim().toLocaleLowerCase()
  if (!needle) return true
  return [
    session.id,
    session.title,
    session.folder,
    session.backend,
    session.model,
    session.effort,
    session.cwd,
    session.session_id,
    session.provider_session_id,
    session.claude_session_id,
    session.codex_thread_id,
    session.gemini_session_id,
    session.cursor_session_id,
    session.opencode_session_id
  ].filter(Boolean).join(' ').toLocaleLowerCase().includes(needle)
}

export function sessionNameMatchRank(session: Pick<Session, 'title'>, query: string): number | null {
  const needle = query.trim().replace(/\s+/g, ' ').toLocaleLowerCase()
  if (!needle) return 0
  const title = session.title.trim().replace(/\s+/g, ' ').toLocaleLowerCase()
  if (title === needle) return 0
  if (title.startsWith(needle)) return 1
  if (title.split(/[^\p{L}\p{N}]+/u).some(word => word.startsWith(needle))) return 2
  if (title.includes(needle)) return 3
  return null
}

export function rankSessionsForSearch(sessions: Session[], query: string, historySessionIds: Set<string>): Session[] {
  const clean = query.trim()
  if (!clean) return sessions
  return sessions
    .map((session, index) => {
      const nameRank = sessionNameMatchRank(session, clean)
      const rank = nameRank ?? (session.archived
        ? Number.POSITIVE_INFINITY
        : historySessionIds.has(session.id) ? 10
          : sessionMatchesQuery(session, clean) ? 20
            : Number.POSITIVE_INFINITY)
      return { session, index, rank }
    })
    .filter(result => Number.isFinite(result.rank))
    .sort((a, b) => a.rank - b.rank || a.index - b.index)
    .map(result => result.session)
}

/**
 * Ranks @ picker rows. A row comes first when the whole trimmed query equals
 * one of its `ids`: a complete id names one chat, and a title that quotes it
 * would otherwise rank above. Then a title match, ranked as the sidebar search
 * ranks it; then rows where every space-separated term matches the title or
 * another field as characters in order (best `fuzzyScore` first, a title match
 * counting double); then rows with one of `ids` containing the query, and rows
 * `otherMatch` accepts. `ids` match in any letter case. Ties keep the given order.
 */
export function rankMentionRows<T>(
  rows: readonly T[],
  query: string,
  fields: (row: T) => readonly [title: string, ...others: Array<string | null | undefined>],
  ids: (row: T) => ReadonlyArray<string | null | undefined>,
  otherMatch: (row: T) => boolean
): T[] {
  const terms = query.trim().split(/\s+/).filter(Boolean)
  if (!terms.length) return [...rows]
  const needle = query.trim().toLocaleLowerCase()
  const ranked: Array<{ row: T; index: number; tier: number; score: number }> = []
  rows.forEach((row, index) => {
    const rowIds = ids(row).map(id => id?.toLocaleLowerCase())
    if (rowIds.includes(needle)) {
      ranked.push({ row, index, tier: -1, score: 0 })
      return
    }
    const [title, ...others] = fields(row)
    const nameRank = sessionNameMatchRank({ title }, query)
    if (nameRank !== null) {
      ranked.push({ row, index, tier: 0, score: -nameRank })
      return
    }
    const termScores = terms.map(term => Math.max(
      2 * (fuzzyScore(term, title)?.score ?? Number.NEGATIVE_INFINITY),
      ...others.map(text => (text ? fuzzyScore(term, text)?.score : undefined) ?? Number.NEGATIVE_INFINITY)
    ))
    if (termScores.every(Number.isFinite)) ranked.push({ row, index, tier: 1, score: termScores.reduce((sum, score) => sum + score, 0) })
    else if (rowIds.some(id => id?.includes(needle)) || otherMatch(row)) ranked.push({ row, index, tier: 2, score: 0 })
  })
  return ranked.sort((a, b) => a.tier - b.tier || b.score - a.score || a.index - b.index).map(entry => entry.row)
}

export function orderedActiveSessions(sessions: Session[], folderOrder: string[]): Session[] {
  const pinned = sessions.filter(session => session.pinned && !session.archived)
  const regular = sessions.filter(session => !session.pinned && !session.archived)
  return [...pinned, ...sidebarFolders(sessions, folderOrder).flatMap(folder => regular.filter(session => (session.folder?.trim() || 'General') === folder))]
}

export interface DigestTargetSection {
  id: string
  title: string
  sessions: Session[]
}

export function digestTargetSections(
  sessions: Session[],
  folderOrder: string[],
  sourceSessionId: string | null,
  query = ''
): DigestTargetSection[] {
  const needle = query.trim().toLocaleLowerCase()
  const targets = orderedActiveSessions(sessions, folderOrder).filter(session => {
    if (session.id === sourceSessionId) return false
    if (!needle) return true
    return `${session.title} ${session.folder || 'General'} ${session.backend}`.toLocaleLowerCase().includes(needle)
  })
  const sections: DigestTargetSection[] = []
  const pinned = targets.filter(session => session.pinned)
  if (pinned.length) sections.push({ id: 'pinned', title: 'Pinned', sessions: pinned })

  const regular = targets.filter(session => !session.pinned)
  const folders = [...new Set(regular.map(session => session.folder?.trim() || 'General'))]
  for (const folder of folders) {
    const folderSessions = regular.filter(session => (session.folder?.trim() || 'General') === folder)
    if (folderSessions.length) sections.push({ id: `folder:${folder}`, title: folder, sessions: folderSessions })
  }
  return sections
}

export function navigableSessions(sessions: Session[], folderOrder: string[], collapsedFolders: Set<string>): Session[] {
  // A collapsed folder shows none of its chats or of its subfolders' chats.
  return orderedActiveSessions(sessions, folderOrder).filter(session => session.pinned || ![...collapsedFolders].some(collapsed => folderIsWithin(session.folder?.trim() || 'General', collapsed)))
}
