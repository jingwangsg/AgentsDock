import type { Surface, UpdateSurfaceInput } from '../types'

/** The user's rename wins; otherwise a browser tab shows its page title and a terminal tab its shell's title, or "Terminal". */
export function surfaceTitle(surface: Surface, shellTitle?: string | null): string {
  if (surface.name) return surface.name
  return surface.kind === 'browser' ? surface.page_title || 'Browser' : shellTitle || 'Terminal'
}

/** List and header meta line: the shell's directory (as it last reported it), or the page's host. */
export function surfaceSubline(surface: Surface, shellCwd?: string | null): string {
  if (surface.kind === 'terminal') {
    const parts = (shellCwd || surface.cwd || '').split('/').filter(Boolean)
    return parts.slice(-2).join(' / ') || 'Terminal'
  }
  if (!surface.url) return 'Browser'
  try {
    return new URL(surface.url).host || surface.url
  } catch {
    return surface.url
  }
}

/**
 * Asks for a tab's name and resolves the patch to send, or null when cancelled or unchanged.
 * An emptied name drops the rename, so the default title (page or shell title, or "Terminal") returns.
 */
export async function promptSurfaceRename(
  surface: Surface,
  promptText: (options: { title: string; initialValue: string; confirmLabel: string; placeholder: string; allowEmpty?: boolean }) => Promise<string | null>,
  shellTitle?: string | null,
): Promise<UpdateSurfaceInput | null> {
  const initialValue = surfaceTitle(surface, shellTitle)
  const value = await promptText({
    title: 'Rename Tab',
    initialValue,
    confirmLabel: 'Rename',
    placeholder: surface.kind === 'terminal' ? 'Terminal' : 'Browser',
    allowEmpty: true,
  })
  // Accepting the shell's live title unchanged would freeze it as the name.
  if (value === null || (shellTitle && value === initialValue)) return null
  const name = value.trim() || null
  return name === surface.name ? null : { name }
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
  if (/^https?:\/\//i.test(value)) {
    if (/^https?:\/\/(?:\s|\/)/i.test(value)) return null
    return validWebURL(value)
  }
  if (!/\s/.test(value)) {
    if (/^(?:\[[0-9a-f:.]+\]|(?:[\w-]+\.)*localhost|\d{1,3}(?:\.\d{1,3}){3})(?::\d+)?(?:[/?#]\S*)?$/i.test(value)) {
      return validWebURL(`http://${value}`)
    }
    if (/^[\w-]+:[1-9]\d*(?:[/?#]\S*)?$/i.test(value)) {
      return validWebURL(`http://${value}`)
    }
    if (/^[\w-]+(?:\.[\w-]+)+(?::\d+)?(?:[/?#]\S*)?$/i.test(value)) {
      return validWebURL(`https://${value}`)
    }
    // Other schemes (file:, javascript:, …) are not web pages.
    if (/^[a-z][a-z0-9+.-]*:/i.test(value)) return null
  }
  return `https://duckduckgo.com/?q=${encodeURIComponent(value)}`
}
