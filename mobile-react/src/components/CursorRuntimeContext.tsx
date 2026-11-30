import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { AppState as NativeAppState } from 'react-native'
import {
  cursorControlsCapability,
  latestCursorControlEventSeq,
} from '../lib/cursor-controls'
import { errorMessage } from '../lib/format'
import { capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import type { CursorGoalInput, CursorRuntimeSnapshot, Session } from '../types'
import type { AgentServerClient } from '../api/AgentServerClient'

export const CURSOR_RUNTIME_REFRESH_TIMEOUT_MS = 10_000

interface CursorRuntimeContextValue {
  supported: boolean
  loading: boolean
  refreshing: boolean
  mutating: boolean
  runtimeError: string | null
  runtime: CursorRuntimeSnapshot | null
  session: Session | null
  scopeKey: string
  refresh(): Promise<CursorRuntimeSnapshot | null>
  setGoal(input: CursorGoalInput): Promise<CursorRuntimeSnapshot | null>
  clearGoal(): Promise<CursorRuntimeSnapshot | null>
}

const CursorRuntimeContext = createContext<CursorRuntimeContextValue>({
  supported: false,
  loading: false,
  refreshing: false,
  mutating: false,
  runtimeError: null,
  runtime: null,
  session: null,
  scopeKey: '',
  refresh: async () => null,
  setGoal: async () => null,
  clearGoal: async () => null,
})

/**
 * Mirrors desktop CursorRuntimeContext while preserving mobile's profile and
 * connection ownership fences. Cursor runtime state refreshes only on goal or
 * turn lifecycle transitions, reconnect, and foreground return — never on an
 * idle timer.
 */
export function CursorRuntimeProvider({ sessionId, children }: { sessionId: string; children: ReactNode }) {
  const session = useAppStore(state => state.sessions.find(candidate => candidate.id === sessionId) ?? null)
  const health = useAppStore(state => state.health)
  const connected = useAppStore(state => state.connected)
  const connecting = useAppStore(state => state.connecting)
  const workspaceAdopting = useAppStore(state => state.workspaceAdopting)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const active = useAppStore(state => state.activeSessionIds.has(sessionId))
  const controlEventSeq = useAppStore(state => (
    latestCursorControlEventSeq(state.snapshots[sessionId]?.events ?? [])
  ))
  const queuedCount = useAppStore(state => state.snapshots[sessionId]?.queuedTurns.length ?? 0)
  const capability = cursorControlsCapability(health)
  const supported = Boolean(
    session?.backend === 'cursor'
    && capability
    && connected
    && !connecting
    && !workspaceAdopting
    && switchingProfileId === null
    && client.isValidated,
  )
  const scopeKey = `${activeProfileId ?? ''}:${profileGeneration}:${sessionId}`
  const [runtime, setRuntime] = useState<CursorRuntimeSnapshot | null>(null)
  const [loading, setLoading] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [mutating, setMutating] = useState(false)
  const [runtimeError, setRuntimeError] = useState<string | null>(null)
  const runtimeRef = useRef<CursorRuntimeSnapshot | null>(null)
  const runtimeScopeRef = useRef<string | null>(null)
  const scopeKeyRef = useRef(scopeKey)
  scopeKeyRef.current = scopeKey
  const requestEpoch = useRef(0)
  const mutationCount = useRef(0)
  const refreshTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const refreshCycle = useRef<{
    key: string
    dirty: boolean
    promise: Promise<CursorRuntimeSnapshot | null>
  } | null>(null)
  const refreshSignal = `${controlEventSeq}:${active ? 1 : 0}:${queuedCount}`
  const previousRefreshSignal = useRef(refreshSignal)

  const performRefresh = useCallback(async (): Promise<CursorRuntimeSnapshot | null> => {
    if (!supported || !activeProfileId) {
      requestEpoch.current += 1
      runtimeRef.current = null
      runtimeScopeRef.current = null
      setRuntime(null)
      setRuntimeError(null)
      setLoading(false)
      setRefreshing(false)
      return null
    }
    if (mutationCount.current > 0) return runtimeRef.current
    const connection = client
    const expectedProfileId = activeProfileId
    const expectedGeneration = profileGeneration
    const expectedSessionId = sessionId
    const expectedScopeKey = scopeKey
    const epoch = ++requestEpoch.current
    if (runtimeRef.current && runtimeScopeRef.current === expectedScopeKey) setRefreshing(true)
    else setLoading(true)
    try {
      const next = await boundedCursorRefresh(
        connection.cursorRuntime(expectedSessionId),
        'Cursor runtime refresh timed out.',
      )
      if (
        epoch !== requestEpoch.current
        || scopeKeyRef.current !== expectedScopeKey
        || !runtimeScopeIsCurrent(connection, expectedProfileId, expectedGeneration, expectedSessionId)
      ) return null
      runtimeRef.current = next
      runtimeScopeRef.current = expectedScopeKey
      setRuntime(next)
      setRuntimeError(null)
      return next
    } catch (cause) {
      if (
        epoch === requestEpoch.current
        && scopeKeyRef.current === expectedScopeKey
        && runtimeScopeIsCurrent(connection, expectedProfileId, expectedGeneration, expectedSessionId)
      ) setRuntimeError(errorMessage(cause))
      return null
    } finally {
      if (epoch === requestEpoch.current && scopeKeyRef.current === expectedScopeKey) {
        setLoading(false)
        setRefreshing(false)
      }
    }
  }, [activeProfileId, profileGeneration, scopeKey, sessionId, supported])

  const refresh = useCallback((): Promise<CursorRuntimeSnapshot | null> => {
    if (!supported || !activeProfileId) {
      refreshCycle.current = null
      return performRefresh()
    }
    const current = refreshCycle.current
    if (current?.key === scopeKey) {
      current.dirty = true
      return current.promise
    }
    const cycle = {
      key: scopeKey,
      dirty: false,
      promise: Promise.resolve<CursorRuntimeSnapshot | null>(null),
    }
    const operation = (async () => {
      let value = await performRefresh()
      while (
        cycle.dirty
        && refreshCycle.current === cycle
        && scopeKeyRef.current === scopeKey
        && runtimeScopeIsCurrent(client, activeProfileId, profileGeneration, sessionId)
      ) {
        cycle.dirty = false
        value = await performRefresh()
      }
      return value
    })()
    cycle.promise = operation
    refreshCycle.current = cycle
    void operation.finally(() => {
      if (refreshCycle.current === cycle) refreshCycle.current = null
    })
    return operation
  }, [activeProfileId, performRefresh, profileGeneration, scopeKey, sessionId, supported])

  useEffect(() => {
    requestEpoch.current += 1
    runtimeRef.current = null
    runtimeScopeRef.current = null
    mutationCount.current = 0
    refreshCycle.current = null
    setRuntime(null)
    setRuntimeError(null)
    setMutating(false)
    setLoading(false)
    setRefreshing(false)
    previousRefreshSignal.current = refreshSignal
    if (refreshTimer.current) clearTimeout(refreshTimer.current)
    refreshTimer.current = null
    if (supported) void refresh()
  }, [activeProfileId, profileGeneration, refresh, sessionId, supported])

  useEffect(() => {
    if (!supported) {
      previousRefreshSignal.current = refreshSignal
      return
    }
    if (previousRefreshSignal.current === refreshSignal) return
    previousRefreshSignal.current = refreshSignal
    if (mutationCount.current > 0) return
    if (refreshTimer.current) clearTimeout(refreshTimer.current)
    refreshTimer.current = setTimeout(() => {
      refreshTimer.current = null
      if (mutationCount.current === 0) void refresh()
    }, 60)
    return () => {
      if (refreshTimer.current) clearTimeout(refreshTimer.current)
      refreshTimer.current = null
    }
  }, [refresh, refreshSignal, supported])

  useEffect(() => {
    const subscription = NativeAppState.addEventListener('change', state => {
      if (state === 'active' && supported) void refresh()
    })
    return () => subscription.remove()
  }, [refresh, supported])

  useEffect(() => () => {
    requestEpoch.current += 1
    scopeKeyRef.current = ''
    mutationCount.current = 0
    refreshCycle.current = null
    if (refreshTimer.current) clearTimeout(refreshTimer.current)
    refreshTimer.current = null
  }, [])

  const changeGoal = useCallback(async (input: CursorGoalInput | null): Promise<CursorRuntimeSnapshot | null> => {
    const connection = client
    const expectedProfileId = activeProfileId
    const expectedGeneration = profileGeneration
    const expectedSessionId = sessionId
    const expectedScopeKey = scopeKey
    if (
      !expectedProfileId
      || scopeKeyRef.current !== expectedScopeKey
      || !runtimeScopeIsCurrent(connection, expectedProfileId, expectedGeneration, expectedSessionId)
    ) return null
    if (
      !supported
      || runtimeScopeRef.current !== expectedScopeKey
      || runtimeRef.current?.features?.goals !== true
    ) throw new Error('Cursor goal controls are unavailable for this chat.')
    if (mutationCount.current > 0) return null
    requestEpoch.current += 1
    if (refreshTimer.current) clearTimeout(refreshTimer.current)
    refreshTimer.current = null
    mutationCount.current += 1
    setMutating(true)
    try {
      const next = await (input === null
        ? connection.clearCursorGoal(expectedSessionId)
        : connection.setCursorGoal(expectedSessionId, input))
      if (
        scopeKeyRef.current !== expectedScopeKey
        || !runtimeScopeIsCurrent(connection, expectedProfileId, expectedGeneration, expectedSessionId)
      ) return null
      runtimeRef.current = next
      runtimeScopeRef.current = expectedScopeKey
      setRuntime(next)
      setRuntimeError(null)
      return next
    } finally {
      if (scopeKeyRef.current === expectedScopeKey) {
        mutationCount.current = Math.max(0, mutationCount.current - 1)
        setMutating(mutationCount.current > 0)
        if (
          mutationCount.current === 0
          && runtimeScopeIsCurrent(connection, expectedProfileId, expectedGeneration, expectedSessionId)
        ) void refresh()
      }
    }
  }, [activeProfileId, profileGeneration, refresh, scopeKey, sessionId, supported])

  const setGoal = useCallback((input: CursorGoalInput) => changeGoal(input), [changeGoal])
  const clearGoal = useCallback(() => changeGoal(null), [changeGoal])

  const value = useMemo<CursorRuntimeContextValue>(() => ({
    supported,
    loading,
    refreshing,
    mutating,
    runtimeError,
    runtime: runtimeScopeRef.current === scopeKey ? runtime : null,
    session,
    scopeKey,
    refresh,
    setGoal,
    clearGoal,
  }), [clearGoal, loading, mutating, refresh, refreshing, runtime, runtimeError, scopeKey, session, setGoal, supported])

  return <CursorRuntimeContext.Provider value={value}>{children}</CursorRuntimeContext.Provider>
}

export function useCursorRuntime(): CursorRuntimeContextValue {
  return useContext(CursorRuntimeContext)
}

function runtimeScopeIsCurrent(
  connection: AgentServerClient,
  profileId: string,
  generation: number,
  sessionId: string,
): boolean {
  const state = useAppStore.getState()
  return capturedConnectionIsCurrent(connection, profileId, generation)
    && state.selectedSessionId === sessionId
    && !state.workspaceAdopting
}

async function boundedCursorRefresh<T>(request: Promise<T>, timeoutMessage: string): Promise<T> {
  let timeoutId: ReturnType<typeof setTimeout> | null = null
  const timeout = new Promise<never>((_resolve, reject) => {
    timeoutId = setTimeout(() => reject(new Error(timeoutMessage)), CURSOR_RUNTIME_REFRESH_TIMEOUT_MS)
  })
  try {
    return await Promise.race([request, timeout])
  } finally {
    if (timeoutId !== null) clearTimeout(timeoutId)
  }
}
