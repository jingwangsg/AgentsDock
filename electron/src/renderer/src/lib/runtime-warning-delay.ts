import { useEffect, useState } from 'react'

export const RUNTIME_WARNING_DELAY_MS = 10_000

/**
 * Delays proactive model/runtime readiness warnings so they never appear by
 * default on open, server switch, or transient probe blips, and only surface
 * once the scoped backend/model has failed its readiness checks continuously
 * for more than `delayMs` (10 seconds by default).
 */
export function useSustainedRuntimeFailure(
  scopeKey: string,
  failing: boolean,
  delayMs: number = RUNTIME_WARNING_DELAY_MS,
): boolean {
  const [revealedScope, setRevealedScope] = useState<string | null>(null)

  useEffect(() => {
    if (!failing) {
      setRevealedScope(prev => (prev === null ? prev : null))
      return
    }
    if (delayMs <= 0) {
      setRevealedScope(scopeKey)
      return
    }
    setRevealedScope(prev => (prev === scopeKey ? prev : null))
    const timer = window.setTimeout(() => {
      setRevealedScope(scopeKey)
    }, delayMs)
    return () => {
      window.clearTimeout(timer)
    }
  }, [scopeKey, failing, delayMs])

  return failing && revealedScope === scopeKey
}
