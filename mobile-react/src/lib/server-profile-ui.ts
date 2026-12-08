import type { Health } from '../types'
import { normalizeServerURL } from './format'
import { defaultProfileName, hubProxyRemoteId, isLoopbackServerURL } from './server-profiles'

export type ServerProfileConnectionState = 'online' | 'degraded' | 'connecting' | 'retrying' | 'offline' | 'cached'

/**
 * Structural view model consumed by the server-profile UI. The mobile store can
 * pass its public profile type directly or adapt differently named fields at
 * the AppShell boundary.
 */
export interface ServerProfileListItem {
  id: string
  name: string
  serverUrl: string
  serverIdentity?: string | null
  hasAccessToken: boolean
  serverSetupComplete: boolean
  connectionState: ServerProfileConnectionState
  cachedUnreadCount: number
  lastConnectionError?: string | null
  serverVersion?: string | null
  /** A hub remote's SSH host; its proxy address is never shown. */
  sshHost?: string | null
  /** A hub remote hidden on the hub: left out of the server picker, marked in Manage Servers. */
  hidden?: boolean
  /** Another address of this server (its LAN address beside Tailscale); the connection uses it once it proves to be this server. */
  secondServerUrl?: string | null
  /** The active connection goes through this profile's second address right now. */
  secondAddressInUse?: boolean
}

export interface ServerProfileDraftValues {
  profileId: string
  name: string
  /** The profile's name when the editor opened: a rename another device made meanwhile is not sent back. */
  openedName: string
  serverUrl: string
  accessToken: string
  clearAccessToken: boolean
  resetServerIdentity: boolean
  /** Hub remotes only: a new SSH host or install dir moves the remote there. */
  sshHost: string
  installDir: string
  secondServerUrl: string
}

export interface ServerProfileTestInput {
  profileId?: string
  serverUrl: string
  accessToken?: string | null
}

export interface ServerConnectionTestResult {
  ok: boolean
  server_identity?: string | null
  version?: string | null
  message?: string | null
}

/** One line of a hub deploy job's log (server/remote_servers.py `DeployJob.log`), without its `at` timestamp - the UI only orders and displays them. */
export interface RemoteDeployProgressEntry {
  phase: string
  message: string
  /** An Update & redeploy all line about one server (the remote's id on the hub, or "hub"); the message names the server too. */
  server?: string
}

/**
 * The lines the Servers sheet shows under Update & redeploy all, with `entry` added. An update that redeploys
 * remotes at once names each line's server: every server keeps one line, its latest, so a server with many lines
 * does not push the others out. A server's last line is the hub's "Finished." or "Failed: …" (phase `failed`),
 * written as soon as that server has ended. Lines that name no server (an earlier hub's, or the job's own
 * restart milestones) stay at the top, keeping the last six, so a pre-restart `hub` build line does not pin
 * later `hub: Updating …` lines above "Restarting the hub…" and "The hub restarted.".
 */
export function withDeployProgress(lines: RemoteDeployProgressEntry[], entry: RemoteDeployProgressEntry): RemoteDeployProgressEntry[] {
  if (!entry.server) return [...lines.filter(line => !line.server).slice(-5), entry, ...lines.filter(line => line.server)]
  return lines.some(line => line.server === entry.server) ? lines.map(line => line.server === entry.server ? entry : line) : [...lines, entry]
}

export interface UpdateServerProfileInput {
  name?: string
  serverUrl?: string
  /** Undefined preserves the stored credential; null removes it. */
  accessToken?: string | null
  /** Identity returned by the successful test for this exact connection edit. */
  serverIdentity?: string
  resetServerIdentity?: boolean
  /** Null removes it. Needs no connection test: it proves itself before any token goes there. */
  secondServerUrl?: string | null
}

export type ServerProfileEditorInitialMode = 'manage' | 'edit-active'

export function editServerProfileDraft(profile: ServerProfileListItem): ServerProfileDraftValues {
  // The first-launch placeholder still points at 127.0.0.1; blank fields show
  // the hub placeholders instead of asking the user to edit the loopback address.
  const configured = profile.serverSetupComplete
  return {
    profileId: profile.id,
    name: configured ? profile.name : '',
    openedName: profile.name,
    serverUrl: configured ? profile.serverUrl : '',
    // Never place a saved credential back in React state. Blank means preserve.
    accessToken: '',
    clearAccessToken: false,
    resetServerIdentity: false,
    sshHost: profile.sshHost ?? '',
    installDir: '',
    secondServerUrl: profile.secondServerUrl ?? '',
  }
}

export function initialServerProfileDraft(
  mode: ServerProfileEditorInitialMode,
  profiles: readonly ServerProfileListItem[],
  activeProfileId: string | null,
): ServerProfileDraftValues | null {
  if (mode !== 'edit-active') return null
  const active = profiles.find(profile => profile.id === activeProfileId)
  return active ? editServerProfileDraft(active) : null
}

