import { act, cleanup, render, screen } from '@testing-library/react'
import type { AppEventMap } from '@shared/types'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { DownloadProgressBar, usePreviewDownloadProgress } from './DownloadProgressBar'

function Harness({ progressKey, label }: { progressKey: string | null; label: string }) {
  const progress = usePreviewDownloadProgress(progressKey)
  return <DownloadProgressBar label={label} progress={progress} />
}

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

describe('DownloadProgressBar and usePreviewDownloadProgress', () => {
  it('renders determinate progress bar, bytes, and live download speed for matching preview events', () => {
    let handler: ((payload: AppEventMap['preview:download-progress']) => void) | null = null
    const unsubscribe = vi.fn()
    vi.stubGlobal('agentsDock', {
      events: {
        on: vi.fn((name: string, listener: (payload: AppEventMap['preview:download-progress']) => void) => {
          if (name === 'preview:download-progress') handler = listener
          return unsubscribe
        })
      }
    })

    const { unmount } = render(<Harness progressKey="canvas:chat-1:report" label="Loading Canvas…" />)
    expect(screen.getByText('Loading Canvas…')).toBeVisible()
    expect(screen.getByRole('progressbar', { name: 'Loading Canvas…' })).not.toHaveAttribute('aria-valuenow')

    // Events for another key are ignored
    act(() => {
      handler?.({ key: 'canvas:chat-1:other', loadedBytes: 100, totalBytes: 200, bytesPerSecond: 1024 })
    })
    expect(screen.getByRole('progressbar')).not.toHaveAttribute('aria-valuenow')

    // Matching event updates percentage, bytes, and speed
    act(() => {
      handler?.({
        key: 'canvas:chat-1:report',
        loadedBytes: 1024 * 1024,
        totalBytes: 2 * 1024 * 1024,
        bytesPerSecond: 1.5 * 1024 * 1024
      })
    })
    expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow', '50')
    expect(screen.getByText('50% · 1.0 MB / 2.0 MB · 1.50 MB/s')).toBeVisible()

    // Completion clears active metrics
    act(() => {
      handler?.({ key: 'canvas:chat-1:report', loadedBytes: 0, totalBytes: null, bytesPerSecond: null, done: true })
    })
    expect(screen.getByRole('progressbar')).not.toHaveAttribute('aria-valuenow')
    expect(screen.queryByText(/MB\/s/)).not.toBeInTheDocument()

    unmount()
    expect(unsubscribe).toHaveBeenCalledTimes(1)
  })
})
