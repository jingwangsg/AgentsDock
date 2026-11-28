import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode
} from 'react'
import type {
  CursorGoalInput,
  CursorRuntimeSnapshot,
  Session
} from '@shared/types'
import { useAppStore } from '../store/app-store'
import { errorMessage } from '../lib/provider-runtime'

export const CURSOR_RUNTIME_REFRESH_TIMEOUT_MS = 10_000

export type { CursorRuntimeSnapshot }

interface CursorRuntimeContextValue {
  supported: boolean
  loading: boolean
  refreshing: boolean
  mutating: boolean
  runtimeError: string | null
  runtime: CursorRuntimeSnapshot | null
  session: Session | null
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
  refresh: async () => null,
  setGoal: async () => null,
  clearGoal: async () => null
})

interface CursorRuntimeProviderProps {
  session: Session | null
  capability?: unknown
  children: ReactNode
}

export function CursorRuntimeProvider({ session, capability, children }: CursorRuntimeProviderProps) {
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const connected = useAppStore(state => state.connected)
  const [runtime, setRuntime] = useState<CursorRuntimeSnapshot | null>(null)
  const [loading, setLoading] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [mutating, setMutating] = useState(false)
  const [runtimeError, setRuntimeError] = useState<string | null>(null)
  const requestEpoch = useRef(0)
  const refreshQueued = useRef<number | null>(null)
  const mutationCount = useRef(0)
  const connectedRef = useRef(connected)
  const runtimeRef = useRef<CursorRuntimeSnapshot | null>(null)
  const runtimeIdentityRef = useRef<string | null>(null)
  const sessionIdRef = useRef(session?.id)
  sessionIdRef.current = session?.id
  const profileIdentity = `${activeProfileId ?? ''}\u0000${profileGeneration}`
  const runtimeIdentity = `${profileIdentity}\u0000${session?.id ?? ''}`
  const profileIdentityRef = useRef(profileIdentity)
  profileIdentityRef.current = profileIdentity
  const bridgeAvailable = Boolean(cursorBridge())
  const capabilityAvailable = isCursorCapabilityAvailable(capability)
  const supported = Boolean(
    session?.backend === 'cursor'
    && !window.agentsDock?.sharedChat
    && bridgeAvailable
    && capabilityAvailable
  )

  useEffect(() => {
    // React StrictMode replays effects without rendering between cleanup and
    // setup. Restore the current identity so the replayed initial refresh is
    // not mistaken for a stale session.
    sessionIdRef.current = session?.id
    return () => {
      requestEpoch.current += 1
      sessionIdRef.current = undefined
    }
  }, [session?.id])

  const refresh = useCallback(async () => {
    const sessionId = session?.id
    const bridge = cursorBridge()
    if (mutationCount.current > 0) return runtimeRef.current
    if (!supported || !sessionId || !bridge || sessionIdRef.current !== sessionId) {
      runtimeRef.current = null
      setRuntime(null)
      setRuntimeError(null)
      setLoading(false)
      setRefreshing(false)
      return null
    }
    if (refreshQueued.current !== null) {
      window.clearTimeout(refreshQueued.current)
      refreshQueued.current = null
    }
    const epoch = ++requestEpoch.current
    const requestProfileIdentity = profileIdentity
    setRefreshing(Boolean(runtimeRef.current))
    if (!runtimeRef.current) setLoading(true)
    try {
      const next = await boundedCursorRefresh(
        bridge.runtime(sessionId),
        'Cursor runtime refresh timed out.'
      )
      if (
        epoch !== requestEpoch.current
        || sessionIdRef.current !== sessionId
        || profileIdentityRef.current !== requestProfileIdentity
      ) return null
      runtimeRef.current = next
      runtimeIdentityRef.current = `${requestProfileIdentity}\u0000${sessionId}`
      setRuntime(next)
      setRuntimeError(null)
      return next
    } catch (cause) {
      if (
        epoch !== requestEpoch.current
        || sessionIdRef.current !== sessionId
        || profileIdentityRef.current !== requestProfileIdentity
      ) return null
      setRuntimeError(errorMessage(cause))
      return null
    } finally {
      if (
        epoch === requestEpoch.current
        && sessionIdRef.current === sessionId
        && profileIdentityRef.current === requestProfileIdentity
      ) {
        setLoading(false)
        setRefreshing(false)
      }
    }
  }, [profileIdentity, session?.id, supported])

  useEffect(() => {
    requestEpoch.current += 1
    mutationCount.current = 0
    runtimeRef.current = null
    runtimeIdentityRef.current = null
    setRuntime(null)
    setRuntimeError(null)
    setMutating(false)
    setLoading(false)
    setRefreshing(false)
    if (supported) void refresh()
  }, [activeProfileId, capabilityAvailable, profileGeneration, refresh, session?.id, supported])

  useEffect(() => {
    const reconnected = connected && !connectedRef.current
    connectedRef.current = connected
    if (reconnected && supported) void refresh()
  }, [connected, refresh, supported])

  useEffect(() => {
    if (!supported || !session?.id) return
    const sessionId = session.id
    const queueRefresh = () => {
      if (mutationCount.current > 0 || refreshQueued.current !== null) return
      refreshQueued.current = window.setTimeout(() => {
        refreshQueued.current = null
        if (mutationCount.current === 0) void refresh()
      }, 60)
    }
    const unsubscribeEvent = window.agentsDock.events.on('server:event', payload => {
      if (
        payload.profileId !== activeProfileId
        || payload.profileGeneration !== profileGeneration
        || payload.event.session_id !== sessionId
        || !isCursorControlEvent(payload.event.type)
      ) return
      queueRefresh()
    })
    return () => {
      unsubscribeEvent()
      if (refreshQueued.current !== null) window.clearTimeout(refreshQueued.current)
      refreshQueued.current = null
    }
  }, [activeProfileId, profileGeneration, refresh, session?.id, supported])

  const changeGoal = useCallback(async (input: CursorGoalInput | null) => {
    const sessionId = session?.id
    const bridge = cursorBridge()
    const requestProfileIdentity = profileIdentity
    const ownsRequest = () => {
      const state = useAppStore.getState()
      return sessionIdRef.current === sessionId
        && profileIdentityRef.current === requestProfileIdentity
        && state.activeProfileId === activeProfileId
        && state.profileGeneration === profileGeneration
    }
    const current = () => ownsRequest() && useAppStore.getState().switchingProfileId == null
    if (
      !supported
      || !sessionId
      || !bridge
      || !current()
      || window.agentsDock.sharedChat
      || useAppStore.getState().switchingProfileId
      || runtimeIdentityRef.current !== runtimeIdentity
      || runtimeRef.current?.features?.goals !== true
      || typeof bridge.setGoal !== 'function'
      || typeof bridge.clearGoal !== 'function'
    ) return null
    if (mutationCount.current > 0) return null
    requestEpoch.current += 1
    if (refreshQueued.current !== null) window.clearTimeout(refreshQueued.current)
    refreshQueued.current = null
    mutationCount.current += 1
    setMutating(true)
    try {
      const next = await (input === null ? bridge.clearGoal(sessionId) : bridge.setGoal(sessionId, input))
      if (!current()) return null
      runtimeRef.current = next
      runtimeIdentityRef.current = runtimeIdentity
      setRuntime(next)
      return next
    } finally {
      if (ownsRequest()) {
        mutationCount.current = Math.max(0, mutationCount.current - 1)
        setMutating(mutationCount.current > 0)
        // Reconcile events coalesced while the command was in flight.
        if (current()) void refresh()
      }
    }
  }, [activeProfileId, profileGeneration, profileIdentity, refresh, runtimeIdentity, session?.id, supported])

  const setGoal = useCallback((input: CursorGoalInput) => changeGoal(input), [changeGoal])
  const clearGoal = useCallback(() => changeGoal(null), [changeGoal])

  const value = useMemo<CursorRuntimeContextValue>(() => ({
    supported,
    loading,
    refreshing,
    mutating,
    runtimeError,
    runtime: runtimeIdentityRef.current === runtimeIdentity ? runtime : null,
    session,
    refresh,
    setGoal,
    clearGoal
  }), [clearGoal, loading, mutating, refresh, refreshing, runtime, runtimeError, runtimeIdentity, session, setGoal, supported])

  return <CursorRuntimeContext.Provider value={value}>{children}</CursorRuntimeContext.Provider>
}

