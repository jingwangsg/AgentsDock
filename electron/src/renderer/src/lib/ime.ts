// Apple WebKit (Safari & macOS WKWebView) dispatches `compositionend` BEFORE the
// IME-confirming `keydown` (WebKit bug #165004), so `event.isComposing` is already
// `false` on that `keydown` while `keyCode`/`which` is still 229 (or, in some
// third-party macOS IMEs, keyCode 13 arrives synchronously right after `compositionend`).
const IME_KEYCODE = 229
const POST_COMPOSITION_ENTER_WINDOW_MS = 50

let listenersInstalled = false
let compositionActive = false
let pendingPostCompositionEnterUntil = 0
const swallowedEvents = new WeakSet<object>()

function nowMs(): number {
  return typeof performance !== 'undefined' && typeof performance.now === 'function'
    ? performance.now()
    : Date.now()
}

function ensureCompositionListeners(): void {
  if (listenersInstalled || typeof document === 'undefined') return
  listenersInstalled = true
  document.addEventListener('compositionstart', () => {
    compositionActive = true
    pendingPostCompositionEnterUntil = 0
  }, true)
  document.addEventListener('compositionend', () => {
    compositionActive = false
    pendingPostCompositionEnterUntil = nowMs() + POST_COMPOSITION_ENTER_WINDOW_MS
  }, true)
  // Releasing a commit key (such as Space) finishes that IME keystroke so an
  // immediate Space -> Enter submit is never swallowed.
  document.addEventListener('keyup', () => {
    pendingPostCompositionEnterUntil = 0
  }, true)
}

ensureCompositionListeners()

export interface KeyEventLike {
  key?: string
  isComposing?: boolean
  keyCode?: number
  which?: number
  nativeEvent?: {
    key?: string
    isComposing?: boolean
    keyCode?: number
    which?: number
  }
}

export function isImeComposingKeyEvent(event: KeyEventLike): boolean {
  ensureCompositionListeners()
  const native = event.nativeEvent ?? event
  if (typeof native === 'object' && native !== null && swallowedEvents.has(native)) {
    return true
  }
  const key = event.key ?? native.key
  if (
    Boolean(native.isComposing)
    || Boolean(event.isComposing)
    || key === 'Process'
    || native.keyCode === IME_KEYCODE
    || native.which === IME_KEYCODE
    || event.keyCode === IME_KEYCODE
    || event.which === IME_KEYCODE
    || compositionActive
  ) {
    if (key === 'Enter' || native.keyCode === IME_KEYCODE || native.which === IME_KEYCODE || event.keyCode === IME_KEYCODE || event.which === IME_KEYCODE) {
      pendingPostCompositionEnterUntil = 0
    }
    return true
  }
  if (key === 'Enter' && pendingPostCompositionEnterUntil > 0) {
    const withinWindow = nowMs() <= pendingPostCompositionEnterUntil
    // Single-shot latch: consume at most one post-compositionend Enter so a real
    // follow-up Enter pressed right away still submits.
    pendingPostCompositionEnterUntil = 0
    if (withinWindow) {
      if (typeof native === 'object' && native !== null) swallowedEvents.add(native)
      return true
    }
  }
  return false
}

export function resetImeCompositionStateForTests(): void {
  compositionActive = false
  pendingPostCompositionEnterUntil = 0
}
