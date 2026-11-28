import { useEffect, useRef, useState } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { LoaderCircle } from 'lucide-react'
import { t } from '@shared/i18n'
import type { CursorGoalInput } from '@shared/types'
import { useLocale } from '../lib/i18n'
import { useAppStore } from '../store/app-store'
import { useCursorRuntime } from './CursorRuntimeContext'
import { GoalConditionField, GoalDialogContent, GoalProgress, GoalSummaryBar } from './GoalDialog'

export function useCursorGoalsAvailable(): boolean {
  const { supported, runtime } = useCursorRuntime()
  return supported && !window.agentsDock.sharedChat && runtime?.features?.goals === true
    && typeof window.agentsDock.cursor?.setGoal === 'function'
    && typeof window.agentsDock.cursor?.clearGoal === 'function'
}

export function CursorGoalControls({ open, onOpenChange, disabled = false }: {
  open: boolean
  onOpenChange(open: boolean): void
  disabled?: boolean
}) {
  useLocale()
  const { runtime, session, mutating, runtimeError, setGoal, clearGoal } = useCursorRuntime()
  const available = useCursorGoalsAvailable()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const scope = `${activeProfileId}:${profileGeneration}:${session?.id}`
  const scopeRef = useRef(scope)
  scopeRef.current = scope
  const goal = runtime?.goal ?? null
  const active = goal?.status === 'active'
  const paused = goal?.status === 'paused'
  const hasOpenGoal = active || paused
  const busy = runtime?.status?.type === 'active'
  const liveRunning = active && busy
  const [objective, setObjective] = useState('')
  const [error, setError] = useState<string | null>(null)
  const errorAction = useRef<'set' | 'clear' | null>(null)
  const [clearRequested, setClearRequested] = useState(false)
  const [now, setNow] = useState(Date.now)
  const wasOpen = useRef(false)
  const objectiveEdited = useRef(false)
  const blocked = disabled || Boolean(switchingProfileId) || !available

  useEffect(() => {
    const show = (event: Event) => {
      const detail = (event as CustomEvent<{ sessionId?: string }>).detail
      if (detail?.sessionId === session?.id) onOpenChange(true)
    }
    window.addEventListener('agentsdock:open-cursor-goal', show)
    return () => window.removeEventListener('agentsdock:open-cursor-goal', show)
  }, [session?.id, onOpenChange])

  useEffect(() => {
    scopeRef.current = scope
    setError(null)
    errorAction.current = null
    setClearRequested(false)
    wasOpen.current = false
    objectiveEdited.current = false
    return () => { scopeRef.current = '' }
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
    if (!hasOpenGoal) setClearRequested(false)
  }, [hasOpenGoal])

  useEffect(() => {
    if (!hasOpenGoal && errorAction.current === 'clear') {
      setError(null)
      errorAction.current = null
    }
  }, [hasOpenGoal])

  useEffect(() => {
    // Cursor's headless interrupt leaves GoalState.status == active while
    // stopped. Only tick the elapsed clock while Cursor is actively running.
    if (!liveRunning) return
    setNow(Date.now())
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [liveRunning, goal?.last_accrued_at_ms])

  const changeGoal = async (next: CursorGoalInput | null) => {
    if (blocked || mutating) return
    const requestScope = scope
    setError(null)
    errorAction.current = null
    try {
      const snapshot = await (next === null ? clearGoal() : setGoal(next))
      if (scopeRef.current !== requestScope || !snapshot) return
      const stillOpen = snapshot.goal?.status === 'active' || snapshot.goal?.status === 'paused'
      setClearRequested(next === null && (stillOpen || snapshot.goal_clearing === true))
    } catch (cause) {
      if (scopeRef.current !== requestScope) return
      errorAction.current = next === null ? 'clear' : 'set'
      setError((cause instanceof Error ? cause.message : String(cause))
        .replace(/^Error invoking remote method '[^']+':\s*/i, '').replace(/^Error:\s*/i, '').trim())
    }
  }

  const trimmedObjective = objective.trim()
  const accruedMs = liveRunning && goal?.last_accrued_at_ms != null
    ? Math.max(0, now - goal.last_accrued_at_ms)
    : 0
  const elapsedMs = goal
    ? (goal.active_duration_ms != null
      ? goal.active_duration_ms + accruedMs
      : (liveRunning && goal.last_accrued_at_ms != null ? accruedMs : NaN))
    : NaN
  const elapsed = goal ? goalElapsed(elapsedMs) : null
  const starting = runtime?.goal_starting === true
  const clearing = runtime?.goal_clearing === true || clearRequested
  const waiting = starting || clearing
  const clearLabel = busy ? t('cursorGoal.clearAndStop') : t('cursorGoal.clear')
  const clearHint = busy ? t('cursorGoal.clearAndStopHint') : t('cursorGoal.clear')
  const statusLabel = goal
    ? (goal.status === 'active' && !busy
      ? t('cursorGoal.status.stopped')
      : t(`cursorGoal.status.${goal.status}`))
    : ''
  const summaryMetadata = [
    active && !busy ? t('cursorGoal.stoppedBadge') : null,
    paused ? t('cursorGoal.pausedBadge') : null,
    goal?.continuation_count != null && goal.continuation_count > 0
      ? t('cursorGoal.continuationCount', { count: String(goal.continuation_count) })
      : null,
    elapsed
  ].filter(Boolean).join(' · ')
  const progressMetrics = goal ? [
    { label: t('cursorGoal.elapsed'), value: elapsed ?? '—' },
    { label: t('cursorGoal.continuations'), value: goal.continuation_count ?? 0 },
    ...(goal.context_tokens_added != null && goal.context_tokens_added > 0
      ? [{ label: t('cursorGoal.contextTokens'), value: goal.context_tokens_added.toLocaleString() }]
      : [])
  ] : []

  if (session?.backend !== 'cursor' || window.agentsDock.sharedChat) return null
  return <>
    {hasOpenGoal && goal && <GoalSummaryBar
      label={t('cursorGoal.title')}
      condition={goal.objective}
      openLabel={t('cursorGoal.title')}
      onOpen={() => onOpenChange(true)}
      metadata={summaryMetadata}
      actions={<>
        {active && !busy && <button
          type="button"
          className="quiet-button"
          disabled={blocked || mutating || waiting}
          onClick={() => void changeGoal({ action: 'continue' })}
        >{t('cursorGoal.continue')}</button>}
        {paused && !busy && <button
          type="button"
          className="quiet-button"
          disabled={blocked || mutating || waiting}
          onClick={() => void changeGoal({ action: 'resume' })}
        >{t('cursorGoal.resume')}</button>}
        <button
          type="button"
          className="quiet-button"
          aria-label={clearHint}
          title={clearHint}
          disabled={blocked || mutating || clearing}
          onClick={() => void changeGoal(null)}
        >{clearLabel}</button>
      </>}
    />}
    {!open && (error || waiting) && (
      <p className={`goal-feedback${error ? ' error' : ''}`} role={error ? 'alert' : 'status'}>
        {error || t(clearing ? 'cursorGoal.clearing' : 'cursorGoal.requested')}
      </p>
    )}
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <GoalDialogContent
        title={t('cursorGoal.title')}
        description={t('cursorGoal.description')}
        closeLabel={t('cursorGoal.close')}
        busy={mutating}
      >
        <form onSubmit={event => {
          event.preventDefault()
          if (trimmedObjective && objective.length <= 4000) {
            void changeGoal({ objective: trimmedObjective, action: 'start' })
          }
        }}>
          {!available && (
            <p className="goal-feedback" role="status">
              {t(runtime ? 'cursorGoal.unavailable' : 'cursorGoal.loading')}
            </p>
          )}
          {goal && (
            <GoalProgress
              label={t('cursorGoal.current')}
              status={statusLabel}
              condition={goal.objective}
              metrics={progressMetrics}
            />
          )}
          <GoalConditionField
            label={t('cursorGoal.condition')}
            placeholder={t('cursorGoal.placeholder')}
            value={objective}
            disabled={blocked || mutating}
            onChange={value => { objectiveEdited.current = true; setObjective(value) }}
          />
          {(error || runtimeError) && (
            <p className="goal-feedback error" role="alert">{error || runtimeError}</p>
          )}
          {waiting && (
            <p className="goal-feedback" role="status">
              {t(clearing ? 'cursorGoal.clearing' : 'cursorGoal.requested')}
            </p>
          )}
          {busy && (
            <p className="goal-feedback">
              {t(hasOpenGoal ? 'cursorGoal.busyReplace' : 'cursorGoal.busyStart')}
            </p>
          )}
          {active && !busy && !waiting && (
            <p className="goal-feedback">{t('cursorGoal.stoppedHint')}</p>
          )}
          <footer>
            {active && !busy && (
              <button
                type="button"
                className="quiet-button"
                disabled={blocked || mutating || waiting}
                onClick={() => void changeGoal({ action: 'continue' })}
              >{t('cursorGoal.continue')}</button>
            )}
            {paused && !busy && (
              <button
                type="button"
                className="quiet-button"
                disabled={blocked || mutating || waiting}
                onClick={() => void changeGoal({ action: 'resume' })}
              >{t('cursorGoal.resume')}</button>
            )}
            {hasOpenGoal && (
              <button
                type="button"
                className="quiet-button"
                aria-label={clearHint}
                title={clearHint}
                disabled={blocked || mutating || clearing}
                onClick={() => void changeGoal(null)}
              >{clearLabel}</button>
            )}
            <button
              type="submit"
              className="primary-button"
              disabled={blocked || mutating || starting || !trimmedObjective || objective.length > 4000}
            >
              {mutating && <LoaderCircle size={14} className="spin" aria-hidden="true" />}
              {hasOpenGoal ? t('cursorGoal.replace') : t('cursorGoal.start')}
            </button>
          </footer>
        </form>
      </GoalDialogContent>
    </Dialog.Root>
  </>
}

function goalElapsed(durationMs: number): string | null {
  if (!Number.isFinite(durationMs)) return null
  const seconds = Math.max(0, Math.floor(durationMs / 1000))
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor(seconds % 3600 / 60)
  return `${hours ? `${hours}:` : ''}${String(minutes).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`
}
