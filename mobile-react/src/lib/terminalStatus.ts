import { useSyncExternalStore } from 'react'

/**
 * What a terminal tab's shell reported about itself; it lives only in this app run. Port of
 * electron/src/renderer/src/lib/terminal-status.ts. The last report stays after a tab stops being kept, so
 * the chat list keeps naming it; the next attach's replay brings it up to date.
 */
interface TerminalStatus {
  /** OSC 0/2 window title. */
  title: string | null
  /** OSC 7 working directory. */
  cwd: string | null
  /** The shell rang the bell while the tab was hidden or the app was not in front. */
  bell: boolean
}

const EMPTY: TerminalStatus = { title: null, cwd: null, bell: false }
const statuses = new Map<string, TerminalStatus>()
const listeners = new Map<string, Set<() => void>>()

export function updateTerminalStatus(surfaceId: string, patch: Partial<TerminalStatus>): void {
  const current = statuses.get(surfaceId) ?? EMPTY
  if (Object.entries(patch).every(([key, value]) => current[key as keyof TerminalStatus] === value)) return
  statuses.set(surfaceId, { ...current, ...patch })
  for (const listener of listeners.get(surfaceId) ?? []) listener()
}

export function clearTerminalStatus(surfaceId: string): void {
  if (!statuses.delete(surfaceId)) return
  for (const listener of listeners.get(surfaceId) ?? []) listener()
}

export function clearAllTerminalStatuses(): void {
  if (!statuses.size) return
  const keys = [...statuses.keys()]
  statuses.clear()
  for (const key of keys) {
    for (const listener of listeners.get(key) ?? []) listener()
  }
}

// Per-profile ephemeral UI state for terminal tabs (zoom and exited state), scoped by profile ID so
// switching servers never leaks zoom or exited status across profiles with matching tab IDs.
const fontZooms = new Map<string, number>()
const exitedTerminals = new Set<string>()

function profileScopedKey(profileId: string | null, surfaceId: string): string {
  return `${encodeURIComponent(profileId ?? 'none')}:${surfaceId}`
}

export function getTerminalFontZoom(profileId: string | null, surfaceId: string): number {
  return fontZooms.get(profileScopedKey(profileId, surfaceId)) ?? 0
}

export function setTerminalFontZoom(profileId: string | null, surfaceId: string, zoom: number): void {
  const key = profileScopedKey(profileId, surfaceId)
  if (zoom === 0) fontZooms.delete(key)
  else fontZooms.set(key, zoom)
}

export function isTerminalExited(profileId: string | null, surfaceId: string): boolean {
  return exitedTerminals.has(profileScopedKey(profileId, surfaceId))
}

export function setTerminalExited(profileId: string | null, surfaceId: string, exited: boolean): void {
  const key = profileScopedKey(profileId, surfaceId)
  if (exited) exitedTerminals.add(key)
  else exitedTerminals.delete(key)
}

export function clearTerminalTabRuntime(profileId: string | null, surfaceId: string): void {
  const key = profileScopedKey(profileId, surfaceId)
  fontZooms.delete(key)
  exitedTerminals.delete(key)
  clearTerminalStatus(surfaceId)
}

export function clearProfileTerminalRuntime(profileId: string | null): void {
  const prefix = `${encodeURIComponent(profileId ?? 'none')}:`
  for (const key of [...fontZooms.keys()]) {
    if (key.startsWith(prefix)) fontZooms.delete(key)
  }
  for (const key of [...exitedTerminals]) {
    if (key.startsWith(prefix)) exitedTerminals.delete(key)
  }
}

export function useTerminalStatus(surfaceId: string): TerminalStatus {
  return useSyncExternalStore(
    listener => {
      const set = listeners.get(surfaceId) ?? new Set()
      listeners.set(surfaceId, set.add(listener))
      return () => {
        set.delete(listener)
        if (!set.size) listeners.delete(surfaceId)
      }
    },
    () => statuses.get(surfaceId) ?? EMPTY,
  )
}
