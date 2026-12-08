export interface DownloadProgress {
  loadedBytes: number
  totalBytes: number | null
  bytesPerSecond: number | null
  label?: string
}

export interface DownloadSpeedTracker {
  sample: (loadedBytes: number, nowMs?: number) => number | null
  reset: (loadedBytes?: number, nowMs?: number) => void
}

const SPEED_WINDOW_MS = 2_000
const MIN_SPEED_SPAN_MS = 150
const STALL_RESET_MS = 1_000

export function createDownloadSpeedTracker(now: () => number = Date.now): DownloadSpeedTracker {
  let samples: Array<{ timeMs: number; bytes: number }> = []
  let lastBytes = 0
  let lastRate: number | null = null

  const reset = (loadedBytes = 0, nowMs = now()): void => {
    const clean = normalizeBytes(loadedBytes)
    samples = [{ timeMs: nowMs, bytes: clean }]
    lastBytes = clean
    lastRate = null
  }

  const sample = (loadedBytes: number, nowMs = now()): number | null => {
    const bytes = normalizeBytes(loadedBytes)
    if (!samples.length || bytes < lastBytes) {
      reset(bytes, nowMs)
      return null
    }
    lastBytes = bytes
    const tail = samples[samples.length - 1]
    if (nowMs > tail.timeMs || bytes > tail.bytes) {
      samples.push({ timeMs: nowMs, bytes })
    }
    const cutoff = nowMs - SPEED_WINDOW_MS
    let firstInWindow = 0
    while (firstInWindow + 1 < samples.length && samples[firstInWindow + 1].timeMs <= cutoff) {
      firstInWindow += 1
    }
    if (firstInWindow > 0) samples = samples.slice(firstInWindow)
    const oldest = samples[0]
    const deltaMs = nowMs - oldest.timeMs
    const deltaBytes = bytes - oldest.bytes
    if (deltaMs >= MIN_SPEED_SPAN_MS && deltaBytes > 0) {
      lastRate = (deltaBytes * 1_000) / deltaMs
      return lastRate
    }
    if (deltaMs >= STALL_RESET_MS && deltaBytes === 0 && lastRate !== null) {
      lastRate = 0
      return 0
    }
    return lastRate
  }

  return { sample, reset }
}

export function formatByteCount(bytes: number | null | undefined): string {
  if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes < 0) return ''
  if (bytes < 1024) return `${Math.round(bytes)} B`
  const kb = bytes / 1024
  if (kb < 1024) return `${kb >= 100 ? kb.toFixed(0) : kb.toFixed(1)} KB`
  const mb = kb / 1024
  if (mb < 1024) return `${mb >= 100 ? mb.toFixed(0) : mb.toFixed(1)} MB`
  const gb = mb / 1024
  return `${gb.toFixed(2)} GB`
}

export function formatTransferSpeed(bytesPerSecond: number | null | undefined): string {
  if (typeof bytesPerSecond !== 'number' || !Number.isFinite(bytesPerSecond) || bytesPerSecond < 0) return ''
  if (bytesPerSecond < 1024) return `${Math.round(bytesPerSecond)} B/s`
  const kb = bytesPerSecond / 1024
  if (kb < 1024) return `${kb >= 100 ? kb.toFixed(0) : kb.toFixed(1)} KB/s`
  const mb = kb / 1024
  if (mb < 1024) return `${mb >= 10 ? mb.toFixed(1) : mb.toFixed(2)} MB/s`
  const gb = mb / 1024
  return `${gb.toFixed(2)} GB/s`
}

export function downloadProgressFraction(loadedBytes: number, totalBytes: number | null | undefined): number | null {
  if (typeof totalBytes !== 'number' || !Number.isFinite(totalBytes) || totalBytes <= 0) return null
  return Math.max(0, Math.min(1, normalizeBytes(loadedBytes) / totalBytes))
}

export function formatDownloadProgressMetrics(
  progress: Pick<DownloadProgress, 'loadedBytes' | 'totalBytes' | 'bytesPerSecond'>
): {
  fraction: number | null
  percent: number | null
  bytesLabel: string
  speedLabel: string
  summary: string
} {
  const loaded = normalizeBytes(progress.loadedBytes)
  const total = typeof progress.totalBytes === 'number' && Number.isFinite(progress.totalBytes) && progress.totalBytes > 0
    ? progress.totalBytes
    : null
  const fraction = downloadProgressFraction(loaded, total)
  const percent = fraction == null ? null : Math.min(100, Math.floor(fraction * 100))
  const speedLabel = formatTransferSpeed(progress.bytesPerSecond)
  if (total != null && percent != null) {
    const displayedLoaded = Math.min(loaded, total)
    const bytesLabel = `${formatByteCount(displayedLoaded) || '0 B'} / ${formatByteCount(total)}`
    const summary = [`${percent}%`, bytesLabel, speedLabel].filter(Boolean).join(' · ')
    return { fraction, percent, bytesLabel, speedLabel, summary }
  }
  const bytesLabel = loaded > 0 ? formatByteCount(loaded) : ''
  const summary = [bytesLabel, speedLabel].filter(Boolean).join(' · ')
  return { fraction: null, percent: null, bytesLabel, speedLabel, summary }
}

export function parseContentLengthHeader(value: string | null | undefined): number | null {
  if (!value) return null
  const trimmed = value.trim()
  if (!/^\d+$/.test(trimmed)) return null
  const parsed = Number(trimmed)
  return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : null
}

/**
 * Resolves the expected decoded byte length for a fetch Response.
 * Under Node/Undici fetch, response.body yields decompressed bytes while Content-Length
 * remains the compressed wire length when Content-Encoding is set. Prefer X-Uncompressed-Length,
 * ignore compressed Content-Length, and fall back to caller metadata when available.
 */
export function responseExpectedTotalBytes(headers: Headers, fallback?: number | null): number | null {
  const uncompressed = parseContentLengthHeader(headers.get('x-uncompressed-length'))
  if (uncompressed != null) return uncompressed
  const encoding = headers.get('content-encoding')?.trim().toLowerCase() ?? ''
  if (!encoding || encoding === 'identity') {
    const contentLength = parseContentLengthHeader(headers.get('content-length'))
    if (contentLength != null) return contentLength
  }
  return typeof fallback === 'number' && Number.isFinite(fallback) && fallback >= 0 ? fallback : null
}

function normalizeBytes(value: number): number {
  return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : 0
}
