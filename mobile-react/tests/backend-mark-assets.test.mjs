import fs from 'node:fs'
import test from 'node:test'
import assert from 'node:assert/strict'

const source = fs.readFileSync('src/components/BackendMark.tsx', 'utf8')
const backends = fs.readFileSync('src/types.ts', 'utf8').match(/^export type Backend = (.+)$/m)[1]
  .split('|').map(name => name.trim().replace(/'/g, ''))

test('every backend has an image mark, the same file as the desktop app shows', () => {
  assert.ok(backends.includes('cursor') && backends.includes('gemini'), `unexpected Backend type: ${backends}`)
  for (const backend of backends) {
    assert.ok(source.includes(`${backend}: require('../../assets/backend-${backend}.png')`), `${backend} has no image in BackendMark`)
    const mark = fs.readFileSync(`assets/backend-${backend}.png`)
    assert.deepEqual([mark.readUInt32BE(16), mark.readUInt32BE(20)], [48, 48], `${backend} mark is not 48x48`)
    assert.ok(mark.equals(fs.readFileSync(`../electron/src/renderer/public/backend-${backend}.png`)), `${backend}: the mobile and desktop marks differ`)
  }
  assert.doesNotMatch(source, /lucide-react-native/, 'a backend mark must not fall back to a drawn icon')
})