export function useCursorRuntime(): CursorRuntimeContextValue {
  return useContext(CursorRuntimeContext)
}

export function cursorBridge(): typeof window.agentsDock.cursor | null {
  return window.agentsDock?.cursor ?? null
}

function isCursorCapabilityAvailable(capability: unknown): boolean {
  if (!capability || typeof capability !== 'object' || Array.isArray(capability)) return false
  const value = capability as {
    available?: unknown
    features?: { goals?: unknown } | null
  }
  return value.available === true && value.features?.goals !== false
}

function isCursorControlEvent(type: string): boolean {
  return type === 'cursor_goal_changed'
    || type === 'turn_started'
    || type === 'turn_finished'
    || type === 'turn_stopped'
    || type === 'turn_unqueued'
    || type === 'turn_queue_paused'
    || type === 'error'
    || type === 'history_rewound'
}

async function boundedCursorRefresh<T>(request: Promise<T>, timeoutMessage: string): Promise<T> {
  let timeoutId: number | null = null
  const timeout = new Promise<never>((_resolve, reject) => {
    timeoutId = window.setTimeout(() => reject(new Error(timeoutMessage)), CURSOR_RUNTIME_REFRESH_TIMEOUT_MS)
  })
  try {
    return await Promise.race([request, timeout])
  } finally {
    if (timeoutId !== null) window.clearTimeout(timeoutId)
  }
}
