import assert from 'node:assert/strict'
import { test } from 'node:test'
import { File, Paths } from 'expo-file-system'
import { Platform } from 'react-native'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { useAndroidVideoPreview } from '../src/components/file-viewer/useAndroidVideoPreview'
import { artifactVideoStageCacheKey } from '../src/lib/artifact-video-staging'

test('Android shares a small clip between the thumbnail and player, checks its bytes, and streams larger files', async t => {
  const os = Platform.OS
  Object.assign(Platform, { OS: 'android' })
  const download = File.downloadFileAsync
  let view: ReactTestRenderer
  t.after(async () => {
    await act(async () => view?.unmount())
    Object.assign(Platform, { OS: os })
    File.downloadFileAsync = download
  })

  const clip = { uri: 'https://example.invalid/clip#scope-1', headers: { Authorization: 'test' }, useCaching: true }
  const pending: Array<{ file: File; signal?: AbortSignal; finish: (data: string) => void }> = []
  File.downloadFileAsync = (url, destination, options) => new Promise((resolve, reject) => {
    assert.equal(url, 'https://example.invalid/clip')
    assert.deepEqual(options?.headers, clip.headers)
    assert(destination instanceof File)
    options?.signal?.addEventListener('abort', () => reject(new Error('Download cancelled')))
    pending.push({ file: destination, signal: options?.signal, finish(data) { destination.write(data); resolve(destination) } })
  })
  const sources: Array<ReturnType<typeof useAndroidVideoPreview>> = []
  const earlier = { ...clip, uri: 'https://example.invalid/clip#scope-0' }
  const saved = new File(Paths.cache, 'agentsdock-video-previews', `${artifactVideoStageCacheKey(earlier.uri)}.mp4`)
  saved.write('old!')
  const partial = new File(Paths.cache, 'agentsdock-video-previews', `${artifactVideoStageCacheKey(clip.uri)}.mp4`)
  partial.write('12')
  function Reader({ id, size, source = clip }: { id: number; size: number | undefined; source?: typeof clip }) {
    sources[id] = useAndroidVideoPreview(source, size)
    return null
  }
  await act(async () => { view = create(<Reader id={7} source={earlier} size={4} />) })
  assert.deepEqual(sources[7], { uri: saved.uri }, 'a complete clip from the previous process needs no network')
  assert.equal(pending.length, 0)
  await act(async () => { view.update(<Reader id={0} size={4} />) })
  assert.equal(sources[0], undefined)
  assert.equal(partial.exists, false, 'a stale partial is never reused')
  await act(async () => { view.update(<><Reader id={0} size={4} /><Reader id={1} size={4} /></>) })
  assert.equal(pending.length, 1)
  assert.match(pending[0].file.uri, /\.part$/, 'an interrupted transfer is never mistaken for a complete clip')
  await act(async () => pending[0].finish('abcd'))
  assert.equal(pending[0].file.uri, partial.uri)
  assert.deepEqual(sources[0], { uri: pending[0].file.uri })
  assert.deepEqual(sources[1], sources[0])
  await act(async () => { view.update(null) })
  await act(async () => { view.update(<Reader id={2} size={4} />) })
  assert.equal(pending.length, 1)
  assert.deepEqual(sources[2], sources[0])

  const revised = { ...clip, uri: 'https://example.invalid/clip#scope-2' }
  await act(async () => { view.update(<Reader id={2} size={4} source={revised} />) })
  assert.equal(sources[2], undefined)
  await act(async () => pending[1].finish('abc'))
  assert.equal(sources[2], revised, 'never hand a partial file to the player')
  assert.equal(pending[1].file.exists, false)
  await act(async () => { view.update(<><Reader id={3} size={8_000_000} /><Reader id={4} size={undefined} /></>) })
  assert.equal(sources[3], clip)
  assert.equal(sources[4], clip)
  assert.equal(pending.length, 2)
  await act(async () => { view.update(<Reader id={5} size={4} source={revised} />) })
  await act(async () => { view.update(null) })
  assert.equal(pending[2].signal?.aborted, true, 'do not keep fetching a dismissed preview')

  for (let index = 3; index <= 35; index++) {
    const source = { ...clip, uri: `https://example.invalid/clip#scope-${index}` }
    await act(async () => { view.update(<Reader id={6} size={4} source={source} />) })
    await act(async () => pending[index].finish('abcd'))
  }
  assert.equal(pending.filter(item => item.file.exists).length, 32)
  assert.equal(saved.exists, false, 'the bound includes clips cached by earlier processes')
  assert.equal(pending[0].file.exists, false, 'evict the oldest idle clip')
  assert.equal(pending.at(-1)?.file.exists, true, 'preserve the active clip')
})
