import {
  SIDE_QUESTION_MAX_ATTACHMENTS,
  SIDE_QUESTION_MAX_HISTORY_CHARS,
  SIDE_QUESTION_MAX_HISTORY_ITEMS,
  sideChatAttachmentsAvailable,
  sideChatRewindAvailable,
  sideChatSyncAvailable,
  sideQuestionLimit,
  sideQuestionOwnerKey,
  sideQuestionsAvailable,
  type SideChatStep,
  type SideQuestionHistoryItem,
  type SideQuestionScope,
  type SyncedSideChat
} from '@shared/side-questions'
import type { AgentFile, NativeFileRef, PublicServerProfile, Session } from '@shared/types'
import { useAppStore } from '../store/app-store'

export interface SideChatExchange {
  id: string
  question: string
  fileIds?: string[]
  files?: AgentFile[]
  answer?: string
  state: 'pending' | 'answered' | 'cancelled' | 'error'
  error?: string
  steps?: SideChatStep[]
}

export interface SideChatEditingTurn {
  requestId: string
  originalQuestion: string
  originalFiles: AgentFile[]
  previousDraft: string
  previousUploads: AgentFile[]
}

export interface SideChatSnapshot {
  sideChatId: string
  synced?: boolean
  connectionGeneration?: number
  /** A new connection whose first read has not returned yet; that read is applied whatever it holds. */
  unverified?: boolean
  revision?: number
  loading?: boolean
  clearing?: boolean
  rewinding?: boolean
  lastRequestId?: string
  draft: string
  uploads: AgentFile[]
  uploading: NativeFileRef[]
  editing: SideChatEditingTurn | null
  exchanges: SideChatExchange[]
  pending: string | null
  contextNote: string
  historyOmitted: boolean
  error: string | null
}
export interface SideChatScrollPosition {
  scrollTop: number
  atBottom: boolean
}
const emptySnapshot = (): SideChatSnapshot => ({
  sideChatId: crypto.randomUUID(),
  draft: '',
  uploads: [],
  uploading: [],
  editing: null,
  exchanges: [],
  pending: null,
  contextNote: '',
  historyOmitted: false,
  error: null
})

export function sideChatHistory(exchanges: SideChatExchange[], maxItems = SIDE_QUESTION_MAX_HISTORY_ITEMS,
  maxChars = SIDE_QUESTION_MAX_HISTORY_CHARS): { history: SideQuestionHistoryItem[]; omitted: boolean } {
  const answered = exchanges.filter(item => item.state === 'answered' && item.answer !== undefined)
  const history: SideQuestionHistoryItem[] = []
  let chars = 0
  for (const exchange of [...answered].reverse()) {
    const pairChars = Array.from(exchange.question).length + Array.from(exchange.answer!).length
    if (history.length + 2 > maxItems || chars + pairChars > maxChars) break
    history.unshift({ role: 'user', text: exchange.question }, { role: 'assistant', text: exchange.answer! })
    chars += pairChars
  }
  return { history, omitted: history.length < answered.length * 2 }
}

/** Server-owned history when supported; old servers retain their transient path. */
export class SideChatController {
  private snapshots = new Map<string, SideChatSnapshot>()
  private scopes = new Map<string, SideQuestionScope>()
  private listeners = new Map<string, Set<() => void>>()
  private requests = new Map<string, { scope: SideQuestionScope; sessionId: string; requestId: string }>()
  private detailsOffsets = new Map<string, number>()
  private historyPositions = new Map<string, SideChatScrollPosition>()
  private reads = new Map<string, { promise: Promise<void>; dirty: boolean; generation: number }>()
  private optimistic = new Map<string, { requestId: string; sideChatId: string; accepted?: Promise<SyncedSideChat> }>()
  private clearing = new Set<string>()
  private rewindingKeys = new Set<string>()
  private epoch = 0
  private key(scope: SideQuestionScope, sessionId: string): string { return JSON.stringify([sideQuestionOwnerKey(scope), sessionId]) }

