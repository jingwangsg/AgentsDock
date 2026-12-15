import { Directory, File, Paths } from 'expo-file-system'
import { useEffect, useState } from 'react'
import { Platform } from 'react-native'
import { artifactVideoStageCacheKey, reusableArtifactVideoCache } from '../../lib/artifact-video-staging'
import type { ArtifactPlatformVideoSource } from './ArtifactPlatformVideoPlayer'

// One bounded download can serve a short clip's first frame and playback
// even if the viewer opens before the tile has finished.
const MAX_CLIP_BYTES = 4 * 1024 * 1024
const MAX_CLIPS = 32
const clips = new Map<string, {
  users: number
  controller: AbortController
  ready: Promise<File>
}>()
let sequence = 0

function discard(file: File) {
  try { if (file.exists) file.delete() } catch { /* Android can reclaim cache files independently. */ }
}

async function downloadClip(source: ArtifactPlatformVideoSource, name: string, size: number, controller: AbortController) {
  const directory = new Directory(Paths.cache, 'agentsdock-video-previews')
  directory.create({ idempotent: true })
  const cached = new File(directory, name)
  if (reusableArtifactVideoCache(cached, size)) return cached
  discard(cached)
  if (!sequence) {
    for (const item of directory.list()) {
      if (item instanceof File && !/^[a-f0-9]{16}\.mp4$/.test(item.name)) discard(item)
    }
  }
  const file = new File(directory, `${++sequence}.part`)
  const timer = setTimeout(() => controller.abort(), 30_000)
  try {
    await File.downloadFileAsync(source.uri.split('#')[0], file, {
      headers: source.headers,
      signal: controller.signal,
      onProgress: ({ bytesWritten }) => { if (bytesWritten > size) controller.abort() },
    })
    if (controller.signal.aborted || !reusableArtifactVideoCache(file, size)) throw new Error('Incomplete clip')
    file.rename(name)
  } catch (error) {
    discard(file)
    throw error
  } finally {
    clearTimeout(timer)
  }
  try {
    const files = directory.list().filter((item): item is File => item instanceof File && item.name.endsWith('.mp4'))
    let excess = files.length - MAX_CLIPS
    if (excess > 0) {
      const idle = files.filter(item => !clips.has(item.name)).map(item => ({ item, time: item.modificationTime ?? 0 }))
      for (const { item } of idle.sort((a, b) => a.time - b.time)) {
        discard(item)
        if (--excess === 0) break
      }
    }
  } catch { /* A failed trim must not send the player back to the network. */ }
  return file
}

export function useAndroidVideoPreview(source: ArtifactPlatformVideoSource | null, size?: number | null) {
  const clip = Platform.OS === 'android' && size != null && Number.isSafeInteger(size) && size > 0 && size <= MAX_CLIP_BYTES ? source : null
  const [prepared, setPrepared] = useState<{ source: ArtifactPlatformVideoSource; value: ArtifactPlatformVideoSource }>()
  useEffect(() => {
    if (!clip || !size) return
    const key = `${artifactVideoStageCacheKey(clip.uri)}.mp4`
    let entry = clips.get(key)
    if (!entry) {
      const controller = new AbortController()
      entry = { users: 0, controller, ready: downloadClip(clip, key, size, controller) }
      clips.set(key, entry)
    }
    entry.users++
    let active = true
    entry.ready.then(file => {
      if (active) setPrepared({ source: clip, value: { uri: file.uri } })
    }, () => {
      if (clips.get(key) === entry) clips.delete(key)
      // Storage pressure or stale size metadata must not prevent streaming.
      if (active) setPrepared({ source: clip, value: clip })
    })
    return () => {
      active = false
      entry.users--
      // A viewer can take over its tile's in-flight read in the same commit.
      queueMicrotask(() => {
        if (!entry.users && clips.get(key) === entry) {
          clips.delete(key)
          entry.controller.abort()
        }
      })
    }
  }, [clip, size])
  if (!clip) return source
  return prepared?.source === clip ? prepared.value : undefined
}
