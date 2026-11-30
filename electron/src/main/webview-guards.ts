import type { BrowserWindow, Session } from 'electron'
import { isToggleSidebarChord } from '../shared/shortcuts'

export const BROWSER_PARTITION_PREFIX = 'persist:agentsdock-browser-'

export function isWebPageURL(value: string): boolean {
  try {
    return ['http:', 'https:'].includes(new URL(value).protocol)
  } catch {
    return false
  }
}

export function isAllowedBrowserPartition(partition: unknown): partition is string {
  return typeof partition === 'string' && partition.startsWith(BROWSER_PARTITION_PREFIX)
}

const ALLOWED_BROWSER_TAB_PERMISSIONS = new Set([
  'clipboard-sanitized-write',
  'fullscreen',
  'pointerLock'
])

const BLOCKED_GUEST_NAVIGATION_PROTOCOLS = new Set([
  'file:',
  'devtools:',
  'chrome:',
  'chrome-extension:',
  'chrome-untrusted:',
  'agentsdock-media:',
  'agentsdock-canvas:'
])

export function isAllowedBrowserNavigationURL(value: string): boolean {
  return value === 'about:blank' || isWebPageURL(value)
}

export function isBlockedBrowserGuestNavigationURL(value: string): boolean {
  try {
    return BLOCKED_GUEST_NAVIGATION_PROTOCOLS.has(new URL(value).protocol)
  } catch {
    return false
  }
}

export function denySessionPermissions(
  target: Pick<Session, 'setPermissionCheckHandler' | 'setPermissionRequestHandler'>
): void {
  target.setPermissionCheckHandler(() => false)
  target.setPermissionRequestHandler((_webContents, _permission, callback) => callback(false))
}

export function configureBrowserTabPermissions(
  target: Pick<Session, 'setPermissionCheckHandler' | 'setPermissionRequestHandler'>
): void {
  target.setPermissionCheckHandler((_webContents, permission) => ALLOWED_BROWSER_TAB_PERMISSIONS.has(permission))
  target.setPermissionRequestHandler((_webContents, permission, callback) => {
    callback(ALLOWED_BROWSER_TAB_PERMISSIONS.has(permission))
  })
}

export interface BrowserWebviewGuardOptions {
  /** When supplied, only partitions currently prepared by AppService may attach a <webview>. */
  isPreparedPartition?: (partition: string) => boolean
}

export function installBrowserWebviewGuards(
  window: Pick<BrowserWindow, 'webContents'>,
  platform: NodeJS.Platform = process.platform,
  options?: BrowserWebviewGuardOptions
): void {
  // Browser tabs are plain web pages inside <webview>: no preload, no Node, sandboxed like the app.
  window.webContents.on('will-attach-webview', (event, webPreferences, params) => {
    delete webPreferences.preload
    webPreferences.nodeIntegration = false
    webPreferences.nodeIntegrationInSubFrames = false
    webPreferences.nodeIntegrationInWorker = false
    webPreferences.contextIsolation = true
    webPreferences.sandbox = true
    webPreferences.webSecurity = true
    webPreferences.allowRunningInsecureContent = false
    webPreferences.plugins = false
    webPreferences.experimentalFeatures = false
    webPreferences.webviewTag = false
    if (!isAllowedBrowserPartition(params.partition)) {
      event.preventDefault()
      return
    }
    if (options?.isPreparedPartition && !options.isPreparedPartition(params.partition)) {
      event.preventDefault()
      return
    }
    // A tab shows about:blank until it has an address.
    if (!isAllowedBrowserNavigationURL(params.src)) event.preventDefault()
  })
  window.webContents.on('did-attach-webview', (_event, guest) => {
    guest.on('will-navigate', (event, url) => {
      if (isBlockedBrowserGuestNavigationURL(url)) event.preventDefault()
    })
    guest.on('will-frame-navigate', (details, maybeUrl?: unknown) => {
      const url = typeof maybeUrl === 'string' ? maybeUrl : details?.url
      if (typeof url === 'string' && isBlockedBrowserGuestNavigationURL(url)) details.preventDefault()
    })
    guest.on('will-redirect', (event, url) => {
      if (isBlockedBrowserGuestNavigationURL(url)) event.preventDefault()
    })
    // Pop-ups open in the tab itself; window.open() with no address would only blank the page.
    guest.setWindowOpenHandler(({ url }) => {
      if (isWebPageURL(url) && !guest.isDestroyed?.()) void guest.loadURL(url).catch(() => undefined)
      return { action: 'deny' }
    })
    // Keys typed into the page stay in its guest process. Menu accelerators still fire, but the
    // sidebar toggle is not one, so relay that chord to the renderer like a menu command.
    guest.on('before-input-event', (event, input) => {
      if (input.type !== 'keyDown') return
      const chord = { key: input.key, metaKey: input.meta, ctrlKey: input.control, altKey: input.alt, shiftKey: input.shift }
      if (!isToggleSidebarChord(chord, platform === 'darwin' ? 'mac' : 'other')) return
      event.preventDefault()
      if (!window.webContents.isDestroyed?.()) {
        window.webContents.send('native:menu', { command: 'toggle-sidebar' })
      }
    })
  })
}
