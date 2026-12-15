import { generateAgentsDockVideoThumbnail } from 'agentsdock-native-video'
import { useEffect, useMemo } from 'react'
import { StyleSheet, View } from 'react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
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
  onThumbnail: (value: { uri: string }) => void
  onFailure: () => void
}) {
  const colors = usePalette()
  const remoteSource = useMemo(
    () => androidArtifactVideoSource(connection.client, connection.sessionId, file.id),
    [connection, connection.client.validationRevision, file.id],
  )
  const source = useAndroidVideoPreview(remoteSource, file.size)

  useEffect(() => {
    if (paused || !source) return
    let active = true
    const request = generateAgentsDockVideoThumbnail(source.uri, source.headers ?? {}, file.size ?? -1)
    void request.result
      .then(uri => { if (active) onThumbnail({ uri }) })
      .catch(() => { if (active) onFailure() })
    return () => {
      active = false
      request.cancel()
    }
  }, [file.size, onFailure, onThumbnail, paused, source])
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