  snapshot(scope: SideQuestionScope, sessionId: string): SideChatSnapshot {
    const key = this.key(scope, sessionId)
    this.scopes.set(key, scope)
    if (!this.snapshots.has(key)) this.snapshots.set(key, emptySnapshot())
    const snapshot = this.snapshots.get(key)!
    // Every server switch bumps the connection generation. The key already carries the
    // server identity, so the same server keeps its last history and draft and stays
    // typeable while refresh() re-reads.
    if (snapshot.synced && snapshot.connectionGeneration !== scope.profileGeneration) {
      this.snapshots.set(key, { ...snapshot, connectionGeneration: scope.profileGeneration, unverified: true })
      this.optimistic.delete(key)
    }
    return this.snapshots.get(key)!
  }
  subscribe(scope: SideQuestionScope, sessionId: string, listener: () => void): () => void {
    const key = this.key(scope, sessionId)
    const listeners = this.listeners.get(key) ?? new Set()
    listeners.add(listener)
    this.listeners.set(key, listeners)
    return () => { listeners.delete(listener); if (!listeners.size) this.listeners.delete(key) }
  }
  private update(scope: SideQuestionScope, sessionId: string, update: (state: SideChatSnapshot) => SideChatSnapshot): void {
    const key = this.key(scope, sessionId)
    this.snapshots.set(key, update(this.snapshot(scope, sessionId)))
    for (const listener of this.listeners.get(key) ?? []) listener()
  }
  setDraft(scope: SideQuestionScope, sessionId: string, draft: string): void { this.update(scope, sessionId, state => ({ ...state, draft })) }
  detailsScroll(scope: SideQuestionScope, sessionId: string): number { return this.detailsOffsets.get(this.key(scope, sessionId)) ?? 0 }
  saveDetailsScroll(scope: SideQuestionScope, sessionId: string, offset: number): void { this.detailsOffsets.set(this.key(scope, sessionId), offset) }
  historyScroll(scope: SideQuestionScope, sessionId: string): SideChatScrollPosition | undefined {
    return this.historyPositions.get(this.key(scope, sessionId))
  }
  saveHistoryScroll(scope: SideQuestionScope, sessionId: string, sideChatId: string, position: SideChatScrollPosition): void {
    const key = this.key(scope, sessionId)
    // A closing view must not restore the position of a cleared conversation.
    if (this.snapshots.get(key)?.sideChatId !== sideChatId) return
    this.historyPositions.set(key, position)
  }
  private current(scope: SideQuestionScope): boolean {
    const state = useAppStore.getState()
    return state.activeProfileId === scope.profileId && state.profileGeneration === scope.profileGeneration && !state.switchingProfileId
      && (!scope.serverIdentity || state.profiles.find(profile => profile.id === scope.profileId)?.serverIdentity === scope.serverIdentity)
  }

  async attachFiles(scope: SideQuestionScope, sessionId: string, refs: NativeFileRef[]): Promise<void> {
    if (!refs.length || !this.current(scope)) return
    const app = useAppStore.getState()
    if (!app.connected || !sideChatAttachmentsAvailable(app.health) || !window.agentsDock.files?.upload) return
    const snapshot = this.snapshot(scope, sessionId)
    const remaining = Math.max(0, SIDE_QUESTION_MAX_ATTACHMENTS - snapshot.uploads.length - snapshot.uploading.length)
    const batch = refs.slice(0, remaining)
    if (!batch.length) return
    const epoch = this.epoch
    this.update(scope, sessionId, state => ({ ...state, uploading: [...state.uploading, ...batch], error: null }))
    try {
      const uploaded = await window.agentsDock.files.upload(sessionId, batch.map(file => file.path))
      if (this.epoch !== epoch || !this.current(scope)) return
      this.update(scope, sessionId, state => {
        const existing = new Set(state.uploads.map(file => file.id))
        const nextUploads = [...state.uploads, ...uploaded.filter(file => !existing.has(file.id))]
        return {
          ...state,
          uploads: nextUploads.slice(0, SIDE_QUESTION_MAX_ATTACHMENTS),
          uploading: state.uploading.filter(pending => !batch.includes(pending))
        }
      })
    } catch {
      if (this.epoch !== epoch || !this.current(scope)) return
      this.update(scope, sessionId, state => ({
        ...state,
        uploading: state.uploading.filter(pending => !batch.includes(pending)),
        error: 'side_chat_upload_failed'
      }))
    }
  }

