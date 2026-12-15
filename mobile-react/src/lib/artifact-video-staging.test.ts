import {
  androidArtifactVideoSource,
  artifactVideoStageCacheKey,
  artifactVideoStageProgress,
  completedArtifactVideoDownload,
  reusableArtifactVideoCache,
} from './artifact-video-staging'

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message)
}

assert(reusableArtifactVideoCache({ exists: true, size: 42 }, 42), 'matching cache should be reused')
assert(!reusableArtifactVideoCache({ exists: true, size: 41 }, 42), 'partial cache must not be reused')
assert(!reusableArtifactVideoCache({ exists: true, isDirectory: true, size: 42 }, 42), 'directory is not a cache file')
assert(!reusableArtifactVideoCache({ exists: true, size: 1 }, null), 'unknown-size cache may be a partial download')
assert(completedArtifactVideoDownload({ exists: true, size: 1 }, null), 'a completed unknown-size response may be used')
assert(!completedArtifactVideoDownload({ exists: true, size: 0 }, null), 'an empty video response is invalid')

assert(artifactVideoStageProgress(25, 100, null) === 0.25, 'response length should drive progress')
assert(artifactVideoStageProgress(25, -1, 50) === 0.5, 'metadata should backstop an absent response length')
assert(artifactVideoStageProgress(125, 100, null) === 1, 'progress should clamp above one')
assert(artifactVideoStageProgress(10, -1, null) === null, 'unknown length should remain indeterminate')

assert(artifactVideoStageCacheKey('server\u0000chat\u0000file') === artifactVideoStageCacheKey('server\u0000chat\u0000file'), 'cache key should be stable')
assert(artifactVideoStageCacheKey('server\u0000chat\u0000file') !== artifactVideoStageCacheKey('other\u0000chat\u0000file'), 'cache key should be server scoped')

const videoClient = {
  serverIdentity: null as string | null,
  validationRevision: 1,
  fileURL: (session: string, file: string) => `https://server.invalid/api/sessions/${session}/files/${file}`,
  authHeaders: () => ({ Authorization: 'Bearer synthetic' }),
}
const source = androidArtifactVideoSource(videoClient, 'session', 'clip')
assert(source.useCaching && source.contentType === 'progressive', 'the player should reuse cached video ranges')
assert(source.uri.split('#')[0] === videoClient.fileURL('session', 'clip'), 'cache scope must not change the network request')
assert(source.headers.Authorization === 'Bearer synthetic' && !source.uri.includes('synthetic'), 'auth stays in headers')
assert(source.uri === androidArtifactVideoSource(videoClient, 'session', 'clip').uri, 'thumbnail and player use the same media key')
assert(source.uri !== androidArtifactVideoSource(videoClient, 'other', 'clip').uri, 'isolate overlapping file IDs')
assert(source.uri !== androidArtifactVideoSource({ ...videoClient }, 'session', 'clip').uri, 'do not share a URL cache between clients')
videoClient.validationRevision++
assert(source.uri !== androidArtifactVideoSource(videoClient, 'session', 'clip').uri, 'revalidation starts a new cache scope')

const validated = { ...videoClient, serverIdentity: 'one', authHeaders: () => ({ 'X-ZenithDock-Token': 'synthetic' }) }
const saved = androidArtifactVideoSource(validated, 'session', 'clip')
const restarted = androidArtifactVideoSource({ ...validated, validationRevision: 0 }, 'session', 'clip')
assert(saved.uri === restarted.uri, 'a verified server can recover cached ranges when a restart resets the validation counter')
validated.validationRevision++
assert(saved.uri === androidArtifactVideoSource(validated, 'session', 'clip').uri, 'reconnecting to the same verified server should reuse clips')
assert(!saved.uri.includes('synthetic') && !saved.uri.includes('one'), 'omit credentials and identity from the local fragment')
assert(saved.uri !== androidArtifactVideoSource({ ...validated, serverIdentity: 'two' }, 'session', 'clip').uri, 'a different server at the same URL must miss')
assert(saved.uri !== androidArtifactVideoSource({ ...validated, authHeaders: () => ({ 'X-ZenithDock-Token': 'changed' }) }, 'session', 'clip').uri, 'rotated credentials must miss')
assert(saved.uri !== androidArtifactVideoSource(validated, 'session', 'other').uri, 'isolate attachments in a chat')
