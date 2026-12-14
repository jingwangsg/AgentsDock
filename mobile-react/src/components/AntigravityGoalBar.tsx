import { useCallback, useEffect, useRef, useState } from 'react'
import { AppState, View } from 'react-native'
import { Goal, Trash2 } from 'lucide-react-native'
import { Alert } from '../lib/alert'
import { errorMessage } from '../lib/format'
import { capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import type { GeminiGoal } from '../types'
import { Text, TextInput } from './AppText'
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
 * The Antigravity CLI's /goal while it is active, as the desktop's goal bar shows it.
 * The CLI keeps the goal across stopped turns, so the bar stays until the goal is achieved or cleared.
 */
export function AntigravityGoalBar({ sessionId, waiting = false, error = null, onEdit, onClear }: {
  sessionId: string
  waiting?: boolean
  error?: string | null
  onEdit: () => void
  onClear: () => Promise<void>
}) {
  const available = useAppStore(state => state.health?.capabilities?.gemini_backend?.goals === true)
  const goal = useAppStore(state => state.sessions.find(session => session.id === sessionId)?.gemini_goal ?? null)
  const busy = useAppStore(state => state.activeSessionIds.has(sessionId))
  const [clearing, setClearing] = useState(false)
  const [now, setNow] = useState(() => Date.now())
  const [appActive, setAppActive] = useState(AppState.currentState === 'active')
  useEffect(() => {
    const subscription = AppState.addEventListener('change', state => setAppActive(state === 'active'))
    return () => subscription.remove()
  }, [])
  useEffect(() => {
    if (!appActive || goal?.status !== 'active' || !goal.set_at) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [appActive, goal?.status, goal?.set_at])
  if (!available) return null
  const active = goal?.status === 'active'
  if (!active && !waiting && !error) return null
  return <>
    {active && goal ? <GoalBar testID="antigravity-goal" label="Antigravity goal" text={goal.objective}
      metadata={goal.set_at ? goalElapsed(now - Date.parse(goal.set_at)) : null} busy={busy} disabled={clearing} clearDisabled={clearing || waiting} onEdit={onEdit}
      onClear={() => {
        setClearing(true)
        void onClear().finally(() => setClearing(false))
      }} /> : null}
    {error ? <GoalFeedbackLine testID="antigravity-goal-error" tone="error" text={error} /> : null}
    {!error && waiting ? <GoalFeedbackLine testID="antigravity-goal-status" text="Goal request sent. Waiting for Antigravity…" /> : null}
  </>
}

/**
 * Coordinates Antigravity's goal bar and full-screen editor sheet with the same
 * waiting/error lifecycle and scope fences as desktop AntigravityGoalControls.
 */
export function AntigravityGoalControls({ sessionId, open, onOpenChange, onEdit }: {
  sessionId: string
  open: boolean
  onOpenChange: (open: boolean) => void
  onEdit: () => void
}) {
  const available = useAppStore(state => state.health?.capabilities?.gemini_backend?.goals === true)
  const goal = useAppStore(state => state.sessions.find(session => session.id === sessionId)?.gemini_goal ?? null)
  const busy = useAppStore(state => state.activeSessionIds.has(sessionId))
  const lifecycleSignal = useAppStore(state => {
    const events = state.snapshots[sessionId]?.events ?? []
    for (let index = events.length - 1; index >= 0; index -= 1) {
      const event = events[index]
      if (event.type === 'turn_started' || event.type === 'turn_finished' || event.type === 'turn_stopped' || event.type === 'turn_unqueued') {
        return `${event.seq}:${event.type}`
      }
    }
    return ''
  })
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const scopeKey = `${activeProfileId ?? ''}:${profileGeneration}:${sessionId}`
  const scopeRef = useRef(scopeKey)
  scopeRef.current = scopeKey
  const goalKey = goal ? `${goal.status}:${goal.set_at ?? ''}:${goal.objective}` : ''
  const [mutating, setMutating] = useState(false)
  const [waiting, setWaiting] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const pendingRef = useRef<{ goalKey: string; started: boolean; wasBusy: boolean } | null>(null)
  const prevBusyRef = useRef(busy)
  const prevLifecycleRef = useRef(lifecycleSignal)

  const endWait = useCallback(() => {
    pendingRef.current = null
    setWaiting(false)
  }, [])
  const clearError = useCallback(() => setError(null), [])

  useEffect(() => {
    setError(null)
    setMutating(false)
    endWait()
    prevBusyRef.current = busy
    prevLifecycleRef.current = lifecycleSignal
  }, [endWait, scopeKey])

  useEffect(() => {
    if (pendingRef.current && pendingRef.current.goalKey !== goalKey) endWait()
  }, [endWait, goalKey])

  useEffect(() => {
    const prev = prevLifecycleRef.current
    prevLifecycleRef.current = lifecycleSignal
    if (!pendingRef.current || !lifecycleSignal || lifecycleSignal === prev) return
    const type = lifecycleSignal.slice(lifecycleSignal.indexOf(':') + 1)
    if (type === 'turn_started') pendingRef.current.started = true
    // A short command can start and finish in one snapshot. Ignore an interrupted predecessor.
    else if (type === 'turn_unqueued' ? !pendingRef.current.started : pendingRef.current.started || !pendingRef.current.wasBusy) endWait()
  }, [endWait, lifecycleSignal])

  useEffect(() => {
    const wasBusy = prevBusyRef.current
    prevBusyRef.current = busy
    if (!pendingRef.current) return
    if (busy && !wasBusy) pendingRef.current.started = true
    else if (!busy && wasBusy && pendingRef.current.started) endWait()
  }, [busy, endWait])

  const changeGoal = useCallback(async (next: string | null): Promise<boolean> => {
    const connection = client
    const expectedProfileId = activeProfileId
    const expectedGeneration = profileGeneration
    const expectedScope = scopeKey
    if (
      !available
      || Boolean(switchingProfileId)
      || mutating
      || pendingRef.current
      || !expectedProfileId
      || !capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
      || useAppStore.getState().selectedSessionId !== sessionId
    ) return false
    setError(null)
    setMutating(true)
    pendingRef.current = { goalKey, started: false, wasBusy: useAppStore.getState().activeSessionIds.has(sessionId) }
    setWaiting(true)
    try {
      const result = next === null ? await connection.clearGeminiGoal(sessionId) : await connection.setGeminiGoal(sessionId, next)
      if (!result.accepted) throw new Error('Antigravity did not accept the goal change. Try again.')
      return scopeRef.current === expectedScope
    } catch (cause) {
      if (scopeRef.current === expectedScope) {
        endWait()
        setError(errorMessage(cause))
      }
      return false
    } finally {
      if (scopeRef.current === expectedScope) setMutating(false)
    }
  }, [activeProfileId, available, endWait, goalKey, mutating, profileGeneration, scopeKey, sessionId, switchingProfileId])

  if (!available) return null
  return <>
    <AntigravityGoalBar
      sessionId={sessionId}
      waiting={!open && waiting}
      error={!open ? error : null}
      onEdit={onEdit}
      onClear={async () => { await changeGoal(null) }}
    />
    <AntigravityGoalEditorSheet
      visible={open}
      goal={goal}
      busy={busy}
      mutating={mutating}
      waiting={waiting}
      error={error}
      scopeKey={scopeKey}
      onClose={() => onOpenChange(false)}
      onClearError={clearError}
      onSave={async objective => {
        if (await changeGoal(objective)) onOpenChange(false)
      }}
      onClear={async () => {
        if (await changeGoal(null)) onOpenChange(false)
      }}
    />
  </>
}

/** Full-screen editor sheet for starting, replacing, or clearing an Antigravity CLI goal. */
export function AntigravityGoalEditorSheet({ visible, goal, busy, mutating, waiting, error, scopeKey, onClose, onClearError, onSave, onClear }: {
  visible: boolean
  goal: GeminiGoal | null
  busy: boolean
  mutating: boolean
  waiting: boolean
  error: string | null
  scopeKey: string
  onClose: () => void
  onClearError: () => void
  onSave: (objective: string) => Promise<void>
  onClear: () => Promise<void>
}) {
  const colors = usePalette()
  const active = goal?.status === 'active'
  const [objective, setObjective] = useState('')
  const [now, setNow] = useState(() => Date.now())
  const [appActive, setAppActive] = useState(AppState.currentState === 'active')
  const wasOpen = useRef(false)
  const objectiveEdited = useRef(false)

  useEffect(() => {
    wasOpen.current = false
    objectiveEdited.current = false
  }, [scopeKey])

  useEffect(() => {
    if (visible && (!wasOpen.current || !objectiveEdited.current)) {
      setObjective(goal?.objective ?? '')
      if (!wasOpen.current) onClearError()
    }
    if (!visible) objectiveEdited.current = false
    wasOpen.current = visible
  }, [goal?.objective, onClearError, scopeKey, visible])

  useEffect(() => {
    const subscription = AppState.addEventListener('change', state => setAppActive(state === 'active'))
    return () => subscription.remove()
  }, [])

  useEffect(() => {
    if (!visible || !appActive || !active || !goal?.set_at) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1_000)
    return () => clearInterval(timer)
  }, [active, appActive, goal?.set_at, visible])

  const trimmedObjective = objective.trim()
  const startMs = goal?.set_at ? Date.parse(goal.set_at) : NaN
  const endMs = active ? now : goal?.ended_at ? Date.parse(goal.ended_at) : NaN
  const elapsed = goal ? goalElapsed(endMs - startMs) : null
  const statusLabel = goal?.status === 'active' ? 'Active' : goal?.status === 'achieved' ? 'Achieved' : goal?.status === 'cleared' ? 'Cleared' : ''
  const statusTone = goal?.status === 'achieved' ? 'green' : goal?.status === 'cleared' ? 'muted' : 'blue'

  const confirmClear = () => {
    if (!active || !goal || mutating) return
    Alert.alert(busy ? 'Clear the goal and stop current work?' : 'Clear Antigravity goal?', goal.objective, [
      { text: 'Cancel', style: 'cancel' },
      { text: busy ? 'Clear & stop' : 'Clear goal', style: 'destructive', onPress: () => void onClear() },
    ])
  }

  return <GoalSheetModal
    visible={visible}
    title="Antigravity goal"
    closeTestID="antigravity-goal-editor-close"
    closeLabel="Close Antigravity goal editor"
    onClose={onClose}
  >
    <View testID="antigravity-goal-editor" style={goalSheetStyles.editor}>
      <Text style={[goalSheetStyles.description, { color: colors.muted }]}>
        Antigravity runs its native /goal command and keeps working until this goal is completely finished.
      </Text>
      {goal ? <GoalProgressCard
        testID="antigravity-goal-progress"
        status={statusLabel}
        statusTone={statusTone}
        objective={goal.objective}
        metrics={[{ label: 'Elapsed', value: elapsed ?? '—' }]}
      /> : null}
      <View>
        <Text style={[goalSheetStyles.fieldLabel, { color: colors.text }]}>Goal</Text>
        <TextInput
          testID="antigravity-goal-objective-input"
          accessibilityLabel="Antigravity goal objective"
          value={objective}
          onChangeText={value => {
            objectiveEdited.current = true
            setObjective(value)
            if (error) onClearError()
          }}
          editable={!mutating}
          multiline
          maxLength={MAX_OBJECTIVE_CHARS}
          placeholder="What should Antigravity keep working toward?"
          placeholderTextColor={colors.muted}
          style={[goalSheetStyles.textarea, { color: colors.text, backgroundColor: colors.surface, borderColor: colors.border }]}
        />
      </View>
      {error ? <Text testID="antigravity-goal-editor-error" accessibilityRole="alert" style={[goalSheetStyles.help, { color: colors.red }]}>{error}</Text> : null}
      {waiting ? <Text testID="antigravity-goal-editor-waiting" accessibilityLiveRegion="polite" style={[goalSheetStyles.help, { color: colors.muted }]}>Goal request sent. Waiting for Antigravity…</Text> : null}
      {busy ? <Text style={[goalSheetStyles.help, { color: colors.muted }]}>
        {active
          ? 'Antigravity is working. Saving stops that work, then replaces this goal.'
          : 'Antigravity is working. Saving stops that work, then starts this goal.'}
      </Text> : null}
      <View style={goalSheetStyles.actions}>
        {active ? <GoalSheetAction
          testID="antigravity-goal-editor-clear"
          label={busy ? 'Clear & stop' : 'Clear'}
          accessibilityLabel={busy ? 'Clear the goal and stop current work' : 'Clear Antigravity goal'}
          icon={Trash2}
          danger
          disabled={mutating || waiting}
          onPress={confirmClear}
        /> : null}
        <GoalSheetAction
          testID="antigravity-goal-submit"
          label={active ? 'Replace goal' : 'Start goal'}
          icon={Goal}
          primary
          busy={mutating}
          disabled={mutating || waiting || !trimmedObjective || objective.length > MAX_OBJECTIVE_CHARS}
          onPress={() => void onSave(trimmedObjective)}
        />
      </View>
    </View>
  </GoalSheetModal>
}
