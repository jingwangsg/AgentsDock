import { describe, expect, it } from 'vitest'
import type { Event, Session } from './types'
import { applyGeminiGoalEvent } from './gemini-goal'

describe('applyGeminiGoalEvent', () => {
  const session: Session = { id: 'chat', backend: 'gemini', title: 'Chat', latest_event_seq: 5 }
  const goal = { objective: 'Ship it.', status: 'active' as const, set_at: '2026-11-28T10:00:00Z' }
  const changed: Event = { seq: 6, id: 'e6', session_id: 'chat', type: 'gemini_goal_changed', ts: '2026-11-28T10:00:00Z', goal }

  it('takes the goal a newer event records, also its end', () => {
    expect(applyGeminiGoalEvent(session, changed).gemini_goal).toEqual(goal)
    expect(applyGeminiGoalEvent({ ...session, gemini_goal: goal }, { ...changed, goal: null }).gemini_goal).toBeNull()
  })

  it('leaves the chat as it is for an event its list row already has, another chat, backend or event', () => {
    expect(applyGeminiGoalEvent(session, { ...changed, seq: 5 })).toBe(session)
    expect(applyGeminiGoalEvent(session, { ...changed, session_id: 'other' })).toBe(session)
    expect(applyGeminiGoalEvent({ ...session, backend: 'claude' }, changed).gemini_goal).toBeUndefined()
    expect(applyGeminiGoalEvent(session, { ...changed, type: 'turn_finished' })).toBe(session)
  })
})
