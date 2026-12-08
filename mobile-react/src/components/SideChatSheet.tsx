import { useContext, useEffect, useRef, useState } from 'react'
import { Modal, Pressable, ScrollView, StyleSheet, View, type NativeScrollEvent, type NativeSyntheticEvent } from 'react-native'
import * as Clipboard from 'expo-clipboard'
import * as DocumentPicker from 'expo-document-picker'
import * as FileSystem from 'expo-file-system/legacy'
import * as ImagePicker from 'expo-image-picker'
import { Image } from 'expo-image'
import { KeyboardAvoidingView } from 'react-native-keyboard-controller'
import {
  AlertCircle,
  ArrowDown,
  ArrowUp,
  ClipboardPaste,
  File as FileIcon,
  FilePen,
  Frame,
  Globe,
  Image as ImageIcon,
  MessageCircleQuestion,
  MessageSquare,
  MessageSquareShare,
  Paperclip,
  Pencil,
  RotateCcw,
  Square,
  SquareCheck,
  Terminal,
  Trash2,
  Wrench,
  X,
} from 'lucide-react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
import { mobileFileViewerKind } from '../lib/file-viewer'
import { agentFileCanvasName, openCanvas } from '../lib/canvas-links'
import { formatBytes, isImage } from '../lib/format'
import {
  SIDE_CHAT_MAX_ATTACHMENTS,
  buildSideChatMainAttachment,
  clipboardImageBase64,
  sideChatAttachmentsAvailable,
  sideChatAvailable,
  sideChatErrorMessage,
  sideChatLimit,
  sideChatMessageKey,
  sideChatRewindAvailable,
  sideChatSelectableMessageKeys,
  subscribeSideChatChanged,
  type SideChatExchange,
  type SideChatMessageKey,
  type SideChatStep,
  type SyncedSideChat,
} from '../lib/side-chat'
import { fonts } from '../lib/typography'
import { isImageUpload, photoAssetsToUploads } from '../lib/uploads'
import { attachmentImageSource, client, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import type { AgentFile, UploadRef } from '../types'
import { Text, TextInput } from './AppText'
import { CopyTextButton } from './CopyTextButton'
import { FileViewerContext } from './file-viewer/FileViewerContext'
import { MarkdownContent } from './MarkdownContent'
import { ModalSafeArea } from './ModalSafeArea'
import { IconButton, SheetCloseButton } from './ui'

// Draft text and uploaded attachments outlive the sheet, as on the desktop.
const drafts = new Map<string, string>()
const draftUploads = new Map<string, AgentFile[]>()

type ImagePreviewSource = { uri: string; headers?: Record<string, string>; cacheKey?: string }

interface SideChatEditingTurn {
  requestId: string
  previousDraft: string
  previousUploads: AgentFile[]
}

/** The composer's side chat button, shown where the server and provider support a synced side chat. */
export function SideChatButton({ sessionId, onPress }: { sessionId: string; onPress: () => void }) {
  const backend = useAppStore(state => state.sessions.find(value => value.id === sessionId)?.backend)
  const available = useAppStore(state => backend !== undefined && sideChatAvailable(state.health, backend))
  if (!available) return null
  // A 44 pt target on the 30 pt folder row: the margins keep the row's height.
  return <View style={styles.button}>
    <IconButton icon={MessageCircleQuestion} size={17} label="Side chat" testID="composer-side-chat" onPress={onPress} />
  </View>
}

/** Side questions about a chat, answered in a separate native conversation; the main agent never sees them. */
export function SideChatSheet({ sessionId, onClose }: { sessionId: string; onClose: () => void }) {
  const colors = usePalette()
  const fileViewer = useContext(FileViewerContext)
  const title = useAppStore(state => state.sessions.find(value => value.id === sessionId)?.title ?? '')
  const archived = useAppStore(state => Boolean(state.sessions.find(value => value.id === sessionId)?.archived))
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const connected = useAppStore(state => state.connected)
  const connecting = useAppStore(state => state.connecting)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const live = useAppStore(state => state.syncSessionId === sessionId && state.syncStatus === 'live')
  const limit = useAppStore(state => sideChatLimit(state.health))
  const rewindSupported = useAppStore(state => sideChatRewindAvailable(state.health))
  const attachmentsSupported = useAppStore(state => sideChatAttachmentsAvailable(state.health))
  const fontScale = useAppStore(state => state.fontScale)
  const draftKey = `${activeProfileId}:${sessionId}`
  const [draft, setDraftState] = useState(() => drafts.get(draftKey) ?? '')
  const [uploads, setUploadsState] = useState<AgentFile[]>(() => draftUploads.get(draftKey) ?? [])
  const [pendingUploads, setPendingUploads] = useState<UploadRef[]>([])
  const [failedUploads, setFailedUploads] = useState<UploadRef[]>([])
  const [attachMenuOpen, setAttachMenuOpen] = useState(false)
  const [editing, setEditing] = useState<SideChatEditingTurn | null>(null)
  const [rewinding, setRewinding] = useState(false)
  const [preview, setPreview] = useState<{ name: string; source: ImagePreviewSource } | null>(null)
  const [chat, setChat] = useState<SyncedSideChat | null>(null)
  const [sending, setSending] = useState<{ requestId: string; question: string; files: AgentFile[] } | null>(null)
  const [clearing, setClearing] = useState(false)
  const [selecting, setSelecting] = useState(false)
  const [selectedKeys, setSelectedKeys] = useState<Set<SideChatMessageKey>>(() => new Set())
  const [attachingToMain, setAttachingToMain] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [showLatest, setShowLatest] = useState(false)
  const revision = useRef(-1)
  const history = useRef<ScrollView>(null)
  const inputRef = useRef<TextInput>(null)
  const stickToBottom = useRef(true)
  const rewindingRef = useRef(false)
  const uploadsRef = useRef(uploads)
  uploadsRef.current = uploads
  const pendingUploadsRef = useRef(pendingUploads)
  pendingUploadsRef.current = pendingUploads

  const connectionReady = connected && !connecting && !switchingProfileId && client.isValidated

  const setDraft = (value: string) => { drafts.set(draftKey, value); setDraftState(value) }
  const setUploads = (next: AgentFile[] | ((current: AgentFile[]) => AgentFile[])) => {
    setUploadsState(current => {
      const resolved = typeof next === 'function' ? next(current) : next
      if (resolved.length) draftUploads.set(draftKey, resolved)
      else draftUploads.delete(draftKey)
      uploadsRef.current = resolved
      return resolved
    })
  }

  // A result from a previous server, connection or chat is dropped, as in the usage panel.
  const scopeIsCurrent = (connection: typeof client) => {
    const store = useAppStore.getState()
    return client === connection && !connection.isDisposed && connection.isValidated
      && store.activeProfileId === activeProfileId && store.profileGeneration === profileGeneration
      && store.selectedSessionId === sessionId
  }
  const apply = (next: SyncedSideChat) => {
    if (next.revision < revision.current) return
    revision.current = next.revision
    setChat(next)
    if (!rewindingRef.current) {
      setEditing(current => current && next.exchanges.some(item => item.request_id === current.requestId) ? current : null)
    }
  }
  const read = () => {
    const connection = client
    void connection.readSideChat(sessionId)
      .then(next => { if (scopeIsCurrent(connection)) { apply(next); setError(null) } })
      .catch(() => { if (scopeIsCurrent(connection)) setError('Could not sync side chat. Try again.') })
  }
  // Opening, and every change of the live stream (a reconnect may have missed a push), reads the server copy.
  useEffect(() => { if (connected) read() }, [connected, live, activeProfileId, profileGeneration, sessionId])
  useEffect(() => subscribeSideChatChanged(notification => {
    if (notification.profileId === activeProfileId && notification.profileGeneration === profileGeneration
      && notification.sessionId === sessionId && notification.revision > revision.current) read()
  }), [activeProfileId, profileGeneration, sessionId])

  const jumpToLatest = () => {
    stickToBottom.current = true
    setShowLatest(false)
    history.current?.scrollToEnd({ animated: true })
  }

  const handleHistoryScroll = (event: NativeSyntheticEvent<NativeScrollEvent>) => {
    const { contentOffset, contentSize, layoutMeasurement } = event.nativeEvent
    const atBottom = contentSize.height - contentOffset.y - layoutMeasurement.height < 48
    stickToBottom.current = atBottom
    setShowLatest(!atBottom)
  }

  const uploadFiles = async (items: UploadRef[]) => {
    if (!items.length || !connected || !attachmentsSupported) return
    const connection = client
    const remaining = Math.max(0, SIDE_CHAT_MAX_ATTACHMENTS - uploadsRef.current.length - pendingUploadsRef.current.length)
    const batch = items.slice(0, remaining)
    if (!batch.length) return
    setAttachMenuOpen(false)
    setError(null)
    setFailedUploads(current => current.filter(item => !batch.some(next => next.uri === item.uri)))
    setPendingUploads(current => [...current, ...batch])
    const results = await Promise.allSettled(batch.map(file => connection.upload(sessionId, file)))
    if (!scopeIsCurrent(connection)) return
    const succeeded: AgentFile[] = []
    const failed: UploadRef[] = []
    results.forEach((result, index) => {
      if (result.status === 'fulfilled') succeeded.push(result.value)
      else failed.push(batch[index])
    })
    setPendingUploads(current => current.filter(item => !batch.includes(item)))
    if (succeeded.length) {
      setUploads(current => {
        const seen = new Set(current.map(file => file.id))
        return [...current, ...succeeded.filter(file => !seen.has(file.id))].slice(0, SIDE_CHAT_MAX_ATTACHMENTS)
      })
    }
    if (failed.length) {
      setFailedUploads(current => [...current, ...failed.filter(item => !current.some(existing => existing.uri === item.uri))])
      setError(sideChatErrorMessage('side_chat_upload_failed'))
    }
  }

  const pickPhotos = async () => {
    if (!connected || !attachmentsSupported) return
    setAttachMenuOpen(false)
    try {
      const remaining = Math.max(1, SIDE_CHAT_MAX_ATTACHMENTS - uploadsRef.current.length - pendingUploadsRef.current.length)
      const result = await ImagePicker.launchImageLibraryAsync({
        mediaTypes: ['images'],
        allowsMultipleSelection: true,
        orderedSelection: true,
        selectionLimit: remaining,
      })
      if (!result.canceled) {
        const photos = photoAssetsToUploads(result.assets)
        if (photos.length) void uploadFiles(photos)
      }
    } catch {
      setError('Could not open photo library.')
    }
  }

  const pickDocuments = async () => {
    if (!connected || !attachmentsSupported) return
    setAttachMenuOpen(false)
    try {
      const result = await DocumentPicker.getDocumentAsync({ multiple: true, copyToCacheDirectory: true })
      if (!result.canceled && result.assets.length) {
        void uploadFiles(result.assets.map(file => ({ uri: file.uri, name: file.name, type: file.mimeType ?? undefined })))
      }
    } catch {
      setError('Could not open file picker.')
    }
  }

  const pasteClipboardImage = async () => {
    if (!connected || !attachmentsSupported) return
    setAttachMenuOpen(false)
    try {
      const pasted = await Clipboard.getImageAsync({ format: 'png' })
      const decoded = clipboardImageBase64(pasted?.data)
      if (!decoded) {
        setError('No image in clipboard.')
        return
      }
      if (!FileSystem.cacheDirectory) {
        setError('Could not stage clipboard image.')
        return
      }
      const name = `pasted-${Date.now()}.${decoded.extension}`
      const destination = `${FileSystem.cacheDirectory}side-chat-${name}`
      await FileSystem.writeAsStringAsync(destination, decoded.base64, { encoding: FileSystem.EncodingType.Base64 })
      void uploadFiles([{ uri: destination, name, type: decoded.mimeType }])
    } catch {
      setError('Could not read image from clipboard.')
    }
  }

  const running = chat?.exchanges.find(exchange => exchange.status === 'running')
  const question = draft.trim()
  const length = Array.from(question).length
  const effectiveUploads = attachmentsSupported ? uploads : []
  const hasContent = length > 0 || effectiveUploads.length > 0
  const canEdit = connected && chat !== null && rewindSupported && !running && !sending && !clearing && !rewinding
  const canSend = connected && chat !== null && !running && !sending && !clearing && !rewinding && pendingUploads.length === 0 && hasContent && length <= limit

  const startEdit = (exchange: SideChatExchange) => {
    if (!canEdit) return
    setAttachMenuOpen(false)
    setError(null)
    setEditing(current => ({
      requestId: exchange.request_id,
      previousDraft: current ? current.previousDraft : draft,
      previousUploads: current ? current.previousUploads : uploads,
    }))
    setDraft(exchange.question)
    setUploads(exchange.files ? [...exchange.files] : [])
    requestAnimationFrame(() => inputRef.current?.focus())
  }

  const cancelEdit = () => {
    if (!editing || rewinding) return
    setDraft(editing.previousDraft)
    setUploads(editing.previousUploads)
    setEditing(null)
    setError(null)
  }

  const rewindOnly = async () => {
    if (!editing || !chat || !connected || rewinding || running || sending || clearing) return
    const connection = client
    const targetRequestId = editing.requestId
    rewindingRef.current = true
    setRewinding(true)
    setError(null)
    try {
      const next = await connection.rewindSideChat(sessionId, {
        side_chat_id: chat.side_chat_id,
        to_request_id: targetRequestId,
        expected_revision: chat.revision,
      })
      if (!scopeIsCurrent(connection)) return
      apply(next)
      setEditing(null)
      setDraft('')
      setUploads([])
    } catch (cause) {
      if (!scopeIsCurrent(connection)) return
      read()
      setError(sideChatErrorMessage(cause))
    } finally {
      rewindingRef.current = false
      setRewinding(false)
    }
  }

  const send = async () => {
    if (!canSend || !chat) return
    const connection = client
    let targetChat = chat
    const editingTarget = editing
    const filesToSend = effectiveUploads
    const fileIds = filesToSend.map(file => file.id)

    if (editingTarget) {
      rewindingRef.current = true
      setRewinding(true)
      setError(null)
      try {
        targetChat = await connection.rewindSideChat(sessionId, {
          side_chat_id: chat.side_chat_id,
          to_request_id: editingTarget.requestId,
          expected_revision: chat.revision,
        })
        if (!scopeIsCurrent(connection)) return
        apply(targetChat)
      } catch (cause) {
        if (scopeIsCurrent(connection)) {
          read()
          setError(sideChatErrorMessage(cause))
        }
        return
      } finally {
        rewindingRef.current = false
        setRewinding(false)
      }
    }

    const requestId = `side-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
    stickToBottom.current = true
    setShowLatest(false)
    setAttachMenuOpen(false)
    setEditing(null)
    setSending({ requestId, question, files: filesToSend })
    setDraft('')
    setUploads([])
    setError(null)
    try {
      const next = await connection.submitSideChat(sessionId, {
        request_id: requestId,
        question,
        side_chat_id: targetChat.side_chat_id,
        after_request_id: targetChat.last_request_id ?? undefined,
        ...(fileIds.length ? { file_ids: fileIds } : {}),
      })
      if (scopeIsCurrent(connection)) apply(next)
    } catch (cause) {
      // The acknowledgement can be lost after the server accepted the question: read it back instead of
      // resending. Without a server copy (or a connection to check) the question and attachments return to the draft.
      const next = scopeIsCurrent(connection) ? await connection.readSideChat(sessionId).catch(() => null) : null
      if (next && scopeIsCurrent(connection)) apply(next)
      if (next?.exchanges.some(exchange => exchange.request_id === requestId)) return
      if (!drafts.get(draftKey) && question) setDraft(question)
      if (!uploadsRef.current.length && filesToSend.length) setUploads(filesToSend)
      setError(sideChatErrorMessage(cause))
    } finally {
      setSending(null)
    }
  }

  const stop = () => {
    if (!running) return
    const connection = client
    void connection.stopSideChat(sessionId, running.request_id)
      .then(next => { if (scopeIsCurrent(connection)) apply(next) })
      .catch(() => { if (scopeIsCurrent(connection)) setError('Could not confirm cancellation. Check the response and try Stop again.') })
  }

  const clear = () => {
    if (!chat || clearing || rewinding || attachingToMain) return
    const connection = client
    setClearing(true)
    setAttachMenuOpen(false)
    setSelecting(false)
    setSelectedKeys(new Set())
    setEditing(null)
    setDraft('')
    setUploads([])
    setPendingUploads([])
    setFailedUploads([])
    void connection.clearSideChat(sessionId, chat.side_chat_id)
      .then(next => { if (scopeIsCurrent(connection)) { apply(next); setError(null) } })
      .catch(cause => { if (scopeIsCurrent(connection)) setError(sideChatErrorMessage(cause)) })
      .finally(() => setClearing(false))
  }

  const allSelectableKeys = chat ? sideChatSelectableMessageKeys(chat.exchanges) : []
  const canAttachToMain = connectionReady && !archived && allSelectableKeys.length > 0
  const isSelecting = selecting && canAttachToMain
  const activeSelectedKeys = allSelectableKeys.filter(key => selectedKeys.has(key))
  const allSelected = allSelectableKeys.length > 0 && activeSelectedKeys.length === allSelectableKeys.length

  const toggleSelectMode = () => {
    if (!canAttachToMain || attachingToMain) return
    setAttachMenuOpen(false)
    setError(null)
    setSelecting(current => {
      if (current) {
        setSelectedKeys(new Set())
        return false
      }
      if (editing) cancelEdit()
      setSelectedKeys(new Set())
      return true
    })
  }

  const toggleMessageSelection = (key: SideChatMessageKey) => {
    setSelectedKeys(current => {
      const next = new Set(current)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  const toggleSelectAll = () => {
    setSelectedKeys(allSelected ? new Set() : new Set(allSelectableKeys))
  }

  const attachKeysToMain = async (keys: readonly SideChatMessageKey[]) => {
    if (!canAttachToMain || !chat || attachingToMain) return
    const payload = buildSideChatMainAttachment(chat.exchanges, keys, { chatTitle: title })
    if (!payload) return
    const connection = client
    setAttachingToMain(true)
    setError(null)
    let tempUri: string | null = null
    try {
      const filesToAdd: AgentFile[] = []
      if (payload.markdown) {
        const cacheDir = FileSystem.cacheDirectory
        if (!cacheDir) throw new Error('side_chat_attach_main_failed')
        tempUri = `${cacheDir}${payload.filename}`
        await FileSystem.writeAsStringAsync(tempUri, payload.markdown, { encoding: FileSystem.EncodingType.UTF8 })
        const uploaded = await connection.upload(sessionId, { uri: tempUri, name: payload.filename, type: 'text/markdown' })
        if (!scopeIsCurrent(connection)) return
        filesToAdd.push(uploaded)
      }
      if (payload.files.length > 0) filesToAdd.push(...payload.files)
      if (!scopeIsCurrent(connection)) return
      const added = useAppStore.getState().addExistingUploads(filesToAdd, profileGeneration, sessionId)
      if (!added) throw new Error('side_chat_attach_main_failed')
      setSelecting(false)
      setSelectedKeys(new Set())
      onClose()
    } catch {
      if (scopeIsCurrent(connection)) setError(sideChatErrorMessage('side_chat_attach_main_failed'))
    } finally {
      if (tempUri) void FileSystem.deleteAsync(tempUri, { idempotent: true }).catch(() => undefined)
      if (scopeIsCurrent(connection)) setAttachingToMain(false)
    }
  }

  const renderExchangeFiles = (files: AgentFile[] | undefined) => {
    if (!files?.length) return null
    return <View style={styles.exchangeFiles}>
      {files.map(file => {
        const image = isImage(file)
        const source = image && connectionReady ? attachmentImageSource(client, sessionId, file.id) : null
        if (image && source) {
          return <Pressable
            key={file.id}
            accessibilityRole="button"
            accessibilityLabel={`Preview ${file.filename}`}
            onPress={() => setPreview({ name: file.filename, source })}
            style={[styles.exchangeImageThumb, { borderColor: colors.border, backgroundColor: colors.surface }]}
          >
            <Image source={source} contentFit="cover" style={StyleSheet.absoluteFill} transition={120} />
          </Pressable>
        }
        const canvasName = agentFileCanvasName(file, sessionId)
        const canOpenInViewer = Boolean(canvasName || (fileViewer && mobileFileViewerKind(file.filename, file.content_type) !== 'unsupported'))
        return <Pressable
          key={file.id}
          disabled={!canOpenInViewer}
          accessibilityRole={canOpenInViewer ? 'button' : undefined}
          accessibilityLabel={file.filename}
          onPress={() => {
            if (canvasName) {
              onClose()
              requestAnimationFrame(() => openCanvas(canvasName, sessionId))
              return
            }
            if (!fileViewer || !canOpenInViewer) return
            onClose()
            fileViewer.openArtifacts({ sessionId, files: [file], initialId: file.id, ownerKey: `side-chat:${file.id}` })
          }}
          style={[styles.exchangeFileChip, { backgroundColor: colors.surface, borderColor: colors.border }]}
        >
          {canvasName ? <Frame size={13} color={colors.blue} /> : <FileIcon size={13} color={colors.muted} />}
          <Text style={[styles.exchangeFileName, { color: colors.text }]} numberOfLines={1}>{file.filename}</Text>
          {file.size ? <Text style={[styles.exchangeFileSize, { color: colors.muted }]}>{formatBytes(file.size)}</Text> : null}
        </Pressable>
      })}
    </View>
  }

  const questionBubble = (text: string, files: AgentFile[] | undefined, exchange?: SideChatExchange) => {
    const isEditingThis = Boolean(exchange && editing?.requestId === exchange.request_id)
    const userKey = exchange ? sideChatMessageKey(exchange.request_id, 'user') : null
    const userSelectable = Boolean(exchange && (text.trim() || files?.length))
    const selected = Boolean(isSelecting && userKey && selectedKeys.has(userKey))
    const bubbleContent = <View style={[
      styles.question,
      { backgroundColor: colors.raised },
      isEditingThis && { borderWidth: 1.5, borderColor: colors.blue },
      isSelecting && userSelectable && { borderWidth: 1.5, borderColor: selected ? colors.blue : colors.border },
    ]}>
      {text ? <Text selectable={!isSelecting} style={[styles.body, { color: colors.text }]}>{text}</Text> : null}
      {renderExchangeFiles(files)}
    </View>
    return <View style={styles.questionWrap}>
      {isSelecting && userKey && userSelectable
        ? <Pressable
          accessibilityRole="checkbox"
          accessibilityState={{ checked: selected }}
          accessibilityLabel="Select user message"
          testID={`side-chat-select-user-${exchange!.request_id}`}
          onPress={() => toggleMessageSelection(userKey)}
          style={styles.selectableRow}
        >
          {selected ? <SquareCheck size={16} color={colors.blue} /> : <Square size={16} color={colors.muted} />}
          {bubbleContent}
        </Pressable>
        : bubbleContent}
      {exchange && !isSelecting ? <View style={styles.bubbleActions}>
        {canAttachToMain && userKey && userSelectable ? <IconButton
          icon={MessageSquareShare}
          size={13}
          touchSize={28}
          label="Attach message to main chat"
          testID={`side-chat-attach-user-${exchange.request_id}`}
          disabled={attachingToMain}
          onPress={() => void attachKeysToMain([userKey])}
        /> : null}
        {text ? <CopyTextButton text={text} label="Copy message" testID={`side-chat-copy-user-${exchange.request_id}`} touchSize={28} /> : null}
        {canEdit ? <IconButton
          icon={Pencil}
          size={13}
          touchSize={28}
          label="Edit or rewind to this message"
          testID={`side-chat-edit-${exchange.request_id}`}
          onPress={() => startEdit(exchange)}
        /> : null}
      </View> : null}
    </View>
  }

  const status = (text: string, color = colors.muted) => <Text style={[styles.status, { color }]}>{text}</Text>
  // A push-triggered read can list the question before its POST returns.
  const pendingBubble = sending && !chat?.exchanges.some(exchange => exchange.request_id === sending.requestId)
  const hasShelf = attachmentsSupported && (uploads.length > 0 || pendingUploads.length > 0 || failedUploads.length > 0)

  return <Modal
    visible
    animationType="slide"
    presentationStyle="fullScreen"
    onRequestClose={() => {
      if (preview) { setPreview(null); return }
      if (isSelecting) { setSelecting(false); setSelectedKeys(new Set()); return }
      onClose()
    }}
  >
    <ModalSafeArea style={[styles.fill, { backgroundColor: colors.background }]} edges={['top', 'bottom']}>
      {/* keyboard-controller follows the IME inside a Modal's own window, as in the canvas sheet. */}
      <KeyboardAvoidingView behavior="padding" style={styles.fill}>
        <View style={[styles.header, { borderBottomColor: colors.border }]}>
          <MessageCircleQuestion size={20} color={colors.blue} />
          <View style={styles.titleWrap}>
            <Text style={[styles.title, { color: colors.text }]}>Side chat</Text>
            <Text style={[styles.subtitle, { color: colors.muted }]} numberOfLines={1}>About {title}</Text>
          </View>
          {canAttachToMain ? <>
            <IconButton
              icon={SquareCheck}
              size={17}
              selected={isSelecting}
              label="Select messages to attach to main chat"
              testID="side-chat-select-mode"
              disabled={attachingToMain}
              onPress={toggleSelectMode}
            />
            <IconButton
              icon={MessageSquareShare}
              size={17}
              label="Attach full side chat to main chat"
              testID="side-chat-attach-all"
              disabled={attachingToMain}
              onPress={() => void attachKeysToMain(allSelectableKeys)}
            />
          </> : null}
          <IconButton icon={Trash2} label="Clear side chat" testID="side-chat-clear" disabled={!chat || !connected || Boolean(sending) || clearing || rewinding || attachingToMain} onPress={clear} />
          <SheetCloseButton label="Close side chat" testID="side-chat-close" onPress={onClose} />
        </View>
        <View style={styles.historyWrap}>
          <ScrollView
            ref={history}
            style={styles.fill}
            contentContainerStyle={styles.history}
            keyboardShouldPersistTaps="handled"
            scrollEventThrottle={16}
            onScroll={handleHistoryScroll}
            onContentSizeChange={() => { if (stickToBottom.current) history.current?.scrollToEnd({ animated: false }) }}
          >
            {!chat && connected && !error ? <View style={styles.row}><ActivityIndicator color={colors.muted} />{status('Loading side chat…')}</View> : null}
            {chat && !chat.exchanges.length && !sending ? status('Ask about this conversation. Your main task keeps running.') : null}
            {chat?.exchanges.map(exchange => {
              const assistantKey = sideChatMessageKey(exchange.request_id, 'assistant')
              const assistantSelected = Boolean(isSelecting && selectedKeys.has(assistantKey))
              return <View key={exchange.request_id} style={styles.exchange}>
              {questionBubble(exchange.question, exchange.files, exchange)}
              {exchange.steps?.length ? <SideChatSteps steps={exchange.steps} live={exchange.status === 'running'} /> : null}
              {exchange.answer ? (isSelecting
                ? <Pressable
                  accessibilityRole="checkbox"
                  accessibilityState={{ checked: assistantSelected }}
                  accessibilityLabel="Select assistant message"
                  testID={`side-chat-select-assistant-${exchange.request_id}`}
                  onPress={() => toggleMessageSelection(assistantKey)}
                  style={[
                    styles.selectableAnswer,
                    { borderColor: assistantSelected ? colors.blue : colors.border, backgroundColor: assistantSelected ? `${colors.blue}14` : 'transparent' },
                  ]}
                >
                  <View style={styles.selectableAnswerCheck}>
                    {assistantSelected ? <SquareCheck size={16} color={colors.blue} /> : <Square size={16} color={colors.muted} />}
                  </View>
                  <View style={styles.grow}>
                    <MarkdownContent webLinks="system" value={exchange.answer} fontScale={fontScale} sourceSessionId={sessionId} />
                  </View>
                </Pressable>
                : <View style={styles.answerWrap}>
                  <MarkdownContent webLinks="system" value={exchange.answer} fontScale={fontScale} sourceSessionId={sessionId} />
                  <View style={styles.answerActions}>
                    {canAttachToMain ? <IconButton
                      icon={MessageSquareShare}
                      size={13}
                      touchSize={28}
                      label="Attach answer to main chat"
                      testID={`side-chat-attach-assistant-${exchange.request_id}`}
                      disabled={attachingToMain}
                      onPress={() => void attachKeysToMain([assistantKey])}
                    /> : null}
                    <CopyTextButton text={exchange.answer} label="Copy answer" testID={`side-chat-copy-assistant-${exchange.request_id}`} touchSize={28} />
                  </View>
                </View>) : null}
              {exchange.status === 'running' ? status('Answering…')
                : exchange.status === 'cancelled' ? status('Response cancelled.')
                  : exchange.status === 'failed' || exchange.status === 'interrupted'
                    ? status(sideChatErrorMessage(exchange.error ?? `side_question_${exchange.status}`), colors.red) : null}
            </View>})}
            {pendingBubble ? <View style={styles.exchange}>{questionBubble(sending.question, sending.files)}{status('Answering…')}</View> : null}
          </ScrollView>
          {showLatest ? <Pressable
            accessibilityRole="button"
            accessibilityLabel="Jump to latest"
            testID="side-chat-jump-latest"
            onPress={jumpToLatest}
            style={[styles.jumpLatest, { backgroundColor: colors.surface, borderColor: colors.border }]}
          >
            <ArrowDown size={15} color={colors.text} />
          </Pressable> : null}
        </View>
        <View style={styles.footer}>
          {!connected ? status('Connect to the server to ask a side question.') : null}
          {error ? <View style={styles.row}>
            <Text accessibilityRole="alert" style={[styles.status, styles.grow, { color: colors.red }]}>{error}</Text>
            {!chat ? <Pressable accessibilityRole="button" onPress={read} hitSlop={8}><Text style={[styles.retry, { color: colors.blue }]}>Retry</Text></Pressable> : null}
          </View> : null}
          {length > limit ? status(`${length} / ${limit} characters`, colors.red) : null}
          {isSelecting ? <View testID="side-chat-selection-bar" style={[styles.selectionBar, { backgroundColor: colors.raised, borderColor: colors.border }]}>
            <Pressable
              accessibilityRole="button"
              testID="side-chat-select-all"
              disabled={attachingToMain}
              onPress={toggleSelectAll}
              style={styles.selectionAction}
            >
              <Text style={{ color: colors.blue, fontSize: 12.5, fontWeight: '700' }}>{allSelected ? 'Clear' : 'Select all'}</Text>
            </Pressable>
            <Text style={[styles.selectionCount, { color: colors.muted }]}>{`${activeSelectedKeys.length} selected`}</Text>
            <Pressable
              accessibilityRole="button"
              testID="side-chat-select-cancel"
              disabled={attachingToMain}
              onPress={toggleSelectMode}
              style={styles.selectionAction}
            >
              <Text style={{ color: colors.muted, fontSize: 12.5, fontWeight: '700' }}>Cancel</Text>
            </Pressable>
            <Pressable
              accessibilityRole="button"
              testID="side-chat-attach-selected"
              disabled={activeSelectedKeys.length === 0 || attachingToMain}
              onPress={() => void attachKeysToMain(activeSelectedKeys)}
              style={[styles.selectionConfirm, { backgroundColor: colors.blue, opacity: activeSelectedKeys.length === 0 || attachingToMain ? 0.45 : 1 }]}
            >
              {attachingToMain
                ? <ActivityIndicator size="small" color="white" />
                : <MessageSquareShare size={13} color="white" />}
              <Text style={styles.selectionConfirmText}>{`Attach (${activeSelectedKeys.length})`}</Text>
            </Pressable>
          </View> : null}
          {editing ? <View testID="side-chat-editing-banner" accessibilityRole="summary" style={[styles.editingBanner, { backgroundColor: colors.raised, borderColor: colors.border }]}>
            <Pencil size={13} color={colors.blue} />
            <Text style={[styles.editingBannerText, { color: colors.text }]}>Editing an earlier side message. Sending replaces it and everything after it.</Text>
            <Pressable
              accessibilityRole="button"
              accessibilityLabel="Rewind"
              testID="side-chat-rewind-only"
              disabled={rewinding}
              onPress={() => void rewindOnly()}
              style={[styles.editingAction, { opacity: rewinding ? 0.5 : 1 }]}
            >
              <RotateCcw size={12} color={colors.blue} />
              <Text style={{ color: colors.blue, fontSize: 12, fontWeight: '800' }}>Rewind</Text>
            </Pressable>
            <Pressable
              accessibilityRole="button"
              accessibilityLabel="Cancel edit"
              testID="side-chat-cancel-edit"
              disabled={rewinding}
              onPress={cancelEdit}
              style={[styles.editingAction, { opacity: rewinding ? 0.5 : 1 }]}
            >
              <Text style={{ color: colors.muted, fontSize: 12, fontWeight: '700' }}>Cancel</Text>
            </Pressable>
          </View> : null}
          {attachMenuOpen && attachmentsSupported ? <View testID="side-chat-attach-menu" style={[styles.attachMenu, { backgroundColor: colors.surface, borderColor: colors.border }]}>
            <Pressable accessibilityRole="button" testID="side-chat-attach-photos" onPress={() => void pickPhotos()} style={styles.attachOption}>
              <ImageIcon size={15} color={colors.blue} />
              <Text style={[styles.attachOptionText, { color: colors.text }]}>Photos</Text>
            </Pressable>
            <Pressable accessibilityRole="button" testID="side-chat-attach-paste" onPress={() => void pasteClipboardImage()} style={styles.attachOption}>
              <ClipboardPaste size={15} color={colors.blue} />
              <Text style={[styles.attachOptionText, { color: colors.text }]}>Paste image</Text>
            </Pressable>
            <Pressable accessibilityRole="button" testID="side-chat-attach-files" onPress={() => void pickDocuments()} style={styles.attachOption}>
              <FileIcon size={15} color={colors.blue} />
              <Text style={[styles.attachOptionText, { color: colors.text }]}>Files</Text>
            </Pressable>
          </View> : null}
          {hasShelf ? <ScrollView
            horizontal
            testID="side-chat-attachment-shelf"
            showsHorizontalScrollIndicator={false}
            keyboardShouldPersistTaps="handled"
            contentContainerStyle={styles.uploads}
          >
            {uploads.map(file => {
              const image = isImage(file)
              const source = image && connectionReady ? attachmentImageSource(client, sessionId, file.id) : null
              return <View key={`ready:${file.id}`} testID={`side-chat-attachment-${file.id}`} style={[styles.uploadChip, { backgroundColor: colors.raised, borderColor: colors.border }]}>
                <Pressable
                  disabled={!source}
                  accessibilityRole={source ? 'button' : undefined}
                  accessibilityLabel={source ? `Preview ${file.filename}` : file.filename}
                  onPress={() => source && setPreview({ name: file.filename, source })}
                  style={styles.uploadIdentity}
                >
                  <View style={[styles.uploadThumb, { backgroundColor: colors.surface }]}>
                    {source ? <Image source={source} contentFit="cover" style={StyleSheet.absoluteFill} transition={120} /> : <FileIcon size={16} color={colors.muted} />}
                  </View>
                  <View style={styles.uploadMetaWrap}>
                    <Text style={[styles.uploadName, { color: colors.text }]} numberOfLines={1}>{file.filename}</Text>
                    <Text style={[styles.uploadMeta, { color: colors.muted }]} numberOfLines={1}>{formatBytes(file.size) || (image ? 'Photo' : 'File')}</Text>
                  </View>
                </Pressable>
                <IconButton icon={X} size={13} touchSize={28} label={`Remove ${file.filename}`} onPress={() => setUploads(current => current.filter(item => item.id !== file.id))} />
              </View>
            })}
            {pendingUploads.map((file, index) => {
              const image = isImageUpload(file)
              return <View key={`pending:${file.uri}:${index}`} style={[styles.uploadChip, { backgroundColor: colors.raised, borderColor: colors.border }]}>
                <View style={styles.uploadIdentity}>
                  <View style={[styles.uploadThumb, { backgroundColor: colors.surface }]}>
                    {image ? <Image source={{ uri: file.uri }} contentFit="cover" style={StyleSheet.absoluteFill} /> : <FileIcon size={16} color={colors.muted} />}
                    <View style={styles.uploadBusy}><ActivityIndicator size="small" color="white" /></View>
                  </View>
                  <View style={styles.uploadMetaWrap}>
                    <Text style={[styles.uploadName, { color: colors.text }]} numberOfLines={1}>{file.name}</Text>
                    <Text style={[styles.uploadMeta, { color: colors.blue }]} numberOfLines={1}>Uploading…</Text>
                  </View>
                </View>
              </View>
            })}
            {failedUploads.map((file, index) => <View key={`failed:${file.uri}:${index}`} style={[styles.uploadChip, { backgroundColor: `${colors.red}12`, borderColor: colors.red }]}>
              <Pressable
                accessibilityRole="button"
                accessibilityLabel={`Retry ${file.name}`}
                onPress={() => void uploadFiles([file])}
                style={styles.uploadIdentity}
              >
                <View style={[styles.uploadThumb, { backgroundColor: colors.surface }]}>
                  <AlertCircle size={16} color={colors.red} />
                </View>
                <View style={styles.uploadMetaWrap}>
                  <Text style={[styles.uploadName, { color: colors.text }]} numberOfLines={1}>{file.name}</Text>
                  <Text style={[styles.uploadMeta, { color: colors.red }]} numberOfLines={1}>Failed · Retry</Text>
                </View>
              </Pressable>
              <IconButton icon={X} size={13} touchSize={28} label={`Remove ${file.name}`} onPress={() => setFailedUploads(current => current.filter(item => item.uri !== file.uri))} />
            </View>)}
          </ScrollView> : null}
          <View style={[styles.composer, { backgroundColor: colors.surface, borderColor: colors.border }]}>
            {attachmentsSupported ? <IconButton
              icon={Paperclip}
              size={17}
              label="Attach photos, paste image, or files"
              testID="side-chat-attach"
              disabled={!connected || chat === null || rewinding || clearing}
              onPress={() => setAttachMenuOpen(open => !open)}
            /> : null}
            <TextInput
              ref={inputRef}
              testID="side-chat-input"
              accessibilityLabel="Side message"
              value={draft}
              onChangeText={setDraft}
              multiline
              editable={connected && chat !== null && !rewinding}
              placeholder="Ask a side question…"
              placeholderTextColor={colors.muted}
              style={[styles.input, { color: colors.text, paddingLeft: attachmentsSupported ? 2 : 12 }]}
            />
            {running
              ? <IconButton icon={Square} label="Cancel side response" testID="side-chat-stop" onPress={stop} />
              : <IconButton icon={ArrowUp} label="Send side message" testID="side-chat-send" disabled={!canSend} onPress={() => void send()} />}
          </View>
          {status('Only in this side chat · not sent to the main agent')}
        </View>
      </KeyboardAvoidingView>
      {preview ? <View style={[styles.previewOverlay, { backgroundColor: colors.background }]}>
        <View style={[styles.previewHeader, { borderBottomColor: colors.border }]}>
          <Text style={[styles.previewTitle, { color: colors.text }]} numberOfLines={1}>{preview.name}</Text>
          <SheetCloseButton label="Close image preview" testID="side-chat-preview-close" onPress={() => setPreview(null)} />
        </View>
        <View style={styles.previewBody}>
          <Image source={preview.source} contentFit="contain" style={StyleSheet.absoluteFill} transition={120} />
        </View>
      </View> : null}
    </ModalSafeArea>
  </Modal>
}

const STEP_ICONS = { command: Terminal, file_change: FilePen, tool: Wrench, web_search: Globe, message: MessageSquare }

/** A Codex/Cursor/Claude side answer's tool calls and interim messages: listed while it runs, folded behind "Steps (N)" after. */
function SideChatSteps({ steps, live }: { steps: SideChatStep[]; live: boolean }) {
  const colors = usePalette()
  const [open, setOpen] = useState(false)
  return <View style={styles.steps}>
    {!live ? <Pressable accessibilityRole="button" accessibilityState={{ expanded: open }} onPress={() => setOpen(!open)} hitSlop={8}>
      <Text style={[styles.status, { color: colors.blue }]}>Steps ({steps.length})</Text>
    </Pressable> : null}
    {(live || open) && steps.map(step => {
      // A kind added by a newer server renders with a generic icon.
      const Icon = STEP_ICONS[step.kind] ?? Wrench
      const color = step.status === 'failed' ? colors.red : colors.muted
      return <View key={step.id} style={styles.step} accessibilityLabel={step.status === 'failed' ? `${step.title}, failed` : undefined}>
        <View style={styles.row}>
          {live && step.status === 'running' ? <ActivityIndicator size="small" color={colors.muted} /> : <Icon size={13} color={color} />}
          <Text selectable style={[styles.stepTitle, { color: colors.muted }, step.kind !== 'message' && styles.mono]} numberOfLines={3}>{step.title}</Text>
        </View>
        {!live && step.output ? <View style={[styles.stepOutputWrap, { backgroundColor: colors.raised }]}>
          <Text selectable style={[styles.stepOutput, styles.mono, { color: colors.muted }]} numberOfLines={8}>{step.output}</Text>
          <CopyTextButton text={step.output} label="Copy step output" testID={`side-chat-copy-step-${step.id}`} touchSize={26} />
        </View> : null}
      </View>
    })}
  </View>
}

const styles = StyleSheet.create({
  button: { marginVertical: -7 },
  fill: { flex: 1 },
  grow: { flex: 1, minWidth: 0 },
  header: { minHeight: 64, paddingHorizontal: 14, flexDirection: 'row', alignItems: 'center', gap: 9, borderBottomWidth: StyleSheet.hairlineWidth },
  titleWrap: { flex: 1, minWidth: 0 },
  title: { fontSize: 17, fontWeight: '800' },
  subtitle: { fontSize: 12, marginTop: 2 },
  historyWrap: { flex: 1, position: 'relative' },
  history: { padding: 14, gap: 16 },
  exchange: { gap: 8 },
  questionWrap: { alignSelf: 'flex-end', maxWidth: '88%', alignItems: 'flex-end', gap: 2 },
  question: { borderRadius: 12, paddingHorizontal: 12, paddingVertical: 8, gap: 6 },
  bubbleActions: { flexDirection: 'row', alignItems: 'center', gap: 2 },
  exchangeFiles: { flexDirection: 'row', flexWrap: 'wrap', gap: 6 },
  exchangeImageThumb: { width: 84, height: 84, borderRadius: 8, overflow: 'hidden', borderWidth: StyleSheet.hairlineWidth },
  exchangeFileChip: { flexDirection: 'row', alignItems: 'center', gap: 5, maxWidth: 220, paddingHorizontal: 8, paddingVertical: 5, borderRadius: 8, borderWidth: StyleSheet.hairlineWidth },
  exchangeFileName: { fontSize: 12, fontWeight: '600', flexShrink: 1 },
  exchangeFileSize: { fontSize: 11 },
  answerWrap: { gap: 2 },
  answerActions: { flexDirection: 'row', alignItems: 'center', justifyContent: 'flex-start' },
  body: { fontSize: 15, lineHeight: 21 },
  row: { flexDirection: 'row', alignItems: 'center', gap: 8 },
  status: { fontSize: 12.5, lineHeight: 18 },
  steps: { gap: 4 },
  step: { gap: 4 },
  stepTitle: { flex: 1, minWidth: 0, fontSize: 12, lineHeight: 17 },
  stepOutputWrap: { marginLeft: 21, paddingLeft: 8, paddingRight: 2, paddingVertical: 4, borderRadius: 6, flexDirection: 'row', alignItems: 'flex-start', gap: 4 },
  stepOutput: { flex: 1, minWidth: 0, fontSize: 11, lineHeight: 15 },
  mono: { fontFamily: fonts.mono },
  retry: { fontSize: 13, fontWeight: '700' },
  jumpLatest: { position: 'absolute', right: 14, bottom: 10, width: 34, height: 34, borderRadius: 17, borderWidth: StyleSheet.hairlineWidth, alignItems: 'center', justifyContent: 'center' },
  footer: { paddingHorizontal: 12, paddingBottom: 8, gap: 6 },
  editingBanner: { flexDirection: 'row', alignItems: 'center', gap: 8, paddingHorizontal: 10, paddingVertical: 7, borderRadius: 10, borderWidth: StyleSheet.hairlineWidth },
  editingBannerText: { flex: 1, fontSize: 12, lineHeight: 16 },
  editingAction: { flexDirection: 'row', alignItems: 'center', gap: 3, paddingHorizontal: 4, paddingVertical: 3 },
  selectableRow: { flexDirection: 'row', alignItems: 'center', gap: 8, maxWidth: '100%' },
  selectableAnswer: { flexDirection: 'row', alignItems: 'flex-start', gap: 8, padding: 8, borderRadius: 10, borderWidth: 1.2 },
  selectableAnswerCheck: { paddingTop: 2 },
  selectionBar: { flexDirection: 'row', alignItems: 'center', gap: 8, paddingHorizontal: 10, paddingVertical: 8, borderRadius: 10, borderWidth: StyleSheet.hairlineWidth },
  selectionCount: { flex: 1, fontSize: 12.5 },
  selectionAction: { paddingHorizontal: 4, paddingVertical: 4 },
  selectionConfirm: { flexDirection: 'row', alignItems: 'center', gap: 5, paddingHorizontal: 10, paddingVertical: 6, borderRadius: 8 },
  selectionConfirmText: { color: 'white', fontSize: 12.5, fontWeight: '700' },
  attachMenu: { flexDirection: 'row', alignItems: 'center', justifyContent: 'space-around', paddingVertical: 6, paddingHorizontal: 8, borderRadius: 10, borderWidth: StyleSheet.hairlineWidth, gap: 6 },
  attachOption: { flexDirection: 'row', alignItems: 'center', gap: 6, paddingHorizontal: 10, paddingVertical: 6 },
  attachOptionText: { fontSize: 13, fontWeight: '600' },
  uploads: { flexDirection: 'row', gap: 8, paddingVertical: 2 },
  uploadChip: { flexDirection: 'row', alignItems: 'center', borderRadius: 10, borderWidth: StyleSheet.hairlineWidth, paddingLeft: 6, paddingRight: 2, paddingVertical: 5, maxWidth: 210, gap: 4 },
  uploadIdentity: { flexDirection: 'row', alignItems: 'center', gap: 7, flexShrink: 1 },
  uploadThumb: { width: 34, height: 34, borderRadius: 6, overflow: 'hidden', alignItems: 'center', justifyContent: 'center' },
  uploadBusy: { position: 'absolute', top: 0, right: 0, bottom: 0, left: 0, backgroundColor: 'rgba(0,0,0,0.45)', alignItems: 'center', justifyContent: 'center' },
  uploadMetaWrap: { flexShrink: 1, maxWidth: 120 },
  uploadName: { fontSize: 12, fontWeight: '600' },
  uploadMeta: { fontSize: 10.5 },
  composer: { flexDirection: 'row', alignItems: 'flex-end', borderWidth: StyleSheet.hairlineWidth, borderRadius: 12, paddingHorizontal: 4 },
  input: { flex: 1, minHeight: 44, maxHeight: 160, fontSize: 15, paddingVertical: 11 },
  previewOverlay: { position: 'absolute', top: 0, right: 0, bottom: 0, left: 0, zIndex: 20 },
  previewHeader: { minHeight: 56, paddingHorizontal: 14, flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between', borderBottomWidth: StyleSheet.hairlineWidth, gap: 10 },
  previewTitle: { flex: 1, fontSize: 15, fontWeight: '700' },
  previewBody: { flex: 1, margin: 12 },
})