  removeUpload(scope: SideQuestionScope, sessionId: string, fileId: string): void {
    this.update(scope, sessionId, state => ({ ...state, uploads: state.uploads.filter(file => file.id !== fileId) }))
  }

  beginEditing(scope: SideQuestionScope, sessionId: string, exchange: SideChatExchange): void {
    const app = useAppStore.getState()
    const snapshot = this.snapshot(scope, sessionId)
    if (!sideChatRewindAvailable(app.health) || snapshot.pending || snapshot.rewinding) return
    this.update(scope, sessionId, state => {
      const previousDraft = state.editing ? state.editing.previousDraft : state.draft
      const previousUploads = state.editing ? state.editing.previousUploads : state.uploads
      const originalFiles = exchange.files ? [...exchange.files] : []
      return {
        ...state,
        draft: exchange.question,
        uploads: originalFiles,
        error: null,
        editing: {
          requestId: exchange.id,
          originalQuestion: exchange.question,
          originalFiles,
          previousDraft,
          previousUploads
        }
      }
    })
  }

  cancelEditing(scope: SideQuestionScope, sessionId: string): void {
    this.update(scope, sessionId, state => {
      if (!state.editing) return state
      return {
        ...state,
        draft: state.editing.previousDraft,
        uploads: state.editing.previousUploads,
        editing: null,
        error: null
      }
    })
  }

  async rewind(scope: SideQuestionScope, sessionId: string, toRequestId: string, options: { keepDraft?: boolean } = {}): Promise<boolean> {
    const key = this.key(scope, sessionId)
    const api = window.agentsDock.sideQuestions
    const app = useAppStore.getState()
    const before = this.snapshot(scope, sessionId)
    if (!api?.rewind || !this.current(scope) || !app.connected || !sideChatRewindAvailable(app.health)
      || before.revision === undefined || before.pending || this.clearing.has(key) || this.rewindingKeys.has(key)) {
      return false
    }
    const epoch = this.epoch
    this.rewindingKeys.add(key)
    this.update(scope, sessionId, state => ({ ...state, rewinding: true, error: null }))
    try {
      const result = await api.rewind(scope, sessionId, {
        side_chat_id: before.sideChatId,
        to_request_id: toRequestId,
        expected_revision: before.revision
      })
      if (this.epoch !== epoch || !this.current(scope)) return false
      this.applySynced(scope, sessionId, result)
      this.update(scope, sessionId, state => ({
        ...state,
        rewinding: false,
        editing: null,
        ...(options.keepDraft ? {} : { draft: '', uploads: [] })
      }))
      return true
    } catch (cause) {
      if (this.epoch !== epoch || !this.current(scope)) return false
      const message = cause instanceof Error ? cause.message : String(cause)
      await this.refresh(scope, sessionId)
      if (this.epoch !== epoch || !this.current(scope)) return false
      this.update(scope, sessionId, state => ({
        ...state,
        rewinding: false,
        error: /side_question_http_/.test(message) ? message : 'side_chat_rewind_failed'
      }))
      return false
    } finally {
      this.rewindingKeys.delete(key)
    }
  }

