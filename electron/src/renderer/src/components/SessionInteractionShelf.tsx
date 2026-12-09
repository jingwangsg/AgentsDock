import { useCallback, useEffect, useRef, useState } from 'react'
import type { JsonValue, ProviderPendingInteraction, Session } from '@shared/types'
import { isImportedHistoryRecord, isImportedProviderControlMetadata } from '@shared/provider-origin'
import { useAppStore } from '../store/app-store'
import { errorMessage } from '../lib/provider-runtime'
import { ProviderInteractionShelf } from './CodexInteractionShelf'
import './CodexControls.css'

function interactionProviderLabel(backend: string | null | undefined): string {
  if (backend === 'gemini') return 'Antigravity'
  if (backend === 'cursor') return 'Cursor'
  if (backend === 'opencode') return 'OpenCode'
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
    auto_resolution_ms: typeof record.auto_resolution_ms === 'number' ? record.auto_resolution_ms : null
  }
}

export function SessionInteractionShelf({ session: propSession }: { session?: Session | null } = {}) {
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const connected = useAppStore(state => state.connected)
  const selectedSession = useAppStore(state => (
    propSession !== undefined
      ? null
      : state.sessions.find(candidate => candidate.id === state.selectedSessionId) ?? null
  ))
  const session = propSession !== undefined ? propSession : selectedSession
  const active = useAppStore(state => Boolean(session && state.activeSessionIds.has(session.id)))
  const supported = Boolean(
    session
    && session.backend !== 'codex'
    && session.backend !== 'claude'
    && typeof window.agentsDock?.sessions?.interactions === 'function'
    && typeof window.agentsDock?.sessions?.resolveInteraction === 'function'
  )

  const [interactions, setInteractions] = useState<ProviderPendingInteraction[]>([])
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const requestEpoch = useRef(0)
  const sessionIdRef = useRef(session?.id)
  sessionIdRef.current = session?.id

  const refresh = useCallback(async () => {
    const sessionId = session?.id
    const api = window.agentsDock?.sessions?.interactions
    if (!supported || !sessionId || !api) {
      setInteractions([])
      setError(null)
      return
    }
    const epoch = ++requestEpoch.current
    try {
      const result = await api(sessionId)
      if (epoch !== requestEpoch.current || sessionIdRef.current !== sessionId) return
      const next = Array.isArray(result?.pending_interactions) ? result.pending_interactions : []
      setInteractions(next)
      setError(null)
    } catch {
      // Older servers without /api/sessions/:id/interactions return 404; ignore quietly
      // unless an active interaction was already shown.
    }
  }, [session?.id, supported])

  const needsAction = Boolean(
    session?.needs_user_action || (session?.pending_interaction_count ?? 0) > 0
  )

  useEffect(() => {
    requestEpoch.current += 1
    setInteractions([])
    setError(null)
    setBusy(false)
  }, [activeProfileId, profileGeneration, session?.id, supported])

  useEffect(() => {
    if (supported && connected && (needsAction || active)) void refresh()
  }, [active, connected, needsAction, refresh, supported])

  useEffect(() => {
    if (!supported || !session?.id || !window.agentsDock?.events?.on) return
    const sessionId = session.id
    const unsubscribeEvent = window.agentsDock.events.on('server:event', payload => {
      if (
        payload.profileId !== activeProfileId
        || payload.profileGeneration !== profileGeneration
        || payload.event.session_id !== sessionId
        || isImportedProviderControlMetadata(payload.event)
        || isImportedHistoryRecord(payload.event)
      ) return
      const evType = payload.event.type
      if (evType.endsWith('_interaction_requested')) {
        const parsed = parsePendingInteraction(payload.event.interaction, sessionId)
        if (parsed) {
          setInteractions(current => (
            current.some(item => item.id === parsed.id) ? current : [...current, parsed]
          ))
        }
        void refresh()
      } else if (evType.endsWith('_interaction_resolved')) {
        const resolvedId = typeof payload.event.interaction_id === 'string' ? payload.event.interaction_id : ''
        if (resolvedId) {
          setInteractions(current => current.filter(item => item.id !== resolvedId))
        }
        void refresh()
      } else if (evType === 'turn_finished' || evType === 'turn_stopped' || evType === 'error') {
        void refresh()
      }
    })
    const unsubscribeSessions = window.agentsDock.events.on('server:sessions', payload => {
      if (
        payload.profileId !== activeProfileId
        || payload.profileGeneration !== profileGeneration
      ) return
      const updated = payload.sessions.find(candidate => candidate.id === sessionId)
      if (!updated) return
      if (updated.needs_user_action || (updated.pending_interaction_count ?? 0) > 0) {
        void refresh()
      }
    })
    return () => {
      unsubscribeEvent()
      unsubscribeSessions()
    }
  }, [activeProfileId, profileGeneration, refresh, session?.id, supported])

  if (!supported || !session || interactions.length === 0) return null

  return <ProviderInteractionShelf
    providerName={interactionProviderLabel(session.backend)}
    sessionId={session.id}
    interactions={interactions}
    error={error}
    busy={busy}
    onRespond={async (interaction, response) => {
      const resolve = window.agentsDock?.sessions?.resolveInteraction
      if (!resolve) throw new Error('This AgentsDock build cannot resolve provider questions.')
      setBusy(true)
      setError(null)
      try {
        await resolve(session.id, interaction.id, response)
        setInteractions(current => current.filter(item => item.id !== interaction.id))
        await refresh()
      } catch (cause) {
        setError(errorMessage(cause))
        throw cause
      } finally {
        setBusy(false)
      }
    }}
  />
}
