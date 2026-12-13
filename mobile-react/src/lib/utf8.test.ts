import assert from 'node:assert/strict'
import { decodeUtf8, sliceUtf8Prefix } from './utf8'

const encoder = new TextEncoder()
const nativeDecoder = new TextDecoder('utf-8')

for (const sample of [
  '',
  'plain ascii 123',
  '中文标题 · Robota-RSI 轨迹可视化',
  'emoji 🚀🧪👨‍👩‍👧‍👦 and café naïve',
  '\uFEFF<!doctype html><p>with bom</p>',
  'a'.repeat(50_000) + '中文🚀' + 'b'.repeat(20_000),
]) {
  const bytes = encoder.encode(sample)
  assert.equal(decodeUtf8(bytes), nativeDecoder.decode(bytes), `decodeUtf8 matches native TextDecoder for length ${sample.length}`)
}

// Truncated / malformed UTF-8 sequences at byte-limit cut boundaries match WHATWG replacement rules.
for (const invalid of [
  new Uint8Array([0x41, 0xe4, 0xb8]), // truncated 3-byte CJK
  new Uint8Array([0x41, 0xf0, 0x9f, 0x9a]), // truncated 4-byte emoji
  new Uint8Array([0xc0, 0xaf]), // overlong
  new Uint8Array([0xed, 0xa0, 0x80]), // UTF-16 surrogate
  new Uint8Array([0xf4, 0x90, 0x80, 0x80]), // > U+10FFFF
  new Uint8Array([0x80, 0xff, 0x42]), // stray continuation + invalid byte
]) {
  assert.equal(decodeUtf8(invalid), nativeDecoder.decode(invalid), `invalid bytes [${Array.from(invalid).join(',')}] match native replacement`)
}

// 2 MiB slice decodes cleanly and linearly without OOM.
const twoMeg = new Uint8Array(2 * 1024 * 1024)
twoMeg.fill(0x61)
const decodedTwoMeg = decodeUtf8(twoMeg)
assert.equal(decodedTwoMeg.length, 2 * 1024 * 1024)
assert.equal(decodedTwoMeg[0], 'a')
assert.equal(decodedTwoMeg[decodedTwoMeg.length - 1], 'a')

// sliceUtf8Prefix respects UTF-8 byte counts without splitting multi-byte chars or surrogate pairs.
assert.equal(sliceUtf8Prefix('abc', 2), 'ab')
assert.equal(sliceUtf8Prefix('中文a', 3), '中')
assert.equal(sliceUtf8Prefix('中文a', 5), '中')
assert.equal(sliceUtf8Prefix('中文a', 6), '中文')
assert.equal(sliceUtf8Prefix('🚀ok', 3), '')
assert.equal(sliceUtf8Prefix('🚀ok', 4), '🚀')
assert.equal(sliceUtf8Prefix('🚀ok', 5), '🚀o')

console.log('utf8 regressions passed')