  /** Opening and reconnecting reconcile once; pushes invalidate without polling. */
  connect(scope: SideQuestionScope, session: Session): () => void {
    if (!sideChatSyncAvailable(useAppStore.getState().health) || !window.agentsDock.sideQuestions?.read) return () => undefined
    void this.refresh(scope, session.id)
    const owned = (event: { profileId: string; profileGeneration: number; sessionId: string }) =>
      event.profileId === scope.profileId && event.profileGeneration === scope.profileGeneration && event.sessionId === session.id && this.current(scope)
    const changed = window.agentsDock.events?.on('side-chat:changed', event => {
      if (owned(event) && event.revision > (this.snapshot(scope, session.id).revision ?? -1)) void this.refresh(scope, session.id)
    })
    const app = useAppStore.getState()
    let live = (app.syncBySession[session.id]?.status
      ?? (app.syncSessionId === session.id ? app.syncStatus : undefined)) === 'live'
    const reconnected = window.agentsDock.events?.on('server:sync', event => {
      if (!owned(event)) return
      const wasLive = live
      live = event.state === 'live'
      // Main-process health/activity notices repeat the existing live state.
      // Only a stream transition can have missed an invalidation and needs GET.
      if (live && !wasLive) void this.refresh(scope, session.id)
    })
    return () => { changed?.(); reconnected?.() }
  }

  async refresh(scope: SideQuestionScope, sessionId: string): Promise<void> {
    const read = window.agentsDock.sideQuestions?.read
    if (!read || !this.current(scope) || !sideChatSyncAvailable(useAppStore.getState().health)) return
    const key = this.key(scope, sessionId)
    const existing = this.reads.get(key)
    if (existing?.generation === scope.profileGeneration) { existing.dirty = true; return existing.promise }
    const epoch = this.epoch
    this.update(scope, sessionId, state => ({ ...state, synced: true, connectionGeneration: scope.profileGeneration, loading: state.revision === undefined, error: null }))
    const record = { promise: Promise.resolve(), dirty: false, generation: scope.profileGeneration }
    const current = () => this.epoch === epoch && this.current(scope) && this.reads.get(key) === record
    record.promise = (async () => {
      do {
        record.dirty = false
        try {
          const snapshot = await read(scope, sessionId)
          if (!current()) return
          this.applySynced(scope, sessionId, snapshot)
        } catch (cause) {
          if (!current()) return
          const message = cause instanceof Error ? cause.message : String(cause)
          // Main reports a server refusal as side_question_http_<status>. A 401/403 means these
          // credentials no longer own the history, so none of it stays visible; any other failure
          // keeps what was shown behind Retry.
          this.update(scope, sessionId, state => /side_question_http_40[13]/.test(message)
            ? { ...emptySnapshot(), synced: true, connectionGeneration: scope.profileGeneration, error: message }
            : { ...state, loading: false, error: 'side_chat_sync_failed' })
          return
        }
      } while (record.dirty && current())
    })().finally(() => { if (this.reads.get(key) === record) this.reads.delete(key) })
    this.reads.set(key, record)
    return record.promise
  }

  private applySynced(scope: SideQuestionScope, sessionId: string, chat: SyncedSideChat): void {
    const key = this.key(scope, sessionId)
    const before = this.snapshot(scope, sessionId)
    // Within one connection a lower revision is a stale read. The first read of a new connection
    // is applied as is: the server keeps one conversation per credential, so it may now hold
    // another owner's, with its own revision count.
    if (chat.session_id !== sessionId || (!before.unverified && chat.revision < (before.revision ?? -1))) return
    const optimistic = this.optimistic.get(key)
    const exchanges: SideChatExchange[] = chat.exchanges.map(item => ({
      id: item.request_id,
      question: item.question,
      fileIds: item.file_ids,
      files: item.files,
      answer: item.answer,
      state: item.status === 'running' ? 'pending' : item.status === 'completed' ? 'answered'
        : item.status === 'cancelled' ? 'cancelled' : 'error',
      error: item.status === 'interrupted' ? 'side_question_interrupted' : item.error,
      steps: item.steps
    }))
    // A read dispatched before POST acceptance may not contain our optimistic
    // question. A newer clear is authoritative and must not be resurrected.
    if (optimistic && chat.side_chat_id === optimistic.sideChatId && !exchanges.some(item => item.id === optimistic.requestId)) {
      const pending = before.exchanges.find(item => item.id === optimistic.requestId)
      if (pending) exchanges.push(pending)
    }
    if (chat.side_chat_id !== before.sideChatId) this.historyPositions.delete(key)
    this.update(scope, sessionId, state => {
      const keepEditing = state.editing
        && !this.rewindingKeys.has(key)
        && chat.side_chat_id === before.sideChatId
        && exchanges.some(item => item.id === state.editing!.requestId)
      return {
        ...state,
        synced: true,
        loading: false,
        clearing: this.clearing.has(key),
        unverified: false,
        revision: chat.revision,
        sideChatId: chat.side_chat_id,
        lastRequestId: chat.last_request_id ?? undefined,
        editing: keepEditing ? state.editing : (this.rewindingKeys.has(key) ? state.editing : null),
        exchanges,
        pending: exchanges.find(item => item.state === 'pending')?.id ?? null,
        error: null,
        contextNote: chat.exchanges.findLast(item => item.context_note)?.context_note ?? ''
      }
    })
  }

