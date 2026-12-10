import * as Popover from '@radix-ui/react-popover'
import { LoaderCircle, MessageCircleQuestion, Trash2, X } from 'lucide-react'
import { useCallback, useId, useRef, useSyncExternalStore } from 'react'
import { t } from '@shared/i18n'
import { sideQuestionsAvailable, type SideQuestionScope } from '@shared/side-questions'
import type { Session } from '@shared/types'
import { useLocale } from '../lib/i18n'
import { SideChatController } from '../lib/side-chat'
import { useTransientClose } from '../lib/transient-close'
import { useAppStore } from '../store/app-store'
import { SideQuestionPanel } from './SideQuestionPanel'

export function SideChatPopover({ session, scope, controller, open, focusVersion, onOpenChange }: {
  session: Session; scope: SideQuestionScope; controller: SideChatController
  open: boolean; focusVersion: number; onOpenChange: (open: boolean) => void
}) {
  useLocale()
  const titleId = useId()
  const content = useRef<HTMLDivElement>(null)
  useTransientClose(open, () => onOpenChange(false))
  const subscribe = useCallback((listener: () => void) => controller.subscribe(scope, session.id, listener), [controller, scope.profileId, scope.profileGeneration, scope.serverIdentity, session.id])
  const getSnapshot = useCallback(() => controller.snapshot(scope, session.id), [controller, scope.profileId, scope.profileGeneration, scope.serverIdentity, session.id])
  const snapshot = useSyncExternalStore(subscribe, getSnapshot)
  const listed = useAppStore(state => sideQuestionsAvailable(state.health, session.backend))
  // Codex and Claude keep the button on a server that does not list them (an older one, or one that has
  // not answered yet): the panel says what is missing. Any other backend has it where the server lists it.
  if (window.agentsDock.sharedChat || !(listed || session.backend === 'codex' || session.backend === 'claude')) return null
  return <div className="side-chat-anchor">
    <Popover.Root open={open} onOpenChange={onOpenChange}>
      <Popover.Trigger asChild>
        <button type="button" className={`icon-button side-chat-trigger${open ? ' active' : ''}`}
          aria-label={t('sideChat.title')} title={t('sideChat.title')}><MessageCircleQuestion size={18} /></button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content ref={content} className="side-chat-popover" side="top" align="end" sideOffset={8} collisionPadding={12}
          aria-labelledby={titleId}
          onInteractOutside={event => {
            const target = event.target as HTMLElement | null
            if (target?.closest('.dialog-overlay, .media-dialog, [role="dialog"][aria-modal="true"]')) event.preventDefault()
          }}
          onFocusOutside={event => {
            const target = event.target as HTMLElement | null
            if (target?.closest('.dialog-overlay, .media-dialog, [role="dialog"][aria-modal="true"]')) event.preventDefault()
          }}
          onEscapeKeyDown={event => {
            if (document.querySelector('.dialog-overlay, .media-dialog, [role="dialog"][aria-modal="true"], .side-chat-selection-bar')) event.preventDefault()
          }}
          onOpenAutoFocus={event => {
            // The conversation input owns autofocus; do not focus Clear instead.
            const input = content.current?.querySelector<HTMLTextAreaElement>('textarea')
            if (input && !input.disabled) { event.preventDefault(); input.focus({ preventScroll: true }) }
          }}>
          <header className="side-chat-heading">
            <h3 id={titleId}><MessageCircleQuestion size={16} />{t('sideChat.title')}</h3>
            <button type="button" className="icon-button" aria-label={t('sideChat.clear')} title={t('sideChat.clear')}
              disabled={Boolean(snapshot.clearing)}
              onClick={() => controller.clear(scope, session.id)}>
              {snapshot.clearing ? <LoaderCircle className="spin" size={15} /> : <Trash2 size={15} />}
            </button>
            <Popover.Close asChild><button type="button" className="icon-button" aria-label={t('sideChat.close')} title={t('sideChat.close')}><X size={16} /></button></Popover.Close>
          </header>
          <SideQuestionPanel session={session} scope={scope} controller={controller} focusVersion={focusVersion} />
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  </div>
}
