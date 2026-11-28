import type { Event, GeminiGoal, Session } from './types'

/**
 * The goal a live gemini_goal_changed event records, for the chat on screen; a chat off screen gets it with its list
 * row. An event older than the row's latest event is already in the row.
 */
export function applyGeminiGoalEvent(session: Session, event: Event): Session {
  if (session.backend !== 'gemini' || event.type !== 'gemini_goal_changed' || event.session_id !== session.id
    || event.seq <= (session.latest_event_seq ?? 0)) return session
  return { ...session, gemini_goal: (event.goal as GeminiGoal | null | undefined) ?? null }
}