  private async sendSynced(scope: SideQuestionScope, session: Session, question: string, uploads: AgentFile[]): Promise<void> {
    const api = window.agentsDock.sideQuestions
    if (!api?.submit) return
    const key = this.key(scope, session.id)
    const initial = this.snapshot(scope, session.id)
    if (initial.revision === undefined || this.clearing.has(key) || this.rewindingKeys.has(key)) return
    if (initial.editing) {
      const rewound = await this.rewind(scope, session.id, initial.editing.requestId, { keepDraft: true })
      if (!rewound || !this.current(scope)) return
    }
    const before = this.snapshot(scope, session.id)
    if (before.revision === undefined || this.clearing.has(key)) return
    const epoch = this.epoch
    const requestId = crypto.randomUUID()
    const fileIds = uploads.map(file => file.id)
    this.optimistic.set(key, { requestId, sideChatId: before.sideChatId })
    this.update(scope, session.id, state => ({
      ...state,
      draft: '',
      uploads: [],
      editing: null,
      pending: requestId,
      error: null,
      exchanges: [...state.exchanges, {
        id: requestId,
        question,
        ...(fileIds.length ? { fileIds, files: uploads } : {}),
        state: 'pending'
      }]
    }))
    try {
      const accepted = api.submit(scope, session.id, {
        request_id: requestId,
        question,
        side_chat_id: before.sideChatId,
        ...(before.lastRequestId ? { after_request_id: before.lastRequestId } : {}),
        ...(fileIds.length ? { file_ids: fileIds } : {})
      })
      this.optimistic.get(key)!.accepted = accepted
      const result = await accepted
      if (this.epoch !== epoch || !this.current(scope)) return
      this.optimistic.delete(key)
      this.applySynced(scope, session.id, result)
    } catch (cause) {
      if (this.epoch !== epoch || !this.current(scope)) return
      this.optimistic.delete(key)
      const error = cause instanceof Error ? cause.message : String(cause)
      // The acknowledgement can be lost after server acceptance: on a slow
      // proxied link the 202 arrives after the request timeout while the answer
      // is already under way. Keep the question pending until one reconcile
      // read says whether the server has it; resending could duplicate it.
      await this.refresh(scope, session.id)
      if (this.epoch !== epoch || !this.current(scope)) return
      const after = this.snapshot(scope, session.id)
      if (after.error === 'side_chat_sync_failed') {
        // The read failed too, so the server's state is unknown: give the text
        // back rather than leave a question that may never have been sent pending.
        this.update(scope, session.id, state => ({
          ...state,
          pending: null,
          draft: state.draft || question,
          uploads: state.uploads.length ? state.uploads : uploads,
          error,
          exchanges: state.exchanges.filter(item => item.id !== requestId)
        }))
      } else if (!after.exchanges.some(item => item.id === requestId)) {
        this.update(scope, session.id, state => ({
          ...state,
          draft: state.draft || question,
          uploads: state.uploads.length ? state.uploads : uploads,
          error
        }))
      }
    } finally {
      if (this.optimistic.get(key)?.requestId === requestId) this.optimistic.delete(key)
    }
  }

