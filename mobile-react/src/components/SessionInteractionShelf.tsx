import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { AppState as NativeAppState } from 'react-native'
import { errorMessage } from '../lib/format'
import { isImportedHistoryRecord, isImportedProviderControlMetadata } from '../lib/provider-origin'
import { capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import type { Event, JsonValue, ProviderPendingInteraction } from '../types'
import { ProviderInteractionShelf } from './CodexInteractionShelf'

const EMPTY_EVENTS: readonly Event[] = []

function interactionProviderLabel(backend: string | null | undefined): string {
  if (backend === 'gemini') return 'Antigravity'
  if (backend === 'cursor') return 'Cursor'
  if (backend === 'codex') return 'Codex'
  if (backend === 'claude') return 'Claude'
  return 'Agent'
}

function parsePendingInteraction(raw: unknown, fallbackSessionId: string): ProviderPendingInteraction | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const record = raw as Record<string, JsonValue>
  const id = typeof record.id === 'string' ? record.id : ''
  const method = typeof record.method === 'string' ? record.method : ''
  if (!id || !method) return null
  const params = record.params && typeof record.params === 'object' && !Array.isArray(record.params)
    ? record.params as Record<string, JsonValue>
    : {}
  return {
    id,
    session_id: typeof record.session_id === 'string' ? record.session_id : fallbackSessionId,
    thread_id: typeof record.thread_id === 'string' ? record.thread_id : '',
    turn_id: typeof record.turn_id === 'string' ? record.turn_id : null,
    item_id: typeof record.item_id === 'string' ? record.item_id : null,
    method,
    params,
    created_at: typeof record.created_at === 'string' ? record.created_at : '',
    auto_resolution_ms: typeof record.auto_resolution_ms === 'number' ? record.auto_resolution_ms : null,
  }
}

/**
 * Hydrate currently unresolved provider requests from live timeline events while
 * `GET /api/sessions/:id/interactions` is still in flight. Once a terminal event
 * or matching `*_interaction_resolved` arrives, that request is excluded.
 */
function unresolvedSnapshotInteractions(
  events: readonly Event[],
  sessionId: string,
): ProviderPendingInteraction[] {
  const pending = new Map<string, ProviderPendingInteraction>()
  for (const event of events) {
    if (isImportedHistoryRecord(event) || isImportedProviderControlMetadata(event)) continue
    if (event.type.endsWith('_interaction_requested')) {
      const parsed = parsePendingInteraction(event.interaction, sessionId)
      if (parsed) pending.set(parsed.id, parsed)
    } else if (event.type.endsWith('_interaction_resolved')) {
      const resolvedId = typeof event.interaction_id === 'string' ? event.interaction_id : ''
      if (resolvedId) pending.delete(resolvedId)
    } else if (event.type === 'turn_finished' || event.type === 'turn_stopped') {
      pending.clear()
    }
  }
  return [...pending.values()]
}

function latestInteractionSignalSeq(events: readonly Event[]): number {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const event = events[index]
    if (
      event.type.endsWith('_interaction_requested')
      || event.type.endsWith('_interaction_resolved')
    ) {
      return event.seq
    }
  }
  return 0
}

