import { t } from '@shared/i18n'
import { runtimeCatalogOptions, runtimeEffortAfterModelChange, runtimeSelectionError } from '@shared/runtime-catalog'
import { agentFileBelongsToSession } from '@shared/session-files'
import { SIDE_QUESTION_MAX_ATTACHMENTS } from '@shared/side-questions'
import type { AgentFile, CanvasCommentInput, CanvasCommentMode, NativeFileRef, Session } from '@shared/types'
import { LoaderCircle, Paperclip, Pencil, RotateCcw, X } from 'lucide-react'
import { useRef } from 'react'
import { useStore, type StoreApi } from 'zustand'
import { interactiveClientCapabilities, useAppStore } from '../store/app-store'

interface Attachment {
  ref: NativeFileRef
  file?: AgentFile
  failed?: boolean
}

interface Draft {
  body: string
  model?: string
  manual?: string
  attachments: Attachment[]
  choosing?: boolean
  pickerError?: 'limit' | 'failed'
  sending?: boolean
  submitError?: string
}

export type CanvasCommentDrafts = Record<string, Draft>
const empty: Draft = { body: '', attachments: [] }

export function CanvasCommentComposer({ session, revision, drafts, draftId, placeholder, isCurrent, onSubmit }: {
  session: Session
  revision: number
  drafts: StoreApi<CanvasCommentDrafts>
  draftId: string
  placeholder: string
  isCurrent: () => boolean
  onSubmit: (input: CanvasCommentInput) => Promise<boolean>
}) {
  const textarea = useRef<HTMLTextAreaElement>(null)
  const draft = useStore(drafts, state => state[draftId] ?? empty)
  const latest = () => drafts.getState()[draftId] ?? empty
  const update = (patch: Partial<Draft>) => drafts.setState({ [draftId]: { ...latest(), ...patch } })
  const health = useAppStore(state => state.health)
  const catalog = useAppStore(state => state.runtimeCatalog)
  const canvas = health?.capabilities?.canvas_v1
  const supported = canvas?.comments === true && canvas.comment_options === true
  const parentModel = session.model?.trim() ?? ''
  const model = draft.manual?.trim() ?? draft.model ?? parentModel
  const changed = model !== parentModel
  const models = supported ? runtimeCatalogOptions(catalog, session.backend, 'models', session.model, session.codex_provider, session.codex_provider_catalog) : []
  const selected = models.find(option => option.value === model)
  const runtimeError = supported && runtimeSelectionError(health, catalog, session.backend, model || null, session.codex_provider, session.codex_provider_catalog)
  const unsupportedDraft = !supported && (changed || draft.attachments.length > 0 || draft.manual !== undefined)
  const uploadFailed = draft.pickerError === 'failed' || draft.attachments.some(item => item.failed)
  const fileIds = draft.attachments.flatMap(item => item.file ? [item.file.id] : [])
  const invalidModel = supported && (selected?.locked || (draft.manual !== undefined ? !model : !selected))
  const disabled = draft.sending || draft.choosing || unsupportedDraft || Boolean(runtimeError) || invalidModel
    || fileIds.length !== draft.attachments.length || (!draft.body.trim() && !fileIds.length)

  const upload = async (refs: NativeFileRef[], retry?: Attachment) => {
    if (!isCurrent() || useAppStore.getState().health?.capabilities?.canvas_v1?.comment_options !== true) return
    const batch = refs.map(ref => ({ ref }))
    const attachments = latest().attachments
    update({ attachments: retry ? attachments.map(item => item === retry ? batch[0] : item) : [...attachments, ...batch] })
    let files: AgentFile[] = []
    try {
      const uploaded = await window.agentsDock.files.upload(session.id, refs.map(ref => ref.path))
      if (isCurrent()) files = uploaded
    } catch {
      // Keep the native selections for a user-initiated retry.
    }
    update({ attachments: latest().attachments.map(item => {
      // Match the attempt, not a path that could have been removed and chosen again.
      const index = batch.indexOf(item)
      if (index < 0) return item
      const file = files[index]
      return file?.id && agentFileBelongsToSession(file, session.id) ? { ...item, file } : { ...item, failed: true }
    }) })
  }

  const choose = async () => {
    if (!isCurrent()) return
    update({ choosing: true, pickerError: undefined })
    try {
      const chosen = await window.agentsDock.files.choose()
      if (!textarea.current || !isCurrent()) return
      const paths = new Set(latest().attachments.map(item => item.ref.path))
      const refs: NativeFileRef[] = []
      for (const ref of chosen) {
        if (paths.has(ref.path)) continue
        paths.add(ref.path)
        refs.push(ref)
      }
      if (paths.size > SIDE_QUESTION_MAX_ATTACHMENTS) {
        update({ pickerError: 'limit' })
        return
      }
      if (refs.length) void upload(refs)
    } catch {
      update({ pickerError: 'failed' })
    } finally {
      update({ choosing: false })
    }
  }

  const submit = async (mode: CanvasCommentMode) => {
    if (disabled || latest().sending || !isCurrent()) return
    const input: CanvasCommentInput = {
      mode, body: draft.body.trim(), revision, side_chat: true,
      client_capabilities: interactiveClientCapabilities(session, health)
    }
    if (changed) {
      input.model = model || null
      input.effort = runtimeEffortAfterModelChange(catalog, session.backend, input.model, session.effort, session.codex_provider, session.codex_provider_catalog)
    }
    if (fileIds.length) input.file_ids = [...new Set(fileIds)]
    update({ sending: true, submitError: undefined })
    try {
      if (await onSubmit(input)) drafts.setState({ [draftId]: empty })
      else update({ sending: false })
    } catch (error) {
      update({ sending: false, submitError: error instanceof Error ? error.message : String(error) })
    }
  }

  return <>
    <textarea ref={textarea} value={draft.body} placeholder={placeholder} aria-label={placeholder} readOnly={draft.sending}
      onChange={event => update({ body: event.target.value })} />
    {draft.attachments.length > 0 && <div className="canvas-comment-attachments">
      {draft.attachments.map(item => {
        const name = item.file?.filename ?? item.ref.name
        const pending = !item.file && !item.failed
        return <div className="canvas-comment-file" key={item.ref.path}>
          {pending ? <span role="status" aria-label={t('ui.Composer.uploading_222aa45', { filename: name })}><LoaderCircle size={13} className="spin" /></span>
            : <Paperclip size={13} aria-hidden="true" />}
          <span title={name}>{name}</span>
          {item.failed && supported && <button type="button" className="icon-button" aria-label={t('canvas.retryAttachment', { filename: name })}
            title={t('editor.retry')} onClick={() => void upload([item.ref], item)}><RotateCcw size={13} /></button>}
          <button type="button" className="icon-button" aria-label={t('ui.Composer.remove_6f8460e', { filename: name })} disabled={draft.sending}
            onClick={() => update({ attachments: latest().attachments.filter(other => other !== item), pickerError: undefined })}><X size={13} /></button>
        </div>
      })}
    </div>}
    <div className="canvas-comment-submit">
      {supported && <>
        {draft.manual !== undefined
          ? <input className="canvas-comment-model" aria-label={t('codexAuth.model')} maxLength={256} autoComplete="off" spellCheck={false}
            title={t('codexProvider.manualModelHelp')} autoFocus disabled={draft.sending} value={draft.manual} onChange={event => update({ manual: event.target.value })} />
          : <select className="canvas-comment-model" aria-label={t('ui.Composer.RuntimeMenu.model_5e2c614')} title={selected?.label}
            value={model} disabled={draft.sending} onChange={event => update({ model: event.target.value === parentModel ? undefined : event.target.value })}>
            {!selected && <option disabled value={model}>{model} · {t('providerUsage.unavailable')}</option>}
            {models.map(option => <option key={option.value} value={option.value} disabled={option.locked}
              title={option.locked_reason ?? option.description ?? undefined}>{option.label}</option>)}
          </select>}
        {session.backend === 'codex' && session.codex_provider === 'custom' && <button type="button" className="icon-button"
          aria-label={t(draft.manual === undefined ? 'codexProvider.manualModel' : 'codexAuth.cancel')} disabled={draft.sending}
          onClick={() => update({ manual: draft.manual === undefined ? model : undefined })}>
          {draft.manual === undefined ? <Pencil size={14} /> : <X size={14} />}
        </button>}
        <button type="button" className="icon-button canvas-comment-attach" title={t('sideChat.attach')} aria-label={t('sideChat.attach')}
          disabled={draft.sending || draft.choosing || draft.attachments.length >= SIDE_QUESTION_MAX_ATTACHMENTS || !window.agentsDock.files?.choose || !window.agentsDock.files?.upload}
          onClick={() => void choose()}><Paperclip size={15} /></button>
      </>}
      <button type="button" className="quiet-button" disabled={disabled} title={t('canvas.askHint')} onClick={() => void submit('ask')}>{t('canvas.modeAsk')}</button>
      <button type="button" className="primary-button" disabled={disabled} title={t('canvas.editHint')} onClick={() => void submit('edit')}>{t('canvas.modeEdit')}</button>
    </div>
    {!supported && <small>{t('canvas.commentOptionsUpdate')}</small>}
    {unsupportedDraft && <button type="button" className="quiet-button" disabled={draft.sending}
      onClick={() => drafts.setState({ [draftId]: { ...empty, body: draft.body } })}>{t('canvas.clearCommentOptions')}</button>}
    {runtimeError && <div className="canvas-comment-error" role="alert">{runtimeError}</div>}
    {draft.pickerError === 'limit' && <div className="canvas-comment-error" role="alert">{t('canvas.attachmentLimit', { count: SIDE_QUESTION_MAX_ATTACHMENTS })}</div>}
    {uploadFailed && <div className="canvas-comment-error" role="alert">{t('sideChat.uploadFailed')}</div>}
    {draft.submitError && <div className="canvas-comment-error" role="alert">{draft.submitError}</div>}
  </>
}