  async send(scope: SideQuestionScope, session: Session): Promise<void> {
    const api = window.agentsDock.sideQuestions
    const app = useAppStore.getState()
    const snapshot = this.snapshot(scope, session.id)
    const question = snapshot.draft.trim()
    const attachmentsAllowed = sideChatAttachmentsAvailable(app.health)
    const uploads = attachmentsAllowed ? snapshot.uploads : []
    if (!api || window.agentsDock.sharedChat || !this.current(scope) || !app.connected
      || !sideQuestionsAvailable(app.health, session.backend) || snapshot.pending || snapshot.rewinding || snapshot.clearing
      || snapshot.uploading.length > 0
      || (!question && uploads.length === 0)
      || Array.from(question).length > sideQuestionLimit(app.health)) return
    if (sideChatSyncAvailable(app.health)) { await this.sendSynced(scope, session, question, uploads); return }
    if (!question) return
    const requestId = crypto.randomUUID()
    const key = this.key(scope, session.id)
    const epoch = this.epoch
    this.requests.set(key, { scope, sessionId: session.id, requestId })
    this.update(scope, session.id, state => ({ ...state, draft: '', pending: requestId, error: null,
      historyOmitted: false, exchanges: [...state.exchanges, { id: requestId, question, state: 'pending' }] }))
    const current = () => this.epoch === epoch && this.requests.get(key)?.requestId === requestId
    try {
      const answer = await api.ask(scope, session.id, { request_id: requestId, question, side_chat_id: snapshot.sideChatId,
        ...(snapshot.lastRequestId ? { after_request_id: snapshot.lastRequestId } : {}) })
      if (!current()) return
      if (answer.request_id !== requestId || answer.session_id !== session.id || answer.backend !== session.backend) throw new Error('side_question_invalid_response')
      this.update(scope, session.id, state => ({ ...state, pending: null, lastRequestId: requestId, contextNote: answer.context_note ?? state.contextNote,
        exchanges: state.exchanges.map(item => item.id === requestId ? { ...item, state: 'answered', answer: answer.answer } : item) }))
    } catch (cause) {
      if (!current()) return
      const error = cause instanceof Error ? cause.message : String(cause)
      this.update(scope, session.id, state => ({ ...state, pending: null,
        exchanges: state.exchanges.map(item => item.id === requestId ? { ...item, state: 'error', error } : item) }))
    } finally {
      if (this.requests.get(key)?.requestId === requestId) this.requests.delete(key)
    }
  }

