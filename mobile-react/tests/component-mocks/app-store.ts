import { create } from 'zustand'
import type { AgentServerClient } from '../../src/api/AgentServerClient'
import type { useAppStore as ProductionStore } from '../../src/store/useAppStore'

type AppState = ReturnType<typeof ProductionStore.getState>

function initialState(): AppState {
  return {
    activeProfileId: 'profile-a',
    profileGeneration: 1,
    validationRevision: 0,
    connected: true,
    connecting: false,
    workspaceAdopting: false,
    health: null,
    sessions: [],
    groupChats: [],
    snapshots: {},
    uploads: {},
    activeSessionIds: new Set<string>(),
    fontScale: 1,
    loadBlobText: async () => ({ text: '', truncated: false }),
    addExistingUploads: (files, expectedGeneration, expectedSessionId) => {
      const state = useAppStore.getState()
      const sid = expectedSessionId ?? state.selectedSessionId
      if (!sid) return false
      if (expectedGeneration !== undefined && state.profileGeneration !== expectedGeneration) return false
      if (expectedSessionId !== undefined && state.selectedSessionId !== expectedSessionId) return false
      if (files.length === 0) return true
      const current = state.uploads[sid] ?? []
      const seen = new Set(current.map(item => item.id))
      const added = files.filter(item => {
        if (!item?.id || seen.has(item.id)) return false
        seen.add(item.id)
        return true
      })
      if (added.length > 0) {
        useAppStore.setState({ uploads: { ...state.uploads, [sid]: [...current, ...added] } })
      }
      return true
    },
  } as AppState
}

export const useAppStore = create<AppState>(() => initialState())
export let client = { isValidated: true } as AgentServerClient

export function resetComponentStore(state: Partial<AppState> = {}): void {
  useAppStore.setState({ ...initialState(), ...state }, true)
}

export function noteUserScroll(): void {}

/** The production attachment source and cache key, over this mock's client. */
export function attachmentCacheKey(sessionId: string, fileId: string): string {
  return `test-server/${sessionId}/${fileId}`
}

export function attachmentImageSource(connection: AgentServerClient, sessionId: string, fileId: string) {
  return { uri: connection.fileURL(sessionId, fileId), headers: connection.authHeaders(), cacheKey: attachmentCacheKey(sessionId, fileId) }
}

/** The production fence evaluated against this mock's state and client. */
export function capturedConnectionIsCurrent(connection: AgentServerClient, profileId: string | null, generation: number): boolean {
  const state = useAppStore.getState()
  return client === connection
    && connection.isValidated
    && state.activeProfileId === profileId
    && state.profileGeneration === generation
    && state.connected
    && !state.connecting
    && !state.switchingProfileId
}

/** Replace the selected connection, preserving production identity semantics. */
export function setTestClient(next: Partial<AgentServerClient> = {}): AgentServerClient {
  client = { isValidated: true, ...next } as AgentServerClient
  return client
}
