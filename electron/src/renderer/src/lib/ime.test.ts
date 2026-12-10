// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest'
import { isImeComposingKeyEvent, resetImeCompositionStateForTests } from './ime'

describe('isImeComposingKeyEvent', () => {
  afterEach(() => {
    vi.useRealTimers()
    resetImeCompositionStateForTests()
  })

  it('detects standard isComposing, Process key, and WebKit keyCode/which 229 after compositionend', () => {
    expect(isImeComposingKeyEvent({ key: 'Enter', isComposing: true })).toBe(true)
    expect(isImeComposingKeyEvent({ key: 'Process', isComposing: false })).toBe(true)
    expect(isImeComposingKeyEvent({ key: 'Enter', isComposing: false, keyCode: 229 })).toBe(true)
    expect(isImeComposingKeyEvent({ key: 'Enter', nativeEvent: { isComposing: false, which: 229 } })).toBe(true)
    expect(isImeComposingKeyEvent({ key: 'Enter', isComposing: false, keyCode: 13 })).toBe(false)
  })

  it('blocks Enter while compositionstart is active and swallows one immediate WebKit post-compositionend Enter', () => {
    vi.useFakeTimers()
    const input = document.createElement('textarea')
    document.body.appendChild(input)
    try {
      input.dispatchEvent(new Event('compositionstart', { bubbles: true }))
      expect(isImeComposingKeyEvent({ key: 'Enter', isComposing: false, keyCode: 13 })).toBe(true)

      input.dispatchEvent(new Event('compositionend', { bubbles: true }))
      const webkitConfirmEvent = new KeyboardEvent('keydown', { key: 'Enter', keyCode: 13 })
      // Idempotent if two handlers inspect the same DOM event.
      expect(isImeComposingKeyEvent(webkitConfirmEvent)).toBe(true)
      expect(isImeComposingKeyEvent(webkitConfirmEvent)).toBe(true)

      // A genuine follow-up Enter immediately after must submit.
      const realSubmitEvent = new KeyboardEvent('keydown', { key: 'Enter', keyCode: 13 })
      expect(isImeComposingKeyEvent(realSubmitEvent)).toBe(false)
    } finally {
      input.remove()
    }
  })

  it('does not swallow Enter after Space commits an IME candidate and releases keyup', () => {
    vi.useFakeTimers()
    const input = document.createElement('textarea')
    document.body.appendChild(input)
    try {
      input.dispatchEvent(new Event('compositionstart', { bubbles: true }))
      input.dispatchEvent(new Event('compositionend', { bubbles: true }))
      input.dispatchEvent(new KeyboardEvent('keyup', { key: ' ', bubbles: true }))

      expect(isImeComposingKeyEvent(new KeyboardEvent('keydown', { key: 'Enter', keyCode: 13 }))).toBe(false)
    } finally {
      input.remove()
    }
  })

  it('does not swallow Enter after the short post-compositionend window expires', () => {
    vi.useFakeTimers()
    const input = document.createElement('textarea')
    document.body.appendChild(input)
    try {
      input.dispatchEvent(new Event('compositionstart', { bubbles: true }))
      input.dispatchEvent(new Event('compositionend', { bubbles: true }))
      vi.advanceTimersByTime(60)
      expect(isImeComposingKeyEvent(new KeyboardEvent('keydown', { key: 'Enter', keyCode: 13 }))).toBe(false)
    } finally {
      input.remove()
    }
  })
})
