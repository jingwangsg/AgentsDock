import { useEffect, useRef, useState } from 'react'
import { Pressable, StyleSheet, View } from 'react-native'
import { DEFAULT_HANDOVER_TEMPLATE, MAX_HANDOVER_TEMPLATE_CHARS, validateHandoverTemplate } from '../lib/chat-references'
import { capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import { Text, TextInput } from './AppText'

function formatError(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/** Settings → Handover message template, stored on the active server and shared with Desktop. */
export function HandoverTemplateSettings({ visible }: { visible: boolean }) {
  const colors = usePalette()
  const profileId = useAppStore(state => state.activeProfileId)
  const generation = useAppStore(state => state.profileGeneration)
  const ready = useAppStore(state => state.connected && !state.connecting && !state.workspaceAdopting && !state.switchingProfileId)
  const [supported, setSupported] = useState(true)
  const [loading, setLoading] = useState(false)
  const [saving, setSaving] = useState(false)
  const [storedTemplate, setStoredTemplate] = useState<string | null>(null)
  const [draft, setDraft] = useState(DEFAULT_HANDOVER_TEMPLATE)
  const [statusMessage, setStatusMessage] = useState<string | null>(null)
  const [errorMessage, setErrorMessage] = useState<string | null>(null)
  const epochRef = useRef(0)

  useEffect(() => {
    const epoch = ++epochRef.current
    setStoredTemplate(null)
    setDraft(DEFAULT_HANDOVER_TEMPLATE)
    setSupported(true)
    setLoading(false)
    setSaving(false)
    setErrorMessage(null)
    setStatusMessage(null)
    const connection = client
    if (!visible || !ready || !profileId || typeof connection.handoverTemplate !== 'function') {
      return () => { epochRef.current += 1 }
    }
    setLoading(true)
    void connection.handoverTemplate().then(pref => {
      if (epoch !== epochRef.current || !capturedConnectionIsCurrent(connection, profileId, generation)) return
      setSupported(true)
      const saved = pref.template?.trim() || null
      setStoredTemplate(saved)
      setDraft(saved ?? DEFAULT_HANDOVER_TEMPLATE)
    }).catch(error => {
      if (epoch !== epochRef.current || !capturedConnectionIsCurrent(connection, profileId, generation)) return
      const status = (error as { status?: number })?.status
      if (status === 404 || status === 405 || status === 501) {
        setSupported(false)
        setStoredTemplate(null)
        setDraft(DEFAULT_HANDOVER_TEMPLATE)
      } else {
        setErrorMessage(formatError(error))
      }
    }).finally(() => {
      if (epoch === epochRef.current) setLoading(false)
    })
    return () => { epochRef.current += 1 }
  }, [generation, profileId, ready, visible])

  if (!visible || !ready || !profileId) return null

  const dirty = draft.trim() !== (storedTemplate ?? DEFAULT_HANDOVER_TEMPLATE).trim()

  const save = async () => {
    if (!supported || saving) return
    const check = validateHandoverTemplate(draft)
    if (!check.ok) {
      setErrorMessage(
        check.reason === 'too_long'
          ? `Handover template must be at most ${MAX_HANDOVER_TEMPLATE_CHARS} characters.`
          : 'Include {{chat}} in the template so the target chat receives a real @ reference.',
      )
      setStatusMessage(null)
      return
    }
    const connection = client
    const epoch = ++epochRef.current
    setSaving(true)
    setErrorMessage(null)
    setStatusMessage(null)
    try {
      const next = await connection.setHandoverTemplate(check.value)
      if (epoch !== epochRef.current || !capturedConnectionIsCurrent(connection, profileId, generation)) return
      const saved = next.template?.trim() || null
      setStoredTemplate(saved)
      setDraft(saved ?? DEFAULT_HANDOVER_TEMPLATE)
      setStatusMessage('Handover template saved on this server.')
    } catch (error) {
      if (epoch === epochRef.current) setErrorMessage(formatError(error))
    } finally {
      if (epoch === epochRef.current) setSaving(false)
    }
  }

  const reset = async () => {
    if (!supported || saving) return
    const connection = client
    const epoch = ++epochRef.current
    setSaving(true)
    setErrorMessage(null)
    setStatusMessage(null)
    try {
      await connection.setHandoverTemplate(null)
      if (epoch !== epochRef.current || !capturedConnectionIsCurrent(connection, profileId, generation)) return
      setStoredTemplate(null)
      setDraft(DEFAULT_HANDOVER_TEMPLATE)
      setStatusMessage('Restored default handover template.')
    } catch (error) {
      if (epoch === epochRef.current) setErrorMessage(formatError(error))
    } finally {
      if (epoch === epochRef.current) setSaving(false)
    }
  }

  return <>
    <View style={styles.labelRow}>
      <Text style={[styles.label, { color: colors.muted }]}>Handover message template</Text>
    </View>
    <Text style={[styles.help, { color: colors.muted }]}>Used when handing over a chat from the chat menu and when a handover-and-archive agent completes. Stored on this server and shared with Desktop.</Text>
    {!supported ? (
      <Text style={[styles.help, { color: colors.muted }]}>Update AgentsServer to customize and sync the handover template across Desktop and Mobile.</Text>
    ) : <>
      <TextInput
        testID="settings-handover-template"
        accessibilityLabel="Handover message template"
        multiline
        value={draft}
        editable={!loading && !saving}
        onChangeText={value => {
          setDraft(value)
          setErrorMessage(null)
          setStatusMessage(null)
        }}
        style={[styles.textarea, { color: colors.text, borderColor: colors.border, backgroundColor: colors.raised }]}
      />
      <Text style={[styles.help, { color: colors.muted }]}>Placeholders: {'{{chat}}'} (required @ reference chip), {'{{session_id}}'} (source session ID).</Text>
      {errorMessage ? <Text testID="settings-handover-template-error" style={[styles.help, { color: colors.red }]}>{errorMessage}</Text> : null}
      {statusMessage ? <Text testID="settings-handover-template-status" style={[styles.help, { color: colors.green }]}>{statusMessage}</Text> : null}
      <View style={styles.buttonRow}>
        <Pressable
          testID="settings-handover-template-reset"
          accessibilityRole="button"
          accessibilityLabel="Reset handover template to default"
          disabled={loading || saving || (storedTemplate === null && !dirty)}
          onPress={() => void reset()}
          style={[styles.secondary, { backgroundColor: colors.raised, opacity: loading || saving || (storedTemplate === null && !dirty) ? 0.45 : 1 }]}
        >
          <Text style={{ color: colors.text, fontWeight: '700' }}>Reset to default</Text>
        </Pressable>
        <Pressable
          testID="settings-handover-template-save"
          accessibilityRole="button"
          accessibilityLabel="Save handover template"
          disabled={loading || saving || !dirty}
          onPress={() => void save()}
          style={[styles.primary, { backgroundColor: colors.blue, opacity: loading || saving || !dirty ? 0.45 : 1 }]}
        >
          <Text style={[styles.primaryText, { color: colors.textOnAccent }]}>{saving ? 'Saving…' : 'Save template'}</Text>
        </Pressable>
      </View>
    </>}
  </>
}

const styles = StyleSheet.create({
  labelRow: { minHeight: 20, flexDirection: 'row', alignItems: 'center', gap: 8 },
  label: { fontSize: 11, fontWeight: '700' },
  help: { fontSize: 11, lineHeight: 16 },
  textarea: { minHeight: 110, maxHeight: 240, borderWidth: StyleSheet.hairlineWidth, borderRadius: 6, padding: 10, fontSize: 14, textAlignVertical: 'top' },
  primary: { minHeight: 44, borderRadius: 6, alignItems: 'center', justifyContent: 'center', paddingHorizontal: 16 },
  primaryText: { fontWeight: '800' },
  secondary: { minHeight: 44, borderRadius: 6, alignItems: 'center', justifyContent: 'center', paddingHorizontal: 16 },
  buttonRow: { flexDirection: 'row', justifyContent: 'flex-end', gap: 7 },
})
