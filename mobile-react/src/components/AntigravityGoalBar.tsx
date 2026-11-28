import { useEffect, useState } from 'react'
import { useAppStore } from '../store/useAppStore'
import { GoalBar, goalElapsed } from './GoalBar'

/**
 * The Antigravity CLI's /goal while it is active, as the desktop's goal bar shows it.
 * The CLI keeps the goal across stopped turns, so the bar stays until the goal is achieved or cleared.
 */
export function AntigravityGoalBar({ sessionId, onEdit, onClear }: { sessionId: string; onEdit: () => void; onClear: () => Promise<void> }) {
  const available = useAppStore(state => state.health?.capabilities?.gemini_backend?.goals === true)
  const goal = useAppStore(state => state.sessions.find(session => session.id === sessionId)?.gemini_goal ?? null)
  const busy = useAppStore(state => state.activeSessionIds.has(sessionId))
  const [clearing, setClearing] = useState(false)
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (goal?.status !== 'active' || !goal.set_at) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [goal?.status, goal?.set_at])
  if (!available || goal?.status !== 'active') return null
  return <GoalBar testID="antigravity-goal" label="Antigravity goal" text={goal.objective}
    metadata={goal.set_at ? goalElapsed(now - Date.parse(goal.set_at)) : null} busy={busy} disabled={clearing} onEdit={onEdit}
    onClear={() => {
      setClearing(true)
      void onClear().finally(() => setClearing(false))
    }} />
}