export function serverProfileHost(serverUrl: string): string | null {
  const clean = serverUrl.trim()
  if (!clean) return null
  if (isLoopbackServerURL(clean)) return 'Local'
  try {
    const parsed = new URL(/^https?:\/\//i.test(clean) ? clean : `http://${clean}`)
    return parsed.host || null
  } catch {
    return null
  }
}

/** Profiles saved under their bare loopback address read as "local" everywhere. */
export function displayServerProfileName(profile: Pick<ServerProfileListItem, 'name' | 'serverUrl'>): string {
  const name = profile.name.trim()
  if (!isLoopbackServerURL(profile.serverUrl)) return name
  return /^(?:localhost|127\.\d{1,3}\.\d{1,3}\.\d{1,3}|\[?::1\]?)(?::\d+)?$/i.test(name) ? 'local' : name
}

export function profileHostSubtitle(profile: Pick<ServerProfileListItem, 'name' | 'serverUrl' | 'serverIdentity' | 'sshHost'>): string | null {
  // A hub remote reads as the SSH host the hub reaches it by, never as the hub's proxy address.
  const host = hubProxyRemoteId(profile.serverUrl) !== null ? profile.sshHost || null : serverProfileHost(profile.serverUrl)
  if (!host) return null
  const normalizedHost = host.toLocaleLowerCase()
  if (displayServerProfileName(profile).toLocaleLowerCase() === normalizedHost) return null
  if (profile.name.trim().toLocaleLowerCase() === normalizedHost) return null
  if (profile.serverIdentity?.trim().toLocaleLowerCase() === normalizedHost) return null
  return host
}

export function connectionStateLabel(state: ServerProfileConnectionState): string {
  if (state === 'online') return 'Online'
  if (state === 'degraded') return 'Degraded'
  if (state === 'connecting') return 'Connecting'
  if (state === 'retrying') return 'Retrying'
  if (state === 'offline') return 'Offline'
  return 'Cached'
}

const AUTHENTICATION_ERROR = /\b(?:401|403|unauthori[sz]ed|forbidden|authentication|access token|bad token|invalid token)\b/i

/**
 * Store selector: the notice to show in place of an "Update AgentsServer" message while the active
 * server has no health report (before its first check answers, or after it stops answering). A missing
 * report says nothing about the server's version. Null once a report exists, and for a server the app
 * refused as too old ("Server upgrade required", raised by the store's health checks): that one does
 * need an update.
 */
export function selectConnectionNotice(state: {
  health: Health | null
  activeProfileId: string | null
  profiles: readonly Pick<ServerProfileListItem, 'id' | 'connectionState' | 'lastConnectionError'>[]
}): string | null {
  const profile = state.profiles.find(candidate => candidate.id === state.activeProfileId)
  const error = profile?.lastConnectionError ?? ''
  if (state.health || error.startsWith('Server upgrade required')) return null
  // The server list's wording after a failed check; a server without one has not answered yet.
  const label = profile?.connectionState !== 'offline' && profile?.connectionState !== 'retrying'
    ? connectionStateLabel('connecting')
    : AUTHENTICATION_ERROR.test(error) ? 'Authentication required' : connectionStateLabel(profile.connectionState)
  return `${label}. Available once this AgentsServer is connected.`
}

export function profileConnectionLabel(profile: Pick<ServerProfileListItem, 'connectionState' | 'lastConnectionError'>): string {
  if (profile.lastConnectionError && AUTHENTICATION_ERROR.test(profile.lastConnectionError)) {
    return 'Authentication required'
  }
  const label = connectionStateLabel(profile.connectionState)
  return profile.lastConnectionError ? `${label}: ${profile.lastConnectionError}` : label
}

export function unreadCountLabel(count: number): string {
  return count > 99 ? '99+' : String(Math.max(0, count))
}

export function findProfileByIdentity(
  profiles: readonly ServerProfileListItem[],
  serverIdentity?: string | null,
  excludeProfileId?: string | null,
): ServerProfileListItem | null {
  if (!serverIdentity) return null
  return profiles.find(profile => profile.id !== excludeProfileId && profile.serverIdentity === serverIdentity) ?? null
}

export function draftAccessToken(draft: Pick<ServerProfileDraftValues, 'accessToken' | 'clearAccessToken'>): string | null | undefined {
  if (draft.clearAccessToken) return null
  return draft.accessToken.trim() ? draft.accessToken : undefined
}

export function buildUpdateServerProfileInput(
  profile: ServerProfileListItem,
  draft: ServerProfileDraftValues,
  testedServerIdentity?: string | null,
): UpdateServerProfileInput {
  const patch: UpdateServerProfileInput = {}
  const serverUrl = normalizeServerURL(draft.serverUrl)
  // A blank name derives from the new address, so the first-launch
  // placeholder does not keep its "127.0.0.1" name after the hub is entered.
  const name = draft.name.trim() || defaultProfileName(serverUrl)
  const accessToken = draftAccessToken(draft)
  if (name !== profile.name) patch.name = name
  if (serverUrl !== profile.serverUrl) patch.serverUrl = serverUrl
  if (accessToken !== undefined) patch.accessToken = accessToken
  if (draft.resetServerIdentity) patch.resetServerIdentity = true
  const secondServerUrl = draft.secondServerUrl.trim() ? normalizeServerURL(draft.secondServerUrl) : null
  if (secondServerUrl !== (profile.secondServerUrl ?? null)) patch.secondServerUrl = secondServerUrl
  const changesConnection = patch.serverUrl !== undefined || patch.accessToken !== undefined || patch.resetServerIdentity === true
  const identity = testedServerIdentity?.trim()
  if (changesConnection && identity) patch.serverIdentity = identity
  return patch
}

export function requiresIdentityResetConfirmation(profile: Pick<ServerProfileListItem, 'serverIdentity' | 'lastConnectionError'>): boolean {
  return Boolean(profile.serverIdentity && /server identity (?:changed|mismatch)/i.test(profile.lastConnectionError ?? ''))
}
