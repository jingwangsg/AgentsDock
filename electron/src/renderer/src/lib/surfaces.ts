import { t } from '@shared/i18n'
import type { Surface } from '@shared/types'
import { workingDirectoryTail } from './format'

/** The user's rename wins; otherwise a browser tab shows its page title and a terminal tab its shell's title, or "Terminal". */
export function surfaceTitle(surface: Surface, shellTitle?: string | null): string {
  if (surface.name) return surface.name
  return surface.kind === 'browser' ? surface.page_title || t('surface.browser') : shellTitle || t('surface.terminal')
}

/** Sidebar and header meta line: the shell's directory (as it last reported it), or the page's host. */
export function surfaceSubline(surface: Surface, shellCwd?: string | null): string {
  if (surface.kind === 'terminal') return workingDirectoryTail(shellCwd || surface.cwd) || t('surface.terminal')
  if (!surface.url) return t('surface.browser')
  try {
    return new URL(surface.url).host || surface.url
  } catch {
    return surface.url
  }
}

function validWebURL(candidate: string): string | null {
  try {
    const parsed = new URL(candidate)
    return (parsed.protocol === 'http:' || parsed.protocol === 'https:') && parsed.hostname ? candidate : null
  } catch {
    return null
  }
}

/** Turns what was typed into the address bar into a page to load: a URL, a bare host, or a web search. */
export function browserAddressURL(raw: string): string | null {
  const value = raw.trim()
  if (!value) return null
  if (/^https?:\/\//i.test(value)) return validWebURL(value)
  if (/^\[[0-9a-f:]+\](:\d+)?([/?#]\S*)?$/i.test(value)) {
    const parsed = validWebURL(`http://${value}`)
    if (parsed) return parsed
  }
  if (/^((?:[\w-]+\.)*localhost|127\.0\.0\.1|\d{1,3}(\.\d{1,3}){3})(:\d+)?([/?#]\S*)?$/i.test(value)) {
    const parsed = validWebURL(`http://${value}`)
    if (parsed) return parsed
  }
  if (/^[\w-]+(\.[\w-]+)+(:\d+)?([/?#]\S*)?$/i.test(value)) {
    const parsed = validWebURL(`https://${value}`)
    if (parsed) return parsed
  }
  const hostPort = /^([a-z0-9](?:[a-z0-9-]*[a-z0-9])?):(\d+)([/?#]\S*)?$/i.exec(value)
  if (hostPort) {
    const port = Number(hostPort[2])
    if (port >= 1 && port <= 65_535) {
      const parsed = validWebURL(`http://${value}`)
      if (parsed) return parsed
    }
  }
  // Other schemes (file:, javascript:, …) are not web pages; queries with spaces search normally.
  if (!/\s/.test(value) && /^[a-z][a-z0-9+.-]*:/i.test(value)) return null
  return `https://duckduckgo.com/?q=${encodeURIComponent(value)}`
}
