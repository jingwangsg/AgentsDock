export interface RendererStallContext {
  sessionId: string | null
  eventCount: number
  fileCount: number
  syncStatus: string
}

export interface RendererStallDetails extends RendererStallContext {
  blockedMs: number
  heapMB?: number
  source?: 'event-loop' | 'interaction' | 'animation-frame'
  eventType?: string
  inputDelayMs?: number
  handlerMs?: number
  interactionId?: number
}

const SAMPLE_INTERVAL_MS = 250
const STALL_THRESHOLD_MS = 220
// Keep the fallback drift timer armed only briefly after user interaction on
// engines without PerformanceObserver('long-animation-frame') (e.g. WebKit),
// so an idle window triggers zero periodic CPU wakeups.
const FALLBACK_ACTIVE_WINDOW_MS = 5_000
// A 220ms timer drift catches freezes, but misses the shorter stalls that make
// typing and scrolling feel broken. Chromium's native Event Timing and Long
// Animation Frame observers account for those without adding work to every
// input handler or animation frame.
const RESPONSIVENESS_THRESHOLD_MS = 80
const REPORT_COOLDOWN_MS = 2_000

interface InteractionPerformanceEntry extends PerformanceEntry {
  interactionId?: number
  processingStart?: number
  processingEnd?: number
}

interface LongAnimationFramePerformanceEntry extends PerformanceEntry {
  blockingDuration?: number
}

function heapMB(): number | undefined {
  const memory = performance as Performance & { memory?: { usedJSHeapSize?: number } }
  const usedBytes = memory.memory?.usedJSHeapSize
  return usedBytes == null ? undefined : Math.round(usedBytes / 1_048_576)
}

export function installRendererStallMonitor(
  context: () => RendererStallContext,
  report: (details: RendererStallDetails) => void
): () => void {
  let lastReport = 0
  const observers: PerformanceObserver[] = []
  const reportIfRelevant = (details: Omit<RendererStallDetails, keyof RendererStallContext>): void => {
    const now = performance.now()
    if (
      document.visibilityState !== 'visible'
      || details.blockedMs < RESPONSIVENESS_THRESHOLD_MS
      || now - lastReport < REPORT_COOLDOWN_MS
    ) return
    lastReport = now
    report({ ...context(), ...details, heapMB: heapMB() })
  }

  const observe = (
    type: 'event' | 'long-animation-frame',
    handle: (entry: PerformanceEntry) => void
  ): boolean => {
    if (typeof PerformanceObserver === 'undefined') return false
    const supported = (PerformanceObserver as typeof PerformanceObserver & { supportedEntryTypes?: readonly string[] }).supportedEntryTypes
    if (Array.isArray(supported) && !supported.includes(type)) return false
    try {
      const observer = new PerformanceObserver(list => {
        for (const entry of list.getEntries()) handle(entry)
      })
      observer.observe({
        type,
        buffered: false,
        ...(type === 'event' ? { durationThreshold: RESPONSIVENESS_THRESHOLD_MS } : {})
      } as PerformanceObserverInit)
      observers.push(observer)
      return true
    } catch {
      // Older Electron/Chromium or WebKit builds may not expose one of these
      // entry types. Activity-gated timer drift remains as the fallback.
      return false
    }
  }

  observe('event', entry => {
    const interaction = entry as InteractionPerformanceEntry
    const processingStart = interaction.processingStart ?? interaction.startTime
    const processingEnd = interaction.processingEnd ?? processingStart
    reportIfRelevant({
      blockedMs: Math.round(interaction.duration),
      source: 'interaction',
      eventType: interaction.name,
      inputDelayMs: Math.max(0, Math.round(processingStart - interaction.startTime)),
      handlerMs: Math.max(0, Math.round(processingEnd - processingStart)),
      interactionId: interaction.interactionId
    })
  })
  const hasLongAnimationFrame = observe('long-animation-frame', entry => {
    const frame = entry as LongAnimationFramePerformanceEntry
    reportIfRelevant({
      blockedMs: Math.round(frame.duration),
      source: 'animation-frame',
      handlerMs: frame.blockingDuration == null ? undefined : Math.max(0, Math.round(frame.blockingDuration))
    })
  })

  if (hasLongAnimationFrame) {
    return () => {
      for (const observer of observers) observer.disconnect()
    }
  }

  // Fallback for engines without `long-animation-frame` (such as WKWebView):
  // arm the drift interval only while visible, focused, and recently interacted
  // with, then disarm when idle so background/idle windows have 0 Hz wakeups.
  let timer: number | null = null
  let expected = 0
  let activeUntil = 0
  const stopTimer = (): void => {
    if (timer === null) return
    window.clearInterval(timer)
    timer = null
  }
  const armFallback = (): void => {
    if (document.visibilityState !== 'visible') {
      stopTimer()
      return
    }
    const now = performance.now()
    activeUntil = now + FALLBACK_ACTIVE_WINDOW_MS
    if (timer !== null) return
    expected = now + SAMPLE_INTERVAL_MS
    timer = window.setInterval(() => {
      const tickNow = performance.now()
      const blockedMs = Math.max(0, tickNow - expected)
      expected = tickNow + SAMPLE_INTERVAL_MS
      if (document.visibilityState !== 'visible' || tickNow > activeUntil) {
        stopTimer()
        return
      }
      if (blockedMs < STALL_THRESHOLD_MS || tickNow - lastReport < REPORT_COOLDOWN_MS) return
      lastReport = tickNow
      report({
        ...context(),
        blockedMs: Math.round(blockedMs),
        heapMB: heapMB(),
        source: 'event-loop'
      })
    }, SAMPLE_INTERVAL_MS)
  }
  const onVisibilityChange = (): void => {
    if (document.visibilityState !== 'visible') stopTimer()
  }
  window.addEventListener('pointerdown', armFallback, { passive: true, capture: true })
  window.addEventListener('keydown', armFallback, { passive: true, capture: true })
  window.addEventListener('wheel', armFallback, { passive: true, capture: true })
  window.addEventListener('blur', stopTimer)
  document.addEventListener('visibilitychange', onVisibilityChange)
  return () => {
    stopTimer()
    window.removeEventListener('pointerdown', armFallback, true)
    window.removeEventListener('keydown', armFallback, true)
    window.removeEventListener('wheel', armFallback, true)
    window.removeEventListener('blur', stopTimer)
    document.removeEventListener('visibilitychange', onVisibilityChange)
    for (const observer of observers) observer.disconnect()
  }
}
