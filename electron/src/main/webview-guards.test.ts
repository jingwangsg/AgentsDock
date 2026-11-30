// @vitest-environment node
import { EventEmitter } from 'node:events'
import { describe, expect, it, vi } from 'vitest'
import {
  configureBrowserTabPermissions,
  denySessionPermissions,
  installBrowserWebviewGuards,
  isAllowedBrowserNavigationURL,
  isAllowedBrowserPartition,
  isBlockedBrowserGuestNavigationURL
} from './webview-guards'

describe('webview-guards', () => {
  it('denies all permission checks and requests on the default app session', () => {
    let checkHandler: (() => boolean) | undefined
    let requestHandler: ((_wc: unknown, _perm: unknown, cb: (allowed: boolean) => void) => void) | undefined
    denySessionPermissions({
      setPermissionCheckHandler(handler) { checkHandler = handler as () => boolean },
      setPermissionRequestHandler(handler) { requestHandler = handler as typeof requestHandler }
    })
    expect(checkHandler?.()).toBe(false)
    const cb = vi.fn()
    requestHandler?.({}, 'fullscreen', cb)
    expect(cb).toHaveBeenCalledWith(false)
  })

  it('allows only clipboard-sanitized-write, fullscreen, and pointerLock on browser tab sessions and denies sensitive permissions', () => {
    let checkHandler: ((_wc: unknown, perm: string) => boolean) | undefined
    let requestHandler: ((_wc: unknown, perm: string, cb: (allowed: boolean) => void) => void) | undefined
    configureBrowserTabPermissions({
      setPermissionCheckHandler(handler) { checkHandler = handler as typeof checkHandler },
      setPermissionRequestHandler(handler) { requestHandler = handler as typeof requestHandler }
    })

    for (const allowed of ['clipboard-sanitized-write', 'fullscreen', 'pointerLock']) {
      expect(checkHandler?.({}, allowed)).toBe(true)
      const cb = vi.fn()
      requestHandler?.({}, allowed, cb)
      expect(cb).toHaveBeenCalledWith(true)
    }

    const deniedPermissions = [
      'media', 'mediaKeySystem', 'geolocation', 'notifications', 'midi', 'midiSysex',
      'openExternal', 'display-capture', 'clipboard-read', 'hid', 'usb',
      'serial', 'fileSystem', 'window-management', 'keyboardLock', 'speaker-selection',
      'idle-detection', 'storage-access', 'top-level-storage-access', 'unknown'
    ]
    for (const denied of deniedPermissions) {
      expect(checkHandler?.({}, denied)).toBe(false)
      const cb = vi.fn()
      requestHandler?.({}, denied, cb)
      expect(cb).toHaveBeenCalledWith(false)
    }
  })

  it('enforces browser partition/src on attach and blocks only dangerous internal schemes on guest navigation', async () => {
    expect(isAllowedBrowserPartition('persist:agentsdock-browser-abc')).toBe(true)
    expect(isAllowedBrowserPartition('persist:other')).toBe(false)
    expect(isAllowedBrowserPartition(undefined)).toBe(false)
    expect(isAllowedBrowserNavigationURL('about:blank')).toBe(true)
    expect(isAllowedBrowserNavigationURL('https://example.com')).toBe(true)
    expect(isAllowedBrowserNavigationURL('file:///etc/passwd')).toBe(false)
    expect(isAllowedBrowserNavigationURL('javascript:alert(1)')).toBe(false)

    for (const blocked of [
      'file:///etc/passwd',
      'FILE:///etc/passwd',
      'devtools://devtools/bundled/inspector.html',
      'chrome://settings',
      'chrome-extension://abcdef/popup.html',
      'agentsdock-media://item/1',
      'agentsdock-canvas://doc/1'
    ]) {
      expect(isBlockedBrowserGuestNavigationURL(blocked)).toBe(true)
    }
    for (const allowed of [
      'https://example.com/ok',
      'about:blank',
      'mailto:user@example.com',
      'blob:https://example.com/1234',
      'myapp://callback?code=1'
    ]) {
      expect(isBlockedBrowserGuestNavigationURL(allowed)).toBe(false)
    }

    const webContents = Object.assign(new EventEmitter(), { send: vi.fn() })
    installBrowserWebviewGuards({ webContents } as never, 'darwin')

    const badPartitionEvent = { preventDefault: vi.fn() }
    const badPrefs: Record<string, unknown> = { preload: '/evil.js' }
    webContents.emit('will-attach-webview', badPartitionEvent, badPrefs, {
      partition: 'persist:not-browser',
      src: 'https://example.com'
    })
    expect(badPartitionEvent.preventDefault).toHaveBeenCalledOnce()
    expect(badPrefs.preload).toBeUndefined()
    expect(badPrefs.sandbox).toBe(true)

    const badSrcEvent = { preventDefault: vi.fn() }
    webContents.emit('will-attach-webview', badSrcEvent, {}, {
      partition: 'persist:agentsdock-browser-1',
      src: 'file:///etc/passwd'
    })
    expect(badSrcEvent.preventDefault).toHaveBeenCalledOnce()

    const okEvent = { preventDefault: vi.fn() }
    webContents.emit('will-attach-webview', okEvent, {}, {
      partition: 'persist:agentsdock-browser-1',
      src: 'about:blank'
    })
    expect(okEvent.preventDefault).not.toHaveBeenCalled()

    let windowOpenHandler: ((details: { url: string }) => { action: string }) | undefined
    const loadURL = vi.fn().mockRejectedValue(new Error('ERR_ABORTED'))
    const guest = Object.assign(new EventEmitter(), {
      loadURL,
      setWindowOpenHandler(handler: typeof windowOpenHandler) { windowOpenHandler = handler }
    })
    webContents.emit('did-attach-webview', {}, guest)

    for (const url of ['file:///etc/passwd', 'devtools://devtools/bundled/inspector.html', 'agentsdock-media://1', 'agentsdock-canvas://1']) {
      const navBlocked = { preventDefault: vi.fn() }
      guest.emit('will-navigate', navBlocked, url)
      expect(navBlocked.preventDefault).toHaveBeenCalledOnce()

      const redirectBlocked = { preventDefault: vi.fn() }
      guest.emit('will-redirect', redirectBlocked, url)
      expect(redirectBlocked.preventDefault).toHaveBeenCalledOnce()
    }

    for (const url of ['https://example.com/ok', 'mailto:test@example.com', 'blob:https://example.com/1', 'myapp://oauth']) {
      const navAllowed = { preventDefault: vi.fn() }
      guest.emit('will-navigate', navAllowed, url)
      expect(navAllowed.preventDefault).not.toHaveBeenCalled()

      const redirectAllowed = { preventDefault: vi.fn() }
      guest.emit('will-redirect', redirectAllowed, url)
      expect(redirectAllowed.preventDefault).not.toHaveBeenCalled()
    }

    // Rejected guest.loadURL from setWindowOpenHandler must not become an unhandled rejection.
    expect(windowOpenHandler?.({ url: 'https://example.com/popup' })).toEqual({ action: 'deny' })
    expect(loadURL).toHaveBeenCalledWith('https://example.com/popup')
    await Promise.resolve()

    // chrome-untrusted: and subframe navigation to blocked schemes are denied.
    expect(isBlockedBrowserGuestNavigationURL('chrome-untrusted://terminal/')).toBe(true)
    const frameNavBlocked = { url: 'file:///etc/passwd', preventDefault: vi.fn() }
    guest.emit('will-frame-navigate', frameNavBlocked)
    expect(frameNavBlocked.preventDefault).toHaveBeenCalledOnce()

    // Hardened webPreferences and prepared-partition gating on will-attach-webview.
    const prepared = new Set(['persist:agentsdock-browser-ok'])
    const gatedWebContents = Object.assign(new EventEmitter(), { send: vi.fn(), isDestroyed: () => true })
    installBrowserWebviewGuards({ webContents: gatedWebContents } as never, 'darwin', {
      isPreparedPartition: partition => prepared.has(partition)
    })
    const unpreparedEvent = { preventDefault: vi.fn() }
    const prefs: Record<string, unknown> = { preload: '/evil.js', webSecurity: false, plugins: true, webviewTag: true }
    gatedWebContents.emit('will-attach-webview', unpreparedEvent, prefs, {
      partition: 'persist:agentsdock-browser-unprepared',
      src: 'https://example.com'
    })
    expect(unpreparedEvent.preventDefault).toHaveBeenCalledOnce()
    expect(prefs).toMatchObject({
      nodeIntegration: false,
      nodeIntegrationInSubFrames: false,
      nodeIntegrationInWorker: false,
      contextIsolation: true,
      sandbox: true,
      webSecurity: true,
      allowRunningInsecureContent: false,
      plugins: false,
      experimentalFeatures: false,
      webviewTag: false
    })

    const preparedEvent = { preventDefault: vi.fn() }
    gatedWebContents.emit('will-attach-webview', preparedEvent, {}, {
      partition: 'persist:agentsdock-browser-ok',
      src: 'https://example.com'
    })
    expect(preparedEvent.preventDefault).not.toHaveBeenCalled()

    // Relaying shortcut after host webContents is destroyed must not send or throw.
    const guest2 = Object.assign(new EventEmitter(), { loadURL: vi.fn(), setWindowOpenHandler: vi.fn() })
    gatedWebContents.emit('did-attach-webview', {}, guest2)
    guest2.emit('before-input-event', { preventDefault: vi.fn() }, {
      type: 'keyDown', key: 'b', meta: true, control: false, alt: false, shift: false
    })
    expect(gatedWebContents.send).not.toHaveBeenCalled()
  })
})
