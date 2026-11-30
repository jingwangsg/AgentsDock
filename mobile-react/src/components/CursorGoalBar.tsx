import { useEffect, useRef, useState } from 'react'
import { AppState, View } from 'react-native'
import { Goal, Play, RotateCcw, Trash2 } from 'lucide-react-native'
import { Alert } from '../lib/alert'
import {
  cursorGoalContinuationLabel,
  cursorGoalElapsedMs,
  cursorGoalStatusLabel,
} from '../lib/cursor-controls'
import { errorMessage } from '../lib/format'
import { usePalette } from '../theme'
import type { CursorGoalInput } from '../types'
import { Text, TextInput } from './AppText'
import { useCursorRuntime } from './CursorRuntimeContext'
import {
  GoalBar,
  GoalFeedbackLine,
  GoalProgressCard,
  GoalSheetAction,
  GoalSheetModal,
  goalElapsed,
  goalSheetStyles,
} from './GoalBar'

const MAX_OBJECTIVE_CHARS = 4_000

/**
 * The chat's native Cursor goal while it is active or paused, mirroring desktop
 * CursorGoalControls. Elapsed time ticks only while Cursor is actively running.
 */
export function CursorGoalBar({ onEdit }: { onEdit: () => void }) {
  const colors = usePalette()
  const { supported, runtime, mutating, scopeKey, setGoal, clearGoal } = useCursorRuntime()
  const goal = runtime?.goal ?? null
  const active = goal?.status === 'active'
  const paused = goal?.status === 'paused'
  const hasOpenGoal = active || paused
  const busy = runtime?.status?.type === 'active'
  const liveRunning = active && busy
  const starting = runtime?.goal_starting === true
  const clearing = runtime?.goal_clearing === true
  const waiting = starting || clearing
  const [error, setError] = useState<string | null>(null)
  const errorAction = useRef<'set' | 'clear' | null>(null)
  const [now, setNow] = useState(() => Date.now())
  const [appActive, setAppActive] = useState(AppState.currentState === 'active')
  const scopeRef = useRef(scopeKey)
  scopeRef.current = scopeKey

  useEffect(() => {
    setError(null)
    errorAction.current = null
  }, [scopeKey])

  useEffect(() => {
    if (!hasOpenGoal && errorAction.current === 'clear') {
      setError(null)
      errorAction.current = null
    }
  }, [hasOpenGoal])

  useEffect(() => {
    const subscription = AppState.addEventListener('change', state => setAppActive(state === 'active'))
    return () => subscription.remove()
  }, [])

  useEffect(() => {
    if (!appActive || !liveRunning) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [appActive, liveRunning, goal?.last_accrued_at_ms])

  if (!supported || runtime?.features?.goals !== true) return null
  if (!hasOpenGoal && !waiting && !error) return null

  const runAction = async (next: CursorGoalInput | null) => {
    if (mutating) return
    const expectedScope = scopeKey
    setError(null)
    errorAction.current = null
    try {
      await (next === null ? clearGoal() : setGoal(next))
    } catch (cause) {
      if (scopeRef.current !== expectedScope) return
      errorAction.current = next === null ? 'clear' : 'set'
      setError(errorMessage(cause))
    }
  }

  const elapsed = goal ? goalElapsed(cursorGoalElapsedMs(goal, liveRunning, now)) : null
  const metadata = goal ? [
    active && !busy ? 'Stopped' : null,
    paused ? 'Paused' : null,
    cursorGoalContinuationLabel(goal.continuation_count),
    elapsed,
  ].filter(Boolean).join(' · ') : null

  const leadingAction = active && !busy
    ? {
        testID: 'cursor-goal-continue',
        label: 'Continue',
        accessibilityLabel: 'Continue Cursor goal',
        icon: Play,
        disabled: mutating || waiting,
        onPress: () => void runAction({ action: 'continue' }),
      }
    : paused && !busy
      ? {
          testID: 'cursor-goal-resume',
          label: 'Resume',
          accessibilityLabel: 'Resume Cursor goal',
          icon: Play,
          disabled: mutating || waiting,
          onPress: () => void runAction({ action: 'resume' }),
        }
      : null

  return <>
    {hasOpenGoal && goal ? <GoalBar
      testID="cursor-goal"
      label="Cursor goal"
      text={goal.objective}
      metadata={metadata || null}
      busy={busy}
      disabled={mutating}
      clearDisabled={mutating || clearing}
      accent={(active && !busy) || paused ? colors.orange : colors.blue}
      leadingAction={leadingAction}
      onEdit={onEdit}
      onClear={() => void runAction(null)}
    /> : null}
    {error ? <GoalFeedbackLine testID="cursor-goal-error" tone="error" text={error} /> : null}
    {!error && waiting ? <GoalFeedbackLine testID="cursor-goal-status" text={clearing ? 'Clearing goal…' : 'Starting goal…'} /> : null}
  </>
}

/** Full-screen editor sheet for starting, replacing, continuing, resuming, or clearing a Cursor goal. */
export function CursorGoalEditorSheet({ visible, onClose }: { visible: boolean; onClose: () => void }) {
  const colors = usePalette()
  const { supported, loading, mutating, runtimeError, runtime, scopeKey, refresh, setGoal, clearGoal } = useCursorRuntime()
  const available = supported && runtime?.features?.goals === true
  const goal = runtime?.goal ?? null
  const active = goal?.status === 'active'
  const paused = goal?.status === 'paused'
  const hasOpenGoal = active || paused
  const busy = runtime?.status?.type === 'active'
  const liveRunning = active && busy
  const starting = runtime?.goal_starting === true
  const clearing = runtime?.goal_clearing === true
  const waiting = starting || clearing
  const [objective, setObjective] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [now, setNow] = useState(() => Date.now())
  const [appActive, setAppActive] = useState(AppState.currentState === 'active')
  const wasOpen = useRef(false)
  const objectiveEdited = useRef(false)
  const scopeRef = useRef(scopeKey)
  scopeRef.current = scopeKey

  useEffect(() => {
    setError(null)
    wasOpen.current = false
    objectiveEdited.current = false
  }, [scopeKey])

  useEffect(() => {
    if (visible && (!wasOpen.current || !objectiveEdited.current)) {
      setObjective(goal?.objective ?? '')
      if (!wasOpen.current) setError(null)
    }
    if (!visible) objectiveEdited.current = false
    wasOpen.current = visible
  }, [goal?.objective, scopeKey, visible])

  useEffect(() => {
    const subscription = AppState.addEventListener('change', state => setAppActive(state === 'active'))
    return () => subscription.remove()
  }, [])

  useEffect(() => {
    if (!visible || !appActive || !liveRunning) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [appActive, goal?.last_accrued_at_ms, liveRunning, visible])

  const runAction = async (next: CursorGoalInput | null) => {
    if (!available || mutating) return
    const expectedScope = scopeKey
    setError(null)
    try {
      const updated = await (next === null ? clearGoal() : setGoal(next))
      if (updated && scopeRef.current === expectedScope) onClose()
    } catch (cause) {
      if (scopeRef.current === expectedScope) setError(errorMessage(cause))
    }
  }

  const confirmClear = () => {
    if (!goal || !available || mutating || clearing) return
    Alert.alert(busy ? 'Clear the goal and stop current work?' : 'Clear Cursor goal?', goal.objective, [
      { text: 'Cancel', style: 'cancel' },
      { text: busy ? 'Clear & stop' : 'Clear goal', style: 'destructive', onPress: () => void runAction(null) },
    ])
  }

  const trimmedObjective = objective.trim()
  const elapsed = goal ? goalElapsed(cursorGoalElapsedMs(goal, liveRunning, now)) : null
  const metrics = goal ? [
    { label: 'Elapsed', value: elapsed ?? '—' },
    { label: 'Continuations', value: String(goal.continuation_count ?? 0) },
    ...(goal.context_tokens_added != null && goal.context_tokens_added > 0
      ? [{ label: 'Context tokens', value: goal.context_tokens_added.toLocaleString() }]
      : []),
  ] : []
  const statusTone = goal
    ? goal.status === 'complete' ? 'green'
      : goal.status === 'cleared' ? 'muted'
      : paused || (active && !busy) ? 'orange'
      : 'blue'
    : 'blue'

  return <GoalSheetModal
    visible={visible}
    title="Cursor goal"
    closeTestID="cursor-goal-editor-close"
    closeLabel="Close Cursor goal editor"
    onClose={onClose}
  >
    <View testID="cursor-goal-editor" style={goalSheetStyles.editor}>
      <Text style={[goalSheetStyles.description, { color: colors.muted }]}>
        Cursor keeps working toward this goal across turns until it completes or you clear it.
      </Text>
      {!available ? <View style={goalSheetStyles.editor}>
        <Text testID="cursor-goal-unavailable" style={[goalSheetStyles.help, { color: colors.muted }]}>
          {loading ? 'Loading Cursor goal…' : 'Cursor goals are unavailable on this server.'}
        </Text>
        {runtimeError ? <GoalSheetAction testID="cursor-goal-retry" label="Retry" icon={RotateCcw} disabled={loading} onPress={() => void refresh()} /> : null}
      </View> : null}
      {goal ? <GoalProgressCard
        testID="cursor-goal-progress"
        status={cursorGoalStatusLabel(goal, busy)}
        statusTone={statusTone}
        objective={goal.objective}
        metrics={metrics}
      /> : null}
      <View>
        <Text style={[goalSheetStyles.fieldLabel, { color: colors.text }]}>Goal</Text>
        <TextInput
          testID="cursor-goal-objective-input"
          accessibilityLabel="Cursor goal objective"
          value={objective}
          onChangeText={value => {
            objectiveEdited.current = true
            setObjective(value)
            setError(null)
          }}
          editable={available && !mutating}
          multiline
          maxLength={MAX_OBJECTIVE_CHARS}
          placeholder="What should Cursor keep working toward?"
          placeholderTextColor={colors.muted}
          style={[goalSheetStyles.textarea, { color: colors.text, backgroundColor: colors.surface, borderColor: colors.border }]}
        />
      </View>
      {error || runtimeError ? <Text testID="cursor-goal-editor-error" accessibilityRole="alert" style={[goalSheetStyles.help, { color: colors.red }]}>{error ?? runtimeError}</Text> : null}
      {waiting ? <Text testID="cursor-goal-editor-waiting" accessibilityLiveRegion="polite" style={[goalSheetStyles.help, { color: colors.muted }]}>{clearing ? 'Clearing goal…' : 'Starting goal…'}</Text> : null}
      {busy ? <Text style={[goalSheetStyles.help, { color: colors.muted }]}>
        {hasOpenGoal
          ? 'Cursor is working. Saving stops that work, then replaces this goal.'
          : 'Cursor is working. Saving stops that work, then starts this goal.'}
      </Text> : null}
      {active && !busy && !waiting ? <Text style={[goalSheetStyles.help, { color: colors.muted }]}>
        Cursor stopped while this goal is active. Use Continue to resume it, or Clear to end it.
      </Text> : null}
      <View style={goalSheetStyles.actions}>
        {active && !busy ? <GoalSheetAction
          testID="cursor-goal-editor-continue"
          label="Continue"
          accessibilityLabel="Continue Cursor goal"
          icon={Play}
          disabled={!available || mutating || waiting}
          onPress={() => void runAction({ action: 'continue' })}
        /> : null}
        {paused && !busy ? <GoalSheetAction
          testID="cursor-goal-editor-resume"
          label="Resume"
          accessibilityLabel="Resume Cursor goal"
          icon={Play}
          disabled={!available || mutating || waiting}
          onPress={() => void runAction({ action: 'resume' })}
        /> : null}
        {hasOpenGoal ? <GoalSheetAction
          testID="cursor-goal-editor-clear"
          label={busy ? 'Clear & stop' : 'Clear'}
          accessibilityLabel={busy ? 'Clear the goal and stop current work' : 'Clear Cursor goal'}
          icon={Trash2}
          danger
          disabled={!available || mutating || clearing}
          onPress={confirmClear}
        /> : null}
        <GoalSheetAction
          testID="cursor-goal-submit"
          label={hasOpenGoal ? 'Replace goal' : 'Start goal'}
          icon={Goal}
          primary
          busy={mutating}
          disabled={!available || mutating || starting || !trimmedObjective || objective.length > MAX_OBJECTIVE_CHARS}
          onPress={() => void runAction({ objective: trimmedObjective, action: 'start' })}
        />
      </View>
    </View>
  </GoalSheetModal>
}
