import { useState } from 'react'
import { Pressable, ScrollView, StyleSheet, View } from 'react-native'
import * as DocumentPicker from 'expo-document-picker'
import * as ImagePicker from 'expo-image-picker'
import { ChevronDown, Paperclip, X } from 'lucide-react-native'
import { useStore, type StoreApi } from 'zustand'
import { Alert } from '../lib/alert'
import { dismissAppKeyboard } from '../lib/app-keyboard'
import { runtimeCatalogOptions, runtimeCurrentEffort, runtimeEffortAfterModelChange, runtimeSelectionError, sessionRuntimeCatalog } from '../lib/runtime-catalog'
import { SIDE_CHAT_MAX_ATTACHMENTS } from '../lib/side-chat'
import { photoAssetsToUploads } from '../lib/uploads'
import { capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import type { CanvasCommentMode, CanvasCommentOptions, UploadRef } from '../types'
import { Text, TextInput } from './AppText'
import { ComposerRuntimeSheet } from './ComposerRuntimeSheet'
import { ActivityIndicator } from './material/ActivityIndicator'
import { IconButton } from './ui'

interface CanvasCommentDraft {
  text?: string
  model?: string
  files?: (UploadRef & { uploaded?: string })[]
  sending?: boolean
  error?: string
}

export type CanvasCommentDrafts = Record<string, CanvasCommentDraft>
const empty: CanvasCommentDraft = {}

export function CanvasCommentComposer({ sessionId, drafts, draftKey, onSubmit, replyTo }: {
  sessionId: string
  drafts: StoreApi<CanvasCommentDrafts>
  draftKey: string
  onSubmit: (mode: CanvasCommentMode, body: string, options: CanvasCommentOptions) => Promise<void>
  replyTo?: number
}) {
  const colors = usePalette()
  const draft = useStore(drafts, state => state[draftKey] ?? empty)
  const update = (patch: CanvasCommentDraft) => drafts.setState(state => ({ [draftKey]: { ...state[draftKey], ...patch } }))
  const [choosing, setChoosing] = useState(false)
  const session = useAppStore(state => state.sessions.find(item => item.id === sessionId))
  const health = useAppStore(state => state.health)
  const connected = useAppStore(state => state.connected && !state.connecting && !state.switchingProfileId)
  const profile = useAppStore(state => state.activeProfileId)
  const generation = useAppStore(state => state.profileGeneration)
  const connection = client
  const current = () => capturedConnectionIsCurrent(connection, profile, generation) && useAppStore.getState().selectedSessionId === sessionId
  const live = sessionRuntimeCatalog(session, useAppStore(state => state.runtime))
  const cached = useAppStore(state => state.cachedModelChoices)
  const runtime = live ?? cached
  const reload = useAppStore(state => state.loadModelChoices)
  const backend = session?.backend
  const supported = health?.capabilities?.canvas_v1?.comment_options === true
  const model = draft.model ?? session?.model ?? ''
  const catalog = backend && runtime?.backends[backend]
  const models = backend && catalog?.models.some(option => option.value.trim())
    ? runtimeCatalogOptions(runtime, backend, 'models', session.model) : []
  const label = models.find(option => option.value === model)?.label || model || 'Model'
  const selectionError = backend && (supported || live?.codex_provider === 'custom') ? runtimeSelectionError(health, live, backend, model) : null
  const files = draft.files ?? []
  const body = draft.text?.trim() ?? ''
  const busy = !connected || Boolean(draft.sending)
  const unsupportedDraft = !supported && (draft.model !== undefined || files.length > 0)
  const disabled = busy || (!body && !files.length) || Boolean(selectionError) || unsupportedDraft

  const pick = async (photos: boolean) => {
    const remaining = SIDE_CHAT_MAX_ATTACHMENTS - files.length
    try {
      let picked: UploadRef[]
      if (photos) {
        const result = await ImagePicker.launchImageLibraryAsync({
          mediaTypes: ['images'], allowsMultipleSelection: true, orderedSelection: true, selectionLimit: remaining,
        })
        if (result.canceled) return
        picked = photoAssetsToUploads(result.assets)
      } else {
        const result = await DocumentPicker.getDocumentAsync({ multiple: true, copyToCacheDirectory: true })
        if (result.canceled) return
        picked = result.assets.map(file => ({ uri: file.uri, name: file.name, type: file.mimeType ?? undefined }))
      }
      if (!current()) return
      if (picked.length > remaining) throw new Error(`Attach up to ${SIDE_CHAT_MAX_ATTACHMENTS} files per comment.`)
      update({ files: [...files, ...picked], error: undefined })
    } catch (error) {
      if (current()) update({ error: String(error) })
    }
  }

  const submit = async (mode: CanvasCommentMode) => {
    if (disabled || drafts.getState()[draftKey]?.sending || !current()) return
    update({ sending: true, error: undefined })
    let staged = files
    try {
      const options: CanvasCommentOptions = {}
      if (files.length) {
        // Only the comment owns these uploads. Keep successful IDs for a retry if a sibling or the POST fails.
        const results = await Promise.allSettled(files.map(async file => {
          if (file.uploaded) return file.uploaded
          const uploaded = await connection.upload(sessionId, file)
          if (!uploaded?.id || (uploaded.session_id && uploaded.session_id !== sessionId)) throw new Error('Invalid upload')
          return uploaded.id
        }))
        staged = results.map((result, i) => result.status === 'fulfilled' ? { ...files[i], uploaded: result.value } : files[i])
        if (!current()) throw new Error('The connection changed. Try again.')
        const failed = results.findIndex(result => result.status === 'rejected')
        if (failed !== -1) throw new Error(`Could not upload ${files[failed].name}. Remove it or send again to retry.`)
        options.file_ids = [...new Set(staged.map(file => file.uploaded!))]
      }
      // A model or its permissions can change while the files upload.
      const state = useAppStore.getState()
      const target = state.sessions.find(item => item.id === sessionId)
      if (!target || target.backend !== backend || target.codex_provider !== session?.codex_provider) throw new Error('The chat agent changed. Try again.')
      const latest = sessionRuntimeCatalog(target, state.runtime)
      if (files.length) {
        const error = runtimeSelectionError(state.health, latest, target.backend, draft.model ?? target.model)
        if (error) throw new Error(error)
      }
      if (draft.model !== undefined && draft.model !== (target.model ?? '')) {
        options.model = draft.model || null
        options.effort = runtimeEffortAfterModelChange(latest ?? state.cachedModelChoices, target.backend, options.model, target.effort)
      } else if (supported && target.effort && runtimeCurrentEffort(latest, target.backend, target.model, target.effort) === null) {
        // Omitting effort would inherit the chat's unsupported value.
        options.effort = null
      }
      await onSubmit(mode, body, options)
      drafts.setState({ [draftKey]: empty })
    } catch (error) {
      update({ sending: false, files: staged, error: error instanceof Error ? error.message : String(error) })
    }
  }

  return <View style={styles.composer}>
    {files.length ? <ScrollView horizontal keyboardShouldPersistTaps="handled" contentContainerStyle={styles.files}>
      {files.map((file, index) => <View key={index} style={[styles.file, { backgroundColor: colors.raised }]}>
        <Text style={[styles.filename, { color: colors.text }]} numberOfLines={1} ellipsizeMode="middle">{file.name}</Text>
        <IconButton icon={X} size={14} touchSize={32} disabled={draft.sending} label={`Remove ${file.name}`}
          onPress={() => update({ files: files.filter((_, i) => i !== index), error: undefined })} />
      </View>)}
    </ScrollView> : null}
    <TextInput testID={replyTo ? 'canvas-comment-reply-input' : 'canvas-comment-input'} value={draft.text ?? ''}
      onChangeText={text => update({ text })} editable={!draft.sending}
      placeholder={replyTo ? `Reply to #${replyTo}…` : 'Ask about this element, or describe a change…'}
      placeholderTextColor={colors.muted} multiline autoFocus={!replyTo}
      style={[styles.input, { color: colors.text, borderColor: colors.border, backgroundColor: colors.background }]} />
    {draft.error || selectionError ? <Text accessibilityRole="alert" style={[styles.note, { color: colors.red }]}>{draft.error || selectionError}</Text> : null}
    {unsupportedDraft ? <Pressable accessibilityRole="button" disabled={draft.sending} onPress={() => drafts.setState({ [draftKey]: { text: draft.text } })}>
      <Text style={[styles.label, { color: colors.blue }]}>Clear model and attachments</Text>
    </Pressable> : null}
    <View style={styles.actions}>
      {supported ? <>
        <IconButton icon={Paperclip} size={17} touchSize={36} label="Add attachment" testID="canvas-comment-attach"
          disabled={busy || files.length >= SIDE_CHAT_MAX_ATTACHMENTS} onPress={() => {
            // Once the picker owns the window, Android can hide the keyboard without clearing its inset.
            dismissAppKeyboard()
            Alert.alert('Add attachment', undefined, [
              { text: 'Photo Library', onPress: () => void pick(true) },
              { text: 'Files', onPress: () => void pick(false) },
              { text: 'Cancel', style: 'cancel' },
            ])
          }} />
        <Pressable testID="canvas-comment-model" accessibilityRole="button" accessibilityLabel={`Comment model: ${label}`}
          disabled={busy || !backend} style={styles.model} onPress={() => { dismissAppKeyboard(); setChoosing(true) }}>
          <Text numberOfLines={1} style={[styles.label, { color: colors.text }]}>{label}</Text>
          <ChevronDown size={14} color={colors.muted} />
        </Pressable>
      </> : <Text style={[styles.note, styles.grow, { color: colors.muted }]}>Update the server for models and files.</Text>}
      {draft.sending ? <ActivityIndicator size="small" color={colors.muted} /> : null}
      <Pressable testID="canvas-comment-ask" accessibilityRole="button" accessibilityLabel="Ask" accessibilityHint="Answer without changing the canvas" accessibilityState={{ disabled }} disabled={disabled}
        onPress={() => void submit('ask')} style={({ pressed }) => [styles.button, { backgroundColor: colors.raised, opacity: disabled ? 0.4 : pressed ? 0.7 : 1 }]}>
        <Text style={[styles.label, { color: colors.text }]}>Ask</Text>
      </Pressable>
      <Pressable testID="canvas-comment-edit" accessibilityRole="button" accessibilityLabel="Edit" accessibilityHint="Change the canvas" accessibilityState={{ disabled }} disabled={disabled}
        onPress={() => void submit('edit')} style={({ pressed }) => [styles.button, { backgroundColor: colors.blue, opacity: disabled ? 0.4 : pressed ? 0.7 : 1 }]}>
        <Text style={[styles.label, { color: colors.textOnAccent }]}>Edit</Text>
      </Pressable>
    </View>
    {choosing && supported ? <ComposerRuntimeSheet section="model" models={models} model={model} onReload={reload}
      cached={models.length > 0 && (!live || catalog?.model_source === 'Cached Cursor picker')}
      onPickModel={value => {
        setChoosing(false)
        update({ model: value === (session?.model ?? '') ? undefined : value })
      }} onClose={() => setChoosing(false)} /> : null}
  </View>
}

const styles = StyleSheet.create({
  composer: { gap: 6 },
  files: { gap: 6 },
  file: { flexDirection: 'row', alignItems: 'center', borderRadius: 8, paddingLeft: 8, maxWidth: 190 },
  filename: { flexShrink: 1, fontSize: 12 },
  input: { minHeight: 40, maxHeight: 120, borderWidth: StyleSheet.hairlineWidth, borderRadius: 8, paddingHorizontal: 10, paddingVertical: 8, fontSize: 14 },
  note: { fontSize: 12 },
  grow: { flex: 1 },
  actions: { flexDirection: 'row', alignItems: 'center', gap: 8 },
  model: { flex: 1, minHeight: 36, flexDirection: 'row', alignItems: 'center', gap: 4 },
  button: { minHeight: 36, minWidth: 60, borderRadius: 8, paddingHorizontal: 12, alignItems: 'center', justifyContent: 'center' },
  label: { fontSize: 13, fontWeight: '700', flexShrink: 1 },
})
