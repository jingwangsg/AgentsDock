// Localized display strings use semantic catalog keys.
import { t } from '@shared/i18n'
import { useLocale } from '../lib/i18n'
import { useEffect, useRef, useState, type FormEvent } from 'react'
import { ArrowLeft, ArrowRight, ExternalLink, LoaderCircle, RotateCw, X } from 'lucide-react'
import type { Surface } from '@shared/types'
import { browserAddressURL } from '../lib/surfaces'
import { useAppStore } from '../store/app-store'

/** A web page in an Electron <webview>; the main process strips preload and Node from it. */
export function BrowserSurface({ surface, active }: { surface: Surface; active: boolean }) {
  useLocale()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const viewRef = useRef<WebviewElement | null>(null)
  const addressRef = useRef<HTMLInputElement | null>(null)
  const pendingUrlRef = useRef<string | null>(null)
  const currentUrlRef = useRef<string>(surface.url || 'about:blank')
  const lastAttemptedUrlRef = useRef<string | null>(surface.url ?? null)
  const [opened, setOpened] = useState(active)
  // Later navigation goes through loadURL(); changing `src` would reload on every render.
  const [viewSrc, setViewSrc] = useState(() => surface.url || 'about:blank')
  const [viewInstance, setViewInstance] = useState(0)
  const [address, setAddress] = useState(surface.url ?? '')
  const [currentURL, setCurrentURL] = useState(surface.url ?? '')
  const [loading, setLoading] = useState(false)
  const [failure, setFailure] = useState<string | null>(null)
  const [failedUrl, setFailedUrl] = useState<string | null>(null)
  const [crashed, setCrashed] = useState(false)
  const [partition, setPartition] = useState<string | null>(null)
  const [preparationAttempt, setPreparationAttempt] = useState(0)
  const [history, setHistory] = useState({ back: false, forward: false })

  useEffect(() => {
    if (active) setOpened(true)
  }, [active])

  const loadInView = (url: string) => {
    lastAttemptedUrlRef.current = url
    const view = viewRef.current
    if (!view || !partition) {
      pendingUrlRef.current = url
      return
    }
    try {
      pendingUrlRef.current = null
      const result = view.loadURL(url)
      if (result && typeof result.catch === 'function') void result.catch(() => undefined)
    } catch {
      pendingUrlRef.current = url
    }
  }

  useEffect(() => {
    if (!opened) return
    let cancelled = false
    setPartition(null)
    setViewSrc(currentUrlRef.current || surface.url || 'about:blank')
    setLoading(false)
    setFailure(null)
    setFailedUrl(null)
    setCrashed(false)
    setHistory({ back: false, forward: false })
    const prepare = activeProfileId
      ? window.agentsDock.surfaces.prepareBrowser(surface.id, { profileId: activeProfileId, profileGeneration })
      : window.agentsDock.surfaces.prepareBrowser(surface.id)
    void prepare.then(value => {
      if (!cancelled) setPartition(value)
    }).catch(error => {
      if (!cancelled) setFailure(String(error))
    })
    return () => { cancelled = true }
  }, [opened, surface.id, activeProfileId, profileGeneration, preparationAttempt])

  useEffect(() => {
    const view = viewRef.current
    if (!view || !partition) return
    const flushPending = () => {
      const pending = pendingUrlRef.current
      if (!pending) return
      const liveUrl = typeof (view as unknown as { getURL?: () => string }).getURL === 'function'
        ? (view as unknown as { getURL: () => string }).getURL()
        : ''
      if (liveUrl && liveUrl !== 'about:blank' && view.getAttribute('src') === pending) {
        pendingUrlRef.current = null
        return
      }
      try {
        pendingUrlRef.current = null
        const result = view.loadURL(pending)
        if (result && typeof result.catch === 'function') void result.catch(() => undefined)
      } catch {
        pendingUrlRef.current = pending
      }
    }
    const readHistory = () => {
      try {
        return { back: view.canGoBack(), forward: view.canGoForward() }
      } catch {
        return { back: false, forward: false }
      }
    }
    const navigated = (event: Event) => {
      const detail = event as Event & { url?: string; isMainFrame?: boolean }
      if (detail.isMainFrame === false) return
      const url = detail.url
      if (!url) return
      setFailure(null)
      setFailedUrl(null)
      setCrashed(false)
      setHistory(readHistory())
      if (url === 'about:blank') {
        currentUrlRef.current = 'about:blank'
        setAddress('')
        setCurrentURL('')
        return
      }
      currentUrlRef.current = url
      setAddress(url)
      setCurrentURL(url)
      const state = useAppStore.getState()
      const stored = state.surfaces.find(item => item.id === surface.id)
      if (!stored || stored.url !== url) void state.updateSurface(surface.id, { url })
    }
    const titled = (event: Event) => {
      const title = (event as Event & { title?: string }).title?.trim()
      if (!title) return
      const state = useAppStore.getState()
      const stored = state.surfaces.find(item => item.id === surface.id)
      if (!stored || stored.page_title !== title) void state.updateSurface(surface.id, { page_title: title })
    }
    const started = () => setLoading(true)
    const stopped = () => setLoading(false)
    const failed = (event: Event) => {
      const detail = event as Event & { errorCode?: number; errorDescription?: string; validatedURL?: string; isMainFrame?: boolean }
      // -3 is ERR_ABORTED: a newer navigation replaced this one.
      if (detail.errorCode === -3 || detail.isMainFrame === false) return
      setLoading(false)
      const fallbackUrl = currentUrlRef.current && currentUrlRef.current !== 'about:blank' ? currentUrlRef.current : null
      setFailedUrl(detail.validatedURL || lastAttemptedUrlRef.current || fallbackUrl)
      setFailure(t('surface.browser.loadFailed', { url: detail.validatedURL ?? '', reason: detail.errorDescription || String(detail.errorCode ?? '') }))
    }
    const gone = (event: Event) => {
      const detail = event as Event & { reason?: string }
      setLoading(false)
      setCrashed(true)
      setFailure(t('surface.browser.crashed', { reason: detail.reason || 'crashed' }))
    }
    view.addEventListener('dom-ready', flushPending)
    view.addEventListener('did-navigate', navigated)
    view.addEventListener('did-navigate-in-page', navigated)
    view.addEventListener('page-title-updated', titled)
    view.addEventListener('did-start-loading', started)
    view.addEventListener('did-stop-loading', stopped)
    view.addEventListener('did-fail-load', failed)
    view.addEventListener('render-process-gone', gone)
    flushPending()
    return () => {
      view.removeEventListener('dom-ready', flushPending)
      view.removeEventListener('did-navigate', navigated)
      view.removeEventListener('did-navigate-in-page', navigated)
      view.removeEventListener('page-title-updated', titled)
      view.removeEventListener('did-start-loading', started)
      view.removeEventListener('did-stop-loading', stopped)
      view.removeEventListener('did-fail-load', failed)
      view.removeEventListener('render-process-gone', gone)
    }
  }, [surface.id, partition, viewInstance])

  useEffect(() => {
    if (active && !currentURL) addressRef.current?.focus()
  }, [active, currentURL])

  useEffect(() => {
    if (!active) return
    // Claim Cmd/Ctrl+F while a browser tab is active so Find does not open in the hidden chat pane behind it.
    const onFind = (event: Event) => {
      event.preventDefault()
      addressRef.current?.focus()
      addressRef.current?.select()
    }
    window.addEventListener('agentsdock:find-active-surface', onFind)
    return () => window.removeEventListener('agentsdock:find-active-surface', onFind)
  }, [active])

  const navigate = (event: FormEvent) => {
    event.preventDefault()
    const url = browserAddressURL(address)
    if (!url) return
    setFailure(null)
    setFailedUrl(null)
    if (!partition) {
      pendingUrlRef.current = url
      currentUrlRef.current = url
      lastAttemptedUrlRef.current = url
      setViewSrc(url)
      if (failure) setPreparationAttempt(value => value + 1)
      return
    }
    if (crashed) {
      setCrashed(false)
      setLoading(false)
      setHistory({ back: false, forward: false })
      currentUrlRef.current = url
      lastAttemptedUrlRef.current = url
      setViewSrc(url)
      setViewInstance(value => value + 1)
      return
    }
    loadInView(url)
  }

  const safeCall = (fn: () => void) => {
    try {
      fn()
    } catch {
      // Guest webContents may not be attached yet.
    }
  }

  const handleReloadOrStop = () => {
    if (!partition) {
      setPreparationAttempt(value => value + 1)
      return
    }
    if (loading) {
      safeCall(() => viewRef.current?.stop())
      return
    }
    if (crashed) {
      const target = failedUrl || currentURL || surface.url || 'about:blank'
      setCrashed(false)
      setLoading(false)
      setFailure(null)
      setFailedUrl(null)
      setHistory({ back: false, forward: false })
      currentUrlRef.current = target
      lastAttemptedUrlRef.current = target === 'about:blank' ? null : target
      setViewSrc(target)
      setViewInstance(value => value + 1)
      return
    }
    if (failedUrl) {
      const target = failedUrl
      setFailure(null)
      setFailedUrl(null)
      loadInView(target)
      return
    }
    safeCall(() => viewRef.current?.reload())
  }

  return <div className="browser-surface">
    <form className="browser-toolbar" onSubmit={navigate}>
      <button type="button" className="icon-button" aria-label={t('surface.browser.back')} disabled={!history.back} onClick={() => safeCall(() => viewRef.current?.goBack())}><ArrowLeft size={15} /></button>
      <button type="button" className="icon-button" aria-label={t('surface.browser.forward')} disabled={!history.forward} onClick={() => safeCall(() => viewRef.current?.goForward())}><ArrowRight size={15} /></button>
      <button type="button" className="icon-button" aria-label={loading ? t('surface.browser.stop') : t('surface.browser.reload')} disabled={!currentURL && !failure && !failedUrl && !crashed} onClick={handleReloadOrStop}>
        {loading ? <X size={15} /> : <RotateCw size={15} />}
      </button>
      <input
        ref={addressRef}
        className="browser-address"
        aria-label={t('surface.browser.address')}
        placeholder={t('surface.browser.addressPlaceholder')}
        value={address}
        spellCheck={false}
        autoCorrect="off"
        autoCapitalize="off"
        onChange={event => setAddress(event.target.value)}
        onFocus={event => event.target.select()}
        onBlur={() => setAddress(currentURL)}
        onKeyDown={event => {
          if (event.key === 'Escape') {
            event.preventDefault()
            setAddress(currentURL)
            event.currentTarget.blur()
          }
        }}
      />
      {(loading || (opened && !partition && !failure)) && <LoaderCircle className="spin browser-loading" size={14} aria-hidden="true" />}
      <button
        type="button"
        className="icon-button"
        aria-label={t('surface.browser.openExternal')}
        disabled={!currentURL}
        onClick={() => void Promise.resolve(window.agentsDock.native.openExternal(currentURL)).catch(() => undefined)}
      >
        <ExternalLink size={15} />
      </button>
    </form>
    <div className="browser-view-frame">
      {opened && partition && <webview key={viewInstance} ref={viewRef} className="browser-view" src={viewSrc} partition={partition} />}
      {!currentURL && <div className="browser-surface-empty">{t('surface.browser.empty')}</div>}
      {failure && <div className="browser-surface-notice" role="alert">{failure}</div>}
    </div>
  </div>
}
