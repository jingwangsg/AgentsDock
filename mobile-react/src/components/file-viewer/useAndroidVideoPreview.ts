import { Directory, File, Paths } from 'expo-file-system'
import { useEffect, useState } from 'react'
import { Platform } from 'react-native'
import { reusableArtifactVideoCache } from '../../lib/artifact-video-staging'
import type { ArtifactPlatformVideoSource } from './ArtifactPlatformVideoPlayer'

// Media3 and Android's frame retriever issue independent range requests. For
// short clips a single native download is cheaper than probing both ends twice.
const MAX_CLIP_BYTES = 4 * 1024 * 1024
const MAX_CLIPS = 8
const clips = new Map<string, {
  users: number
  controller: AbortController
  ready: Promise<File>
  file?: File
}>()
let directory: Directory | undefined
let sequence = 0

function discard(file: File) {
  try { if (file.exists) file.delete() } catch { /* Android can reclaim cache files independently. */ }
}

async function downloadClip(source: ArtifactPlatformVideoSource, size: number, controller: AbortController) {
  if (!directory) {
    // Client scopes are ephemeral. Expo's Android overwrite cannot replace a
    // nonempty directory, so clear the previous process's clips explicitly.
    const dir = new Directory(Paths.cache, 'agentsdock-video-previews')
    dir.create({ idempotent: true })
    for (const previous of dir.list()) if (previous instanceof File) discard(previous)
    directory = dir
  }
  const file = new File(directory, `${++sequence}.mp4`)
  const timer = setTimeout(() => controller.abort(), 30_000)
  try {
    await File.downloadFileAsync(source.uri.split('#')[0], file, {
      headers: source.headers,
      signal: controller.signal,
      onProgress: ({ bytesWritten }) => { if (bytesWritten > size) controller.abort() },
    })
    if (controller.signal.aborted || !reusableArtifactVideoCache(file, size)) throw new Error('Incomplete clip')
    return file
  } catch (error) {
    discard(file)
    throw error
  } finally {
    clearTimeout(timer)
  }
}

export function useAndroidVideoPreview(source: ArtifactPlatformVideoSource | null, size?: number | null) {
  const clip = Platform.OS === 'android' && size != null && Number.isSafeInteger(size) && size > 0 && size <= MAX_CLIP_BYTES ? source : null
  const [prepared, setPrepared] = useState<{ source: ArtifactPlatformVideoSource; value: ArtifactPlatformVideoSource }>()
  useEffect(() => {
    if (!clip || !size) return
    const key = clip.uri
    let entry = clips.get(key)
    if (!entry || (entry.file && !reusableArtifactVideoCache(entry.file, size))) {
      if (entry?.file && !entry.users) discard(entry.file)
      const controller = new AbortController()
      entry = { users: 0, controller, ready: downloadClip(clip, size, controller) }
    }
    clips.delete(key)
    clips.set(key, entry)
    entry.users++
    let active = true
    entry.ready.then(file => {
      entry.file = file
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
        if (!entry.users && !entry.file && clips.get(key) === entry) {
          clips.delete(key)
          entry.controller.abort()
        }
        for (const [uri, older] of clips) {
          if (clips.size <= MAX_CLIPS) break
          if (older.users || !older.file) continue
          clips.delete(uri)
          discard(older.file)
        }
      })
    }
  }, [clip, size])
  if (!clip) return source
  return prepared?.source === clip ? prepared.value : undefined
}
