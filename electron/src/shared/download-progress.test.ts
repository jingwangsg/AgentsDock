import { describe, expect, it } from 'vitest'
import {
  createDownloadSpeedTracker,
  downloadProgressFraction,
  formatDownloadProgressMetrics,
  formatTransferSpeed,
  parseContentLengthHeader,
  responseExpectedTotalBytes
} from './download-progress'

describe('download-progress', () => {
  it('computes sliding-window speed and resets on retry or stall', () => {
    const tracker = createDownloadSpeedTracker()
    tracker.reset(0, 1_000)
    expect(tracker.sample(0, 1_000)).toBeNull()
    expect(tracker.sample(512 * 1024, 1_500)).toBe(1024 * 1024)
    expect(tracker.sample(1536 * 1024, 2_000)).toBe(1536 * 1024)
    // Retry drops byte count back down: resets without negative speed
    expect(tracker.sample(100 * 1024, 2_100)).toBeNull()
    expect(tracker.sample(300 * 1024, 2_600)).toBe(400 * 1024)
    // Stall beyond window resets to 0 B/s
    expect(tracker.sample(300 * 1024, 5_000)).toBe(0)
  })

  it('formats transfer speed and progress metrics cleanly', () => {
    expect(formatTransferSpeed(null)).toBe('')
    expect(formatTransferSpeed(0)).toBe('0 B/s')
    expect(formatTransferSpeed(1536)).toBe('1.5 KB/s')
    expect(formatTransferSpeed(2.5 * 1024 * 1024)).toBe('2.50 MB/s')

    expect(downloadProgressFraction(512, 1024)).toBe(0.5)
    expect(downloadProgressFraction(512, null)).toBeNull()

    const det = formatDownloadProgressMetrics({ loadedBytes: 1024 * 1024, totalBytes: 2 * 1024 * 1024, bytesPerSecond: 512 * 1024 })
    expect(det.percent).toBe(50)
    expect(det.summary).toBe('50% · 1.0 MB / 2.0 MB · 512 KB/s')

    const ind = formatDownloadProgressMetrics({ loadedBytes: 256 * 1024, totalBytes: null, bytesPerSecond: 128 * 1024 })
    expect(ind.percent).toBeNull()
    expect(ind.summary).toBe('256 KB · 128 KB/s')
  })

  it('prefers X-Uncompressed-Length and ignores compressed Content-Length when Content-Encoding is set', () => {
    expect(parseContentLengthHeader('2411724')).toBe(2411724)
    expect(parseContentLengthHeader('-1')).toBeNull()

    // Gzip response with X-Uncompressed-Length uses uncompressed length, not compressed wire length
    const gzipWithHeader = new Headers({
      'content-encoding': 'gzip',
      'content-length': '350000',
      'x-uncompressed-length': '2411724'
    })
    expect(responseExpectedTotalBytes(gzipWithHeader, 1000)).toBe(2411724)

    // Gzip response without X-Uncompressed-Length ignores compressed Content-Length and uses fallback
    const gzipNoHeader = new Headers({
      'content-encoding': 'gzip',
      'content-length': '350000'
    })
    expect(responseExpectedTotalBytes(gzipNoHeader, 2411724)).toBe(2411724)
    expect(responseExpectedTotalBytes(gzipNoHeader)).toBeNull()

    // Uncompressed response uses Content-Length directly
    const plain = new Headers({ 'content-length': '123456' })
    expect(responseExpectedTotalBytes(plain, 999)).toBe(123456)
  })
})