export function SessionInteractionShelf({ sessionId }: { sessionId: string }) {
  const session = useAppStore(state => state.sessions.find(candidate => candidate.id === sessionId) ?? null)
  const connected = useAppStore(state => state.connected)
  const connecting = useAppStore(state => state.connecting)
  const workspaceAdopting = useAppStore(state => state.workspaceAdopting)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const active = useAppStore(state => state.activeSessionIds.has(sessionId))
  const snapshotEvents = useAppStore(state => state.snapshots[sessionId]?.events ?? EMPTY_EVENTS)
  const signalSeq = useMemo(() => latestInteractionSignalSeq(snapshotEvents), [snapshotEvents])

  const supported = Boolean(
    session
    && session.backend !== 'codex'
    && session.backend !== 'claude'
    && connected
    && !connecting
    && !workspaceAdopting
    && switchingProfileId === null
    && client.isValidated,
  )

  const pendingInteractionCount = Math.max(
    session?.pending_interaction_count ?? 0,
    session?.needs_user_action ? 1 : 0,
    session?.latest_event_type?.endsWith('_interaction_requested') ? 1 : 0,
  )
  const shouldWatch = supported && (pendingInteractionCount > 0 || active || signalSeq > 0)

  const [interactions, setInteractions] = useState<ProviderPendingInteraction[]>([])
  const [resolvedEmptyKey, setResolvedEmptyKey] = useState<string | null>(null)
  const [mutating, setMutating] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const requestEpoch = useRef(0)
  const pendingInteractionCountRef = useRef(pendingInteractionCount)
  pendingInteractionCountRef.current = pendingInteractionCount
  const clearedAtSignalRef = useRef<string | null>(null)
  const scopeKey = `${activeProfileId ?? ''}:${profileGeneration}:${sessionId}`
  const scopeKeyRef = useRef(scopeKey)
  scopeKeyRef.current = scopeKey
  const watchKey = `${scopeKey}:${pendingInteractionCount}:${signalSeq}`
  const watchKeyRef = useRef(watchKey)
  watchKeyRef.current = watchKey
  const signalKey = `${scopeKey}:${signalSeq}`
  const signalKeyRef = useRef(signalKey)
  signalKeyRef.current = signalKey

  const hydratedInteractions = useMemo(
    () => (pendingInteractionCount > 0 ? unresolvedSnapshotInteractions(snapshotEvents, sessionId) : []),
    [pendingInteractionCount, sessionId, snapshotEvents],
  )

  const refresh = useCallback(async () => {
    if (!supported || !activeProfileId) {
      requestEpoch.current += 1
      setInteractions([])
      setResolvedEmptyKey(null)
      setError(null)
      return
    }
    const connection = client
    const expectedProfileId = activeProfileId
    const expectedGeneration = profileGeneration
    const expectedScopeKey = scopeKeyRef.current
    const expectedWatchKey = watchKeyRef.current
    const expectedSignalKey = signalKeyRef.current
    const epoch = ++requestEpoch.current
    try {
      const response = await connection.getSessionInteractions(sessionId)
      if (
        epoch !== requestEpoch.current
        || scopeKeyRef.current !== expectedScopeKey
        || !capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
      ) return
      const next = Array.isArray(response?.pending_interactions) ? response.pending_interactions : []
      setInteractions(next)
      setError(null)
      if (next.length === 0) {
        clearedAtSignalRef.current = expectedSignalKey
        setResolvedEmptyKey(expectedWatchKey)
        // Reconcile stale waiting flags (e.g. from older Rust v2 servers that omitted false/0
        // fields on Session JSON) so the sidebar badge and shelf clear immediately.
        useAppStore.setState(state => {
          const existing = state.sessions.find(candidate => candidate.id === sessionId)
          if (!existing || (!existing.needs_user_action && !(existing.pending_interaction_count ?? 0))) {
            return state
          }
          return {
            sessions: state.sessions.map(candidate => (
              candidate.id === sessionId
                ? { ...candidate, needs_user_action: false, pending_interaction_count: 0 }
                : candidate
            )),
          }
        })
      } else {
        clearedAtSignalRef.current = null
        setResolvedEmptyKey(null)
      }
    } catch (cause) {
      if (
        epoch === requestEpoch.current
        && scopeKeyRef.current === expectedScopeKey
        && capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
        && pendingInteractionCountRef.current > 0
      ) {
        setError(errorMessage(cause))
      }
    }
  }, [activeProfileId, profileGeneration, sessionId, supported])

  useEffect(() => {
    requestEpoch.current += 1
    clearedAtSignalRef.current = null
    setInteractions([])
    setResolvedEmptyKey(null)
    setError(null)
    setMutating(false)
  }, [scopeKey])

  useEffect(() => {
    if (!shouldWatch) {
      if (!supported) {
        setInteractions([])
        setResolvedEmptyKey(null)
      }
      return
    }
    if (pendingInteractionCount === 0 && clearedAtSignalRef.current === signalKey) return
    void refresh()
  }, [active, pendingInteractionCount, refresh, shouldWatch, signalKey, signalSeq, supported])

  useEffect(() => {
    if (!shouldWatch) return
    const subscription = NativeAppState.addEventListener('change', nextState => {
      if (nextState === 'active') void refresh()
    })
    return () => subscription.remove()
  }, [refresh, shouldWatch])

  const respond = useCallback(async (interactionId: string, response: Record<string, JsonValue>) => {
    if (!supported || !activeProfileId) return null
    const connection = client
    const expectedProfileId = activeProfileId
    const expectedGeneration = profileGeneration
    const expectedScopeKey = scopeKeyRef.current
    setMutating(true)
    setError(null)
    try {
      await connection.resolveSessionInteraction(sessionId, interactionId, response)
      if (
        scopeKeyRef.current === expectedScopeKey
        && capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
      ) {
        setInteractions(current => current.filter(item => item.id !== interactionId))
      }
      return null
    } catch (cause) {
      if (
        scopeKeyRef.current === expectedScopeKey
        && capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
      ) {
        setError(errorMessage(cause))
      }
      throw cause
    } finally {
      if (
        scopeKeyRef.current === expectedScopeKey
        && capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
      ) {
        setMutating(false)
        void refresh()
      }
    }
  }, [activeProfileId, profileGeneration, refresh, sessionId, supported])

  const confirmedEmpty = resolvedEmptyKey === watchKey
  const effectiveInteractions = confirmedEmpty
    ? []
    : interactions.length > 0
      ? interactions
      : hydratedInteractions
  const effectivePendingCount = confirmedEmpty ? 0 : pendingInteractionCount

  return <ProviderInteractionShelf
    providerName={interactionProviderLabel(session?.backend)}
    supported={supported}
    busy={mutating}
    error={error}
    sessionId={session?.id ?? null}
    interactions={effectiveInteractions}
    pendingInteractionCount={effectivePendingCount}
    closeTestID="session-requests-close"
    onRetry={refresh}
    onRespond={respond}
  />
}
