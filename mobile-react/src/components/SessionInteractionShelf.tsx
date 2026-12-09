import { useCallback, useEffect, useRef, useState } from 'react'
import { AppState as NativeAppState } from 'react-native'
import { errorMessage } from '../lib/format'
import { capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import type { Event, JsonValue, ProviderPendingInteraction } from '../types'
import { ProviderInteractionShelf } from './CodexInteractionShelf'

function interactionProviderLabel(backend: string | null | undefined): string {
  if (backend === 'gemini') return 'Antigravity'
  if (backend === 'cursor') return 'Cursor'
  if (backend === 'codex') return 'Codex'
  if (backend === 'claude') return 'Claude'
  return 'Agent'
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
  const signalSeq = useAppStore(state => latestInteractionSignalSeq(state.snapshots[sessionId]?.events ?? []))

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
  const [mutating, setMutating] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const requestEpoch = useRef(0)
  const scopeKey = `${activeProfileId ?? ''}:${profileGeneration}:${sessionId}`
  const scopeKeyRef = useRef(scopeKey)
  scopeKeyRef.current = scopeKey

  const refresh = useCallback(async () => {
    if (!supported || !activeProfileId) {
      requestEpoch.current += 1
      setInteractions([])
      setError(null)
      return
    }
    const connection = client
    const expectedProfileId = activeProfileId
    const expectedGeneration = profileGeneration
    const expectedScopeKey = scopeKeyRef.current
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
    } catch (cause) {
      if (
        epoch === requestEpoch.current
        && scopeKeyRef.current === expectedScopeKey
        && capturedConnectionIsCurrent(connection, expectedProfileId, expectedGeneration)
        && pendingInteractionCount > 0
      ) {
        setError(errorMessage(cause))
      }
    }
  }, [activeProfileId, pendingInteractionCount, profileGeneration, sessionId, supported])

  useEffect(() => {
    requestEpoch.current += 1
    setInteractions([])
    setError(null)
    setMutating(false)
  }, [scopeKey])

  useEffect(() => {
    if (!shouldWatch) {
      if (!supported) setInteractions([])
      return
    }
    void refresh()
  }, [active, pendingInteractionCount, refresh, shouldWatch, signalSeq, supported])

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

  return <ProviderInteractionShelf
    providerName={interactionProviderLabel(session?.backend)}
    supported={supported}
    busy={mutating}
    error={error}
    sessionId={session?.id ?? null}
    interactions={interactions}
    pendingInteractionCount={pendingInteractionCount}
    closeTestID="session-requests-close"
    onRetry={refresh}
    onRespond={respond}
  />
}
