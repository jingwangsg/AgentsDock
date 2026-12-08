import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  createDownloadSpeedTracker,
  downloadProgressFraction,
  formatDownloadProgressMetrics,
  formatTransferSpeed,
  parseContentLengthHeader,
} from './download-progress'

test('createDownloadSpeedTracker computes sliding-window speed and resets on retry or stall', () => {
  const tracker = createDownloadSpeedTracker()
  tracker.reset(0, 1_000)
  assert.equal(tracker.sample(0, 1_000), null)
  // 512 KB in 500 ms => 1 MB/s
  assert.equal(tracker.sample(512 * 1024, 1_500), 1024 * 1024)
  // 1.5 MB total by 2.0 s => 1.5 MB/s over 1.0 s window
  assert.equal(tracker.sample(1536 * 1024, 2_000), 1536 * 1024)
  // Retry drops byte count back down: resets baseline instead of reporting negative speed
  assert.equal(tracker.sample(100 * 1024, 2_100), null)
  assert.equal(tracker.sample(300 * 1024, 2_600), 400 * 1024)
  // Stall beyond window returns 0 B/s
  assert.equal(tracker.sample(300 * 1024, 5_000), 0)
})

test('formatTransferSpeed and formatDownloadProgressMetrics format determinate and indeterminate transfers', () => {
  assert.equal(formatTransferSpeed(null), '')
  assert.equal(formatTransferSpeed(0), '0 B/s')
  assert.equal(formatTransferSpeed(1536), '1.5 KB/s')
  assert.equal(formatTransferSpeed(2.5 * 1024 * 1024), '2.50 MB/s')

  assert.equal(downloadProgressFraction(512, 1024), 0.5)
  assert.equal(downloadProgressFraction(512, null), null)

  const det = formatDownloadProgressMetrics({ loadedBytes: 1024 * 1024, totalBytes: 2 * 1024 * 1024, bytesPerSecond: 512 * 1024 })
  assert.equal(det.percent, 50)
  assert.equal(det.summary, '50% · 1.0 MB / 2.0 MB · 512 KB/s')

  const ind = formatDownloadProgressMetrics({ loadedBytes: 256 * 1024, totalBytes: null, bytesPerSecond: 128 * 1024 })
  assert.equal(ind.percent, null)
  assert.equal(ind.summary, '256 KB downloaded · 128 KB/s')
})

test('parseContentLengthHeader parses valid non-negative headers and ignores invalid values', () => {
  assert.equal(parseContentLengthHeader('2411724'), 2411724)
  assert.equal(parseContentLengthHeader(' 1024 '), 1024)
  assert.equal(parseContentLengthHeader('0'), 0)
  assert.equal(parseContentLengthHeader('-5'), null)
  assert.equal(parseContentLengthHeader('abc'), null)
  assert.equal(parseContentLengthHeader(null), null)
})
