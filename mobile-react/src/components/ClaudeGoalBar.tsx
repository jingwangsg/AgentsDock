import { useEffect, useState } from 'react'
import { AppState } from 'react-native'
import { useClaudeRuntime } from './ClaudeRuntimeContext'
import { GoalBar, GoalFeedbackLine, goalElapsed } from './GoalBar'

/**
 * The chat's native Claude goal while it is active, as the desktop's summary bar shows it.
 * Claude keeps the goal across stopped turns, so the bar stays until the goal is achieved or cleared.
 */
export function ClaudeGoalBar({ onEdit, onClear }: { onEdit: () => void; onClear: () => void }) {
  const { supported, runtime, mutating } = useClaudeRuntime()
  const goal = runtime?.goal ?? null
  const busy = runtime?.status?.type === 'active'
  const starting = runtime?.goal_starting === true
  const [now, setNow] = useState(() => Date.now())
  const [appActive, setAppActive] = useState(AppState.currentState === 'active')
  useEffect(() => {
    const subscription = AppState.addEventListener('change', state => setAppActive(state === 'active'))
    return () => subscription.remove()
  }, [])
  useEffect(() => {
    if (!appActive || goal?.status !== 'active' || goal.set_at == null || goal.duration_ms != null) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [appActive, goal?.duration_ms, goal?.status, goal?.set_at])
  if (!supported || runtime?.features?.goals !== true) return null
  const active = goal?.status === 'active'
  if (!active && !starting) return null
  const elapsed = active && goal ? goalElapsed(goal.duration_ms ?? (goal.set_at != null ? now - goal.set_at : NaN)) : null
  const metadata = active && goal ? [goal.iterations != null ? `${goal.iterations} iterations` : null, elapsed].filter(Boolean).join(' · ') : null
  return <>
    {active && goal ? <GoalBar testID="claude-goal" label="Claude goal" text={goal.condition} metadata={metadata} busy={busy}
      disabled={mutating} onEdit={onEdit} onClear={onClear} /> : null}
    {starting ? <GoalFeedbackLine testID="claude-goal-status" text="Goal request sent. Waiting for Claude…" /> : null}
  </>
}
