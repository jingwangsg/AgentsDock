import {
  formatDownloadProgressMetrics,
  type DownloadProgress
} from '@shared/download-progress'
import { useEffect, useState } from 'react'

export function usePreviewDownloadProgress(key: string | null): DownloadProgress | null {
  const [progress, setProgress] = useState<DownloadProgress | null>(null)

  useEffect(() => {
    setProgress(null)
    if (!key) return
    const subscribe = window.agentsDock?.events?.on
    if (typeof subscribe !== 'function') return
    return subscribe('preview:download-progress', payload => {
      if (payload.key !== key) return
      if (payload.done) {
        setProgress(null)
        return
      }
      setProgress({
        loadedBytes: payload.loadedBytes,
        totalBytes: payload.totalBytes,
        bytesPerSecond: payload.bytesPerSecond,
        label: payload.label
      })
    })
  }, [key])

  return progress
}

export function DownloadProgressBar({
  label,
  progress,
  compact = false,
  className = ''
}: {
  label: string
  progress?: DownloadProgress | null
  compact?: boolean
  className?: string
}) {
  const activeLabel = progress?.label?.trim() || label
  const metrics = progress ? formatDownloadProgressMetrics(progress) : null
  const percent = metrics?.percent ?? null
  const fraction = metrics?.fraction ?? null

  return <div className={`download-progress-view${compact ? ' compact' : ''}${className ? ` ${className}` : ''}`}>
    <span className="download-progress-label">{activeLabel}</span>
    <div
      className="download-progress-track"
      role="progressbar"
      aria-label={activeLabel}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={percent ?? undefined}
    >
      <div
        className={`download-progress-fill${fraction == null ? ' indeterminate' : ''}`}
        style={fraction != null ? { width: `${Math.round(fraction * 100)}%` } : undefined}
      />
    </div>
    {metrics?.summary && <span className="download-progress-metrics">{metrics.summary}</span>}
  </div>
}
