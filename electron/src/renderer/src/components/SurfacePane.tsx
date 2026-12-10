// Localized display strings use semantic catalog keys.
import { t } from '@shared/i18n'
import { useLocale } from '../lib/i18n'
import { useEffect, useRef, useState } from 'react'
import { Globe, PanelLeft, SquareTerminal } from 'lucide-react'
import type { Surface } from '@shared/types'
import { surfaceSubline, surfaceTitle } from '../lib/surfaces'
import { useTerminalStatus } from '../lib/terminal-status'
import { useAppStore } from '../store/app-store'
import { BrowserSurface } from './BrowserSurface'
import { isImeComposingKeyEvent } from '../lib/ime'
import { ShortcutTooltip } from './ShortcutTooltip'
import { TerminalSurface } from './TerminalSurface'

/** Every tab stays mounted so shells and pages survive switching; only the selected one is shown. */
export function SurfaceStack({ surfaces, selectedId, sidebarVisible, onSidebarToggle }: {
  surfaces: Surface[]
  selectedId: string | null
  sidebarVisible: boolean
  onSidebarToggle: () => void
}) {
  return <div className="surface-stack" hidden={!selectedId}>
    {surfaces.map(surface => <SurfacePane key={surface.id} surface={surface} active={surface.id === selectedId} sidebarVisible={sidebarVisible} onSidebarToggle={onSidebarToggle} />)}
  </div>
}

function SurfacePane({ surface, active, sidebarVisible, onSidebarToggle }: {
  surface: Surface
  active: boolean
  sidebarVisible: boolean
  onSidebarToggle: () => void
}) {
  useLocale()
  const status = useTerminalStatus(surface.id)
  const displayTitle = surfaceTitle(surface, status.title)
  // The shell retitles its tab while it runs. The field shows that live title, and freezes it
  // while focused so an edit never lands in a title that changed underneath it.
  const [draft, setDraft] = useState<string | null>(null)
  const draftStart = useRef('')
  const cancellingRef = useRef(false)
  const title = draft ?? displayTitle
  const titleInput = useRef<HTMLInputElement | null>(null)
  useEffect(() => {
    let frame: number | null = null
    const rename = (event: Event) => {
      if ((event as CustomEvent<{ surfaceId?: string }>).detail?.surfaceId !== surface.id) return
      // The sidebar selects this tab first; focus once React has shown it.
      if (frame !== null) window.cancelAnimationFrame(frame)
      frame = window.requestAnimationFrame(() => {
        frame = null
        titleInput.current?.focus()
        titleInput.current?.select()
      })
    }
    window.addEventListener('agentsdock:rename-surface', rename)
    return () => {
      if (frame !== null) window.cancelAnimationFrame(frame)
      window.removeEventListener('agentsdock:rename-surface', rename)
    }
  }, [surface.id])
  // An emptied field drops the rename, so the default title (page or shell title, or "Terminal") returns.
  const save = () => {
    const cancelled = cancellingRef.current
    cancellingRef.current = false
    setDraft(null)
    if (cancelled || draft === null || draft === draftStart.current) return
    const name = draft.trim() || null
    if (name !== surface.name) void useAppStore.getState().updateSurface(surface.id, { name })
  }
  const Icon = surface.kind === 'terminal' ? SquareTerminal : Globe
  return <div className="surface-pane" hidden={!active}>
    <header className="chat-header surface-header">
      <div className="title-block">
        <div className="editable-title">
          <Icon size={14} aria-hidden="true" />
          <input
            ref={titleInput}
            aria-label={t('surface.rename', { name: displayTitle })}
            value={title}
            size={Math.max(1, Array.from(title).length)}
            onFocus={() => { cancellingRef.current = false; draftStart.current = displayTitle; setDraft(displayTitle) }}
            onChange={event => setDraft(event.target.value)}
            onBlur={save}
            onKeyDown={event => {
              if (isImeComposingKeyEvent(event)) return
              if (event.key === 'Enter') {
                event.currentTarget.blur()
              } else if (event.key === 'Escape') {
                event.preventDefault()
                cancellingRef.current = true
                setDraft(null)
                event.currentTarget.blur()
              }
            }}
          />
        </div>
        <small>{surfaceSubline(surface, status.cwd)}</small>
      </div>
      <div className="header-actions">
        {!sidebarVisible && <ShortcutTooltip shortcut="toggleSidebar" label={t('ui.sidebar.showChatList')}><button className="icon-button" aria-label={t('ui.sidebar.showChatList')} onClick={onSidebarToggle}><PanelLeft size={16} /></button></ShortcutTooltip>}
      </div>
    </header>
    {surface.kind === 'terminal'
      ? <TerminalSurface surface={surface} active={active} />
      : <BrowserSurface surface={surface} active={active} />}
  </div>
}
