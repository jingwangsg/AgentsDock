import { useEffect, useRef, useState } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { LoaderCircle } from 'lucide-react'
import { t } from '@shared/i18n'
import type { Session } from '@shared/types'
import { useLocale } from '../lib/i18n'
import { errorMessage } from '../lib/provider-runtime'
import { useAppStore } from '../store/app-store'
import { useDocumentVisible } from '../lib/use-document-visible'
import { GoalConditionField, GoalDialogContent, GoalProgress, GoalSummaryBar, goalElapsed } from './GoalDialog'

export function useAntigravityGoalsAvailable(session: Session | null): boolean {
  const goals = useAppStore(state => state.health?.capabilities?.gemini_backend?.goals === true)
  return goals && session?.backend === 'gemini' && !window.agentsDock.sharedChat
    && typeof window.agentsDock.gemini?.setGoal === 'function'
    && typeof window.agentsDock.gemini?.clearGoal === 'function'
}

/** The Antigravity CLI's /goal: the goal bar while it is active, and the dialog that runs `/goal <objective>` or `/goal clear`. */
export function AntigravityGoalControls({ session, running, open, onOpenChange, disabled = false }: {
  session: Session
  running: boolean
  open: boolean
  onOpenChange(open: boolean): void
  disabled?: boolean
}) {
  useLocale()
  const available = useAntigravityGoalsAvailable(session)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const scope = `${activeProfileId}:${profileGeneration}:${session.id}:${session.backend}`
  const scopeRef = useRef(scope)
  scopeRef.current = scope
  const goal = session.gemini_goal ?? null
  const active = goal?.status === 'active'
  const goalKey = goal ? `${goal.status}:${goal.set_at ?? ''}:${goal.objective}` : ''
  const [objective, setObjective] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [mutating, setMutating] = useState(false)
  // A request shows as waiting until the goal changes or the turn that runs its command ends. That turn is the first
  // to start after the request: a turn running before it ends first when Force Send stops it. A queued command the
  // server cannot start leaves the queue without a turn; another queued message removed then also ends the wait.
  const request = useRef<{ goalKey: string; started: boolean } | null>(null)
  const [waiting, setWaiting] = useState(false)
  const visible = useDocumentVisible()
  const [now, setNow] = useState(Date.now)
  const wasOpen = useRef(false)
  const objectiveEdited = useRef(false)
  const blocked = disabled || Boolean(switchingProfileId) || !available
  const endWait = () => {
    request.current = null
    setWaiting(false)
  }

  useEffect(() => {
    setError(null)
    // A request still out when the scope changed no longer resets this when it returns.
    setMutating(false)
    endWait()
    wasOpen.current = false
    objectiveEdited.current = false
  }, [scope])

  useEffect(() => {
    if (open && (!wasOpen.current || !objectiveEdited.current)) {
      setObjective(goal?.objective ?? '')
      setError(null)
    }
    if (!open) objectiveEdited.current = false
    wasOpen.current = open
  }, [goal?.objective, open, scope])

  useEffect(() => {
    if (request.current && request.current.goalKey !== goalKey) endWait()
  }, [goalKey])

  useEffect(() => {
    if (!available) return
    return window.agentsDock.events.on('server:event', payload => {
      const { event } = payload
      if (!request.current || payload.profileId !== activeProfileId || payload.profileGeneration !== profileGeneration
        || event.session_id !== session.id) return
      if (event.type === 'turn_started') request.current.started = true
      else if (request.current.started ? event.type === 'turn_finished' || event.type === 'turn_stopped' : event.type === 'turn_unqueued') endWait()
    })
  }, [activeProfileId, available, profileGeneration, session.id])

  useEffect(() => {
    if (!active || !visible) return
    setNow(Date.now())
    // Presentation-only clock: no polling or store updates.
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [active, visible, goal?.set_at])

  const changeGoal = async (next: string | null) => {
    if (blocked || mutating || request.current) return
    const requestScope = scope
    setError(null)
    setMutating(true)
    // Before the request is sent: its turn can start and end before the answer arrives.
    request.current = { goalKey, started: false }
    setWaiting(true)
    try {
      const result = await (next === null ? window.agentsDock.gemini.clearGoal(session.id) : window.agentsDock.gemini.setGoal(session.id, next))
      if (!result.accepted) throw new Error(t('antigravityGoal.declined'))
    } catch (cause) {
      if (scopeRef.current !== requestScope) return
      endWait()
      setError(errorMessage(cause))
    } finally {
      if (scopeRef.current === requestScope) setMutating(false)
    }
  }
  const trimmedObjective = objective.trim()
  const start = goal?.set_at ? Date.parse(goal.set_at) : NaN
  const elapsed = goal ? goalElapsed((active ? now : goal.ended_at ? Date.parse(goal.ended_at) : NaN) - start) : null
  const clearLabel = running ? t('antigravityGoal.clearAndStop') : t('antigravityGoal.clear')
  const clearHint = running ? t('antigravityGoal.clearAndStopHint') : t('antigravityGoal.clear')

  if (!available) return null
  return <>
    {active && goal && <GoalSummaryBar label={t('antigravityGoal.title')} condition={goal.objective}
      openLabel={t('antigravityGoal.title')} onOpen={() => onOpenChange(true)} metadata={elapsed}
      actions={<button type="button" className="quiet-button" aria-label={clearHint} title={clearHint} disabled={blocked || mutating || waiting} onClick={() => void changeGoal(null)}>{clearLabel}</button>} />}
    {!open && (error || waiting) && <p className={`goal-feedback${error ? ' error' : ''}`} role={error ? 'alert' : 'status'}>{error || t('antigravityGoal.requested')}</p>}
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <GoalDialogContent title={t('antigravityGoal.title')} description={t('antigravityGoal.description')} closeLabel={t('antigravityGoal.close')} busy={mutating}>
        <form onSubmit={event => { event.preventDefault(); if (!waiting && trimmedObjective && objective.length <= 4000) void changeGoal(trimmedObjective) }}>
          {goal && <GoalProgress label={t('antigravityGoal.current')} status={t(`antigravityGoal.status.${goal.status}`)} condition={goal.objective}
            metrics={[{ label: t('antigravityGoal.elapsed'), value: elapsed ?? '—' }]} />}
          <GoalConditionField label={t('antigravityGoal.objective')} placeholder={t('antigravityGoal.placeholder')}
            value={objective} disabled={blocked || mutating} onChange={value => { objectiveEdited.current = true; setObjective(value) }} />
          {error && <p className="goal-feedback error" role="alert">{error}</p>}
          {waiting && <p className="goal-feedback" role="status">{t('antigravityGoal.requested')}</p>}
          {running && <p className="goal-feedback">{t(active ? 'antigravityGoal.busyReplace' : 'antigravityGoal.busyStart')}</p>}
          <footer>
            {active && <button type="button" className="quiet-button" aria-label={clearHint} title={clearHint} disabled={blocked || mutating || waiting} onClick={() => void changeGoal(null)}>{clearLabel}</button>}
            <button type="submit" className="primary-button" disabled={blocked || mutating || waiting || !trimmedObjective || objective.length > 4000}>
              {mutating && <LoaderCircle size={14} className="spin" aria-hidden="true" />}
              {active ? t('antigravityGoal.replace') : t('antigravityGoal.start')}
            </button>
          </footer>
        </form>
      </GoalDialogContent>
    </Dialog.Root>
  </>
}
