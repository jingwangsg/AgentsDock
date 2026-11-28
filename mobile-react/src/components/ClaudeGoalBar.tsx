import { useEffect, useState } from 'react'
import { useClaudeRuntime } from './ClaudeRuntimeContext'
import { GoalBar, goalElapsed } from './GoalBar'

/**
 * The chat's native Claude goal while it is active, as the desktop's summary bar shows it.
 * Claude keeps the goal across stopped turns, so the bar stays until the goal is achieved or cleared.
 */
export function ClaudeGoalBar({ onEdit, onClear }: { onEdit: () => void; onClear: () => void }) {
  const { supported, runtime, mutating } = useClaudeRuntime()
  const goal = runtime?.goal ?? null
  const busy = runtime?.status?.type === 'active'
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (goal?.status !== 'active' || goal.set_at == null) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [goal?.status, goal?.set_at])
  if (!supported || runtime?.features?.goals !== true || goal?.status !== 'active') return null
  const elapsed = goalElapsed(goal.duration_ms ?? (goal.set_at != null ? now - goal.set_at : NaN))
  const metadata = [goal.iterations != null ? `${goal.iterations} iterations` : null, elapsed].filter(Boolean).join(' · ')
  return <GoalBar testID="claude-goal" label="Claude goal" text={goal.condition} metadata={metadata} busy={busy}
    disabled={mutating} onEdit={onEdit} onClear={onClear} />
}