  async cancel(scope: SideQuestionScope, sessionId: string): Promise<void> {
    const key = this.key(scope, sessionId)
    if (this.snapshot(scope, sessionId).synced) {
      const requestId = this.snapshot(scope, sessionId).pending
      if (!requestId || !this.current(scope)) return
      const epoch = this.epoch
      try {
        // Stop pressed immediately after Send must follow POST acceptance,
        // otherwise DELETE could arrive before the request exists remotely.
        await this.optimistic.get(key)?.accepted?.catch(() => undefined)
        if (this.epoch !== epoch || !this.current(scope)) return
        const result = await window.agentsDock.sideQuestions?.stop?.(scope, sessionId, requestId)
        if (result && this.epoch === epoch && this.current(scope)) this.applySynced(scope, sessionId, result)
      } catch {
        if (this.epoch === epoch && this.current(scope)) this.update(scope, sessionId, state => ({ ...state, error: 'side_question_cancel_failed' }))
      }
      return
    }
    const request = this.requests.get(key)
    if (!request) return
    this.requests.delete(key)
    this.update(scope, sessionId, state => ({ ...state, pending: null,
      exchanges: state.exchanges.map(item => item.id === request.requestId ? { ...item, state: 'cancelled' } : item) }))
    const epoch = this.epoch
    try { await window.agentsDock.sideQuestions?.cancel(request.scope, sessionId, request.requestId) }
    catch {
      if (this.epoch !== epoch || !this.snapshots.has(key)) return
      this.update(scope, sessionId, state => ({ ...state,
        exchanges: state.exchanges.map(item => item.id === request.requestId && item.state === 'cancelled'
          ? { ...item, state: 'error', error: 'side_question_cancel_failed' } : item) }))
    }
  }
  clear(scope: SideQuestionScope, sessionId: string): void {
    const snapshot = this.snapshot(scope, sessionId)
    const sideChatId = snapshot.sideChatId
    if (snapshot.synced) { void this.clearSynced(scope, sessionId); return }
    void this.cancel(scope, sessionId)
    void window.agentsDock.sideQuestions?.close?.(scope, sessionId, sideChatId).catch(() => undefined)
    this.historyPositions.delete(this.key(scope, sessionId))
    this.update(scope, sessionId, () => emptySnapshot())
  }
  private async clearSynced(scope: SideQuestionScope, sessionId: string): Promise<void> {
    const key = this.key(scope, sessionId)
    const api = window.agentsDock.sideQuestions
    if (!api?.clear || !this.current(scope) || this.clearing.has(key)) return
    const epoch = this.epoch
    this.clearing.add(key)
    // Clear the draft at the user's action boundary and show in-flight state immediately so slow
    // remote/Mirror Mode clears give instant feedback instead of appearing unresponsive.
    this.update(scope, sessionId, state => ({ ...state, clearing: true, error: null, draft: '', uploads: [], uploading: [], editing: null }))
    try {
      let snapshot = this.snapshot(scope, sessionId)
      if (snapshot.revision === undefined) {
        await this.refresh(scope, sessionId)
        if (this.epoch !== epoch || !this.current(scope)) return
        snapshot = this.snapshot(scope, sessionId)
        if (snapshot.revision === undefined) return
      }
      const result = await api.clear(scope, sessionId, snapshot.sideChatId)
      if (this.epoch !== epoch || !this.current(scope)) return
      this.optimistic.delete(key)
      this.clearing.delete(key)
      this.applySynced(scope, sessionId, result)
      // Clearing completion is independent of content revision: if a newer GET (e.g. rev3)
      // landed before clear (rev2) returned, applySynced keeps rev3 and we must still release
      // the clearing lock so Send/Clear are never permanently disabled.
      this.update(scope, sessionId, state => state.clearing ? { ...state, clearing: false } : state)
    } catch {
      this.clearing.delete(key)
      if (this.epoch === epoch && this.current(scope)) {
        await this.refresh(scope, sessionId)
        if (this.epoch !== epoch || !this.current(scope)) return
        this.update(scope, sessionId, state => ({ ...state, clearing: false, error: 'side_chat_sync_failed' }))
      }
    } finally {
      this.clearing.delete(key)
      if (this.epoch === epoch && this.snapshots.has(key)) {
        this.update(scope, sessionId, state => state.clearing ? { ...state, clearing: false } : state)
      }
    }
  }
  reconcileProfiles(profiles: PublicServerProfile[]): void {
    for (const [key, scope] of this.scopes) {
      const profile = profiles.find(profile => profile.id === scope.profileId)
      if (profile && (!scope.serverIdentity || profile.serverIdentity === scope.serverIdentity)) continue
      const [, sessionId] = JSON.parse(key)
      if (!this.snapshots.get(key)?.synced) this.clear(scope, sessionId)
      this.optimistic.delete(key)
      this.reads.delete(key)
      this.snapshots.delete(key)
      this.scopes.delete(key)
      this.detailsOffsets.delete(key)
      this.historyPositions.delete(key)
    }
  }
  reset(): void {
    this.epoch += 1
    const requests = [...this.requests.values()]
    this.requests.clear()
    for (const [key, snapshot] of this.snapshots) {
      const [, sessionId] = JSON.parse(key)
      if (!snapshot.synced) void window.agentsDock.sideQuestions?.close?.(this.scopes.get(key)!, sessionId, snapshot.sideChatId).catch(() => undefined)
    }
    this.snapshots.clear()
    this.reads.clear()
    this.optimistic.clear()
    this.clearing.clear()
    this.rewindingKeys.clear()
    this.scopes.clear()
    this.detailsOffsets.clear()
    this.historyPositions.clear()
    for (const request of requests) void window.agentsDock.sideQuestions?.cancel(request.scope, request.sessionId, request.requestId).catch(() => undefined)
    for (const listeners of this.listeners.values()) for (const listener of listeners) listener()
  }
}
