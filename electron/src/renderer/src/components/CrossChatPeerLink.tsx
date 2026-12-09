import type { ReactNode } from 'react'
import { t } from '@shared/i18n'
import type { WorkspaceProfileScope } from '@shared/types'
import { useAppStore } from '../store/app-store'

/** Navigation only: never resolve a display name into a route or read mail. */
export function CrossChatPeerLink({ peerId, sessionId, profileScope, children }: {
  peerId: string | null | undefined; sessionId: string; profileScope: WorkspaceProfileScope | null; children: ReactNode
}) {
  const targetId = peerId?.trim() ?? ''
  const isCrossServerKey = targetId.includes('/') || targetId.startsWith('cross_server:')
  const remotePeer = (() => {
    if (!isCrossServerKey) return null
    if (targetId.startsWith('cross_server:')) {
      const rest = targetId.slice('cross_server:'.length)
      const separator = rest.lastIndexOf(':')
      if (separator <= 0 || separator >= rest.length - 1) return null
      const serverIdentity = rest.slice(0, separator).trim()
      const remoteSessionId = rest.slice(separator + 1).trim()
      return serverIdentity && remoteSessionId ? { serverIdentity, sessionId: remoteSessionId } : null
    }
    const slash = targetId.indexOf('/')
    if (slash <= 0 || slash >= targetId.length - 1) return null
    const serverIdentity = targetId.slice(0, slash).trim()
    const remoteSessionId = targetId.slice(slash + 1).trim()
    return serverIdentity && remoteSessionId ? { serverIdentity, sessionId: remoteSessionId } : null
  })()
  const remoteProfileId = useAppStore(state => (
    remotePeer
      ? state.profiles.find(profile => profile.serverIdentity?.trim() === remotePeer.serverIdentity)?.id ?? null
      : null
  ))
  const activeProfileId = useAppStore(state => state.activeProfileId)
  if (
    window.agentsDock.sharedChat
    || !targetId
    || (isCrossServerKey
      ? (!remotePeer || !remoteProfileId || (remoteProfileId === activeProfileId && remotePeer.sessionId === sessionId))
      : targetId === sessionId)
  ) return <strong>{children}</strong>
  const scopeCurrent = () => {
    const state = useAppStore.getState()
    return profileScope && state.activeProfileId === profileScope.profileId
      && state.profileGeneration === profileScope.profileGeneration
      && (state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null) === profileScope.serverIdentity
  }
  const open = async () => {
    if (!scopeCurrent()) return
    const state = useAppStore.getState()
    if (remotePeer) {
      const targetProfile = state.profiles.find(profile => profile.serverIdentity?.trim() === remotePeer.serverIdentity)
      if (!targetProfile) {
        state.setError(t('teamNetwork.shell.chatUnavailable'))
        return
      }
      if (targetProfile.id !== state.activeProfileId) {
        try {
          const switched = await state.switchServer(targetProfile.id)
          if (!switched) return
        } catch {
          useAppStore.getState().setError(t('teamNetwork.shell.chatOpenFailed'))
          return
        }
      }
      const current = useAppStore.getState()
      if (current.activeProfileId !== targetProfile.id || current.switchingProfileId) return
      const currentProfile = current.profiles.find(profile => profile.id === targetProfile.id)
      const currentIdentity = currentProfile?.serverIdentity?.trim() || current.health?.server_identity?.trim() || null
      if (currentIdentity !== remotePeer.serverIdentity) return
      if (!current.sessions.some(session => session.id === remotePeer.sessionId)) {
        current.setError(t('teamNetwork.shell.chatUnavailable'))
        return
      }
      try { await current.selectSession(remotePeer.sessionId) }
      catch {
        const after = useAppStore.getState()
        if (after.activeProfileId === targetProfile.id && !after.switchingProfileId) after.setError(t('teamNetwork.shell.chatOpenFailed'))
      }
      return
    }
    if (!state.sessions.some(session => session.id === targetId)) {
      state.setError(t('teamNetwork.shell.chatUnavailable'))
      return
    }
    try { await state.selectSession(targetId) }
    catch { if (scopeCurrent()) useAppStore.getState().setError(t('teamNetwork.shell.chatOpenFailed')) }
  }
  return <button type="button" className="cross-chat-peer-link" title={t('emergency.openChat')}
    onClick={() => void open()}>{children}</button>
}
