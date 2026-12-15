import { useEvent } from 'expo'
import { useEffect, useMemo } from 'react'
import { StyleSheet, View } from 'react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
import { useVideoPlayer, type VideoThumbnail } from 'expo-video'
import type { AgentServerClient } from '../api/AgentServerClient'
import { androidArtifactVideoSource } from '../lib/artifact-video-staging'
import { usePalette } from '../theme'
import type { AgentFile } from '../types'
import { useAndroidVideoPreview } from './file-viewer/useAndroidVideoPreview'

interface VideoThumbnailConnection {
  readonly client: AgentServerClient
  readonly sessionId: string
}

export function VideoThumbnailLoader({ file, connection, paused, onThumbnail, onFailure }: {
  file: AgentFile
  connection: VideoThumbnailConnection
  paused: boolean
  onThumbnail: (value: VideoThumbnail) => void
  onFailure: () => void
}) {
  const colors = usePalette()
  const remoteSource = useMemo(
    () => androidArtifactVideoSource(connection.client, connection.sessionId, file.id),
    [connection, connection.client.validationRevision, file.id],
  )
  const clip = useAndroidVideoPreview(remoteSource, file.size)
  const source = paused ? null : clip ?? null
  const player = useVideoPlayer(source, value => {
    value.muted = true
    value.timeUpdateEventInterval = 0
    value.keepScreenOnWhilePlaying = false
    value.staysActiveInBackground = false
    value.showNowPlayingNotification = false
    value.allowsExternalPlayback = false
    value.bufferOptions = { preferredForwardBufferDuration: 2, waitsToMinimizeStalling: false, minBufferForPlayback: 0.5 }
  })
  const { status } = useEvent(player, 'statusChange', { status: player.status })

  useEffect(() => {
    if (!source) return
    if (status === 'error') {
      onFailure()
      return
    }
    if (status !== 'readyToPlay') return
    let active = true
    const requestedTime = Math.min(0.5, Math.max(0, player.duration * 0.05))
    void player.generateThumbnailsAsync(requestedTime, { maxWidth: 320, maxHeight: 180 })
      .then(values => {
        if (!active) return
        if (values[0]) onThumbnail(values[0])
        else onFailure()
      })
      .catch(() => { if (active) onFailure() })
    return () => { active = false }
  }, [onFailure, onThumbnail, player, source, status])
  useEffect(() => {
    if (paused) return
    const timeout = setTimeout(onFailure, 8_000)
    return () => clearTimeout(timeout)
  }, [onFailure, paused])

  return <View style={[styles.loading, { backgroundColor: colors.surface }]}><ActivityIndicator color={colors.muted} /></View>
}

const styles = StyleSheet.create({
  loading: { flex: 1, alignItems: 'center', justifyContent: 'center' },
})
