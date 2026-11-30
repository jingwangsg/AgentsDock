import type { ReactNode } from 'react'
import { Modal, Pressable, ScrollView, StyleSheet, View } from 'react-native'
import { Goal, Pencil, Trash2, type LucideIcon } from 'lucide-react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
import { Alert } from '../lib/alert'
import { usePalette } from '../theme'
import { Text } from './AppText'
import { ModalSafeArea } from './ModalSafeArea'
import { SheetCloseButton } from './ui'

export interface GoalBarAction {
  testID: string
  label: string
  accessibilityLabel: string
  icon: LucideIcon
  disabled?: boolean
  onPress: () => void
}

/** An active provider goal, as the desktop's summary bar shows it. Shared presentation; each provider owns its goal state and actions. */
export function GoalBar({ testID, label, text, metadata, busy, disabled, clearDisabled = disabled, accent, leadingAction, onEdit, onClear }: {
  testID: string
  label: string
  text: string
  metadata: string | null
  busy: boolean
  disabled: boolean
  clearDisabled?: boolean
  accent?: string
  leadingAction?: GoalBarAction | null
  onEdit: () => void
  onClear: () => void
}) {
  const colors = usePalette()
  const tint = accent ?? colors.blue
  const clearLabel = busy ? 'Clear & stop' : 'Clear'
  const confirmClear = () => {
    Alert.alert(busy ? 'Clear the goal and stop current work?' : `Clear ${label}?`, text, [
      { text: 'Cancel', style: 'cancel' },
      { text: busy ? 'Clear & stop' : 'Clear goal', style: 'destructive', onPress: onClear },
    ])
  }
  const clearButton = <Pressable
    testID={`${testID}-clear`}
    accessibilityRole="button"
    accessibilityLabel={busy ? 'Clear the goal and stop current work' : `Clear ${label}`}
    disabled={clearDisabled}
    onPress={confirmClear}
    style={({ pressed }) => [
      styles.action,
      leadingAction ? styles.stackedAction : null,
      { backgroundColor: colors.raised, opacity: clearDisabled ? 0.5 : pressed ? 0.65 : 1 },
    ]}
  ><Trash2 size={15} color={colors.red} /><Text style={[styles.actionLabel, { color: colors.red }]}>{clearLabel}</Text></Pressable>
  const summary = <Pressable testID={`${testID}-edit`} accessibilityRole="button" accessibilityLabel={`Edit ${label}`} disabled={disabled} onPress={onEdit} style={styles.summary}>
    <Goal size={18} color={tint} />
    <View style={styles.grow}>
      <Text testID={`${testID}-condition`} style={[styles.condition, { color: colors.text }]} numberOfLines={2}>{text}</Text>
      {metadata ? <Text style={[styles.meta, { color: colors.muted }]}>{metadata}</Text> : null}
    </View>
    <Pencil size={16} color={colors.muted} />
  </Pressable>

  if (!leadingAction) {
    return <View testID={`${testID}-bar`} accessibilityLabel={label} style={[styles.card, { backgroundColor: colors.surface, borderColor: tint }]}>
      {/* Saving an edited goal while the agent works stops the current turn first; the editor (Composer.openGoalCommand) says so. */}
      {summary}
      {clearButton}
    </View>
  }

  const LeadingIcon = leadingAction.icon
  const leadingDisabled = Boolean(leadingAction.disabled)
  return <View testID={`${testID}-bar`} accessibilityLabel={label} style={[styles.stackedCard, { backgroundColor: colors.surface, borderColor: tint }]}>
    {summary}
    <View style={styles.actionRow}>
      <Pressable
        testID={leadingAction.testID}
        accessibilityRole="button"
        accessibilityLabel={leadingAction.accessibilityLabel}
        accessibilityState={{ disabled: leadingDisabled }}
        disabled={leadingDisabled}
        onPress={leadingAction.onPress}
        style={({ pressed }) => [
          styles.action,
          styles.stackedAction,
          { backgroundColor: colors.raised, opacity: leadingDisabled ? 0.5 : pressed ? 0.65 : 1 },
        ]}
      >
        <LeadingIcon size={15} color={colors.blue} />
        <Text style={[styles.actionLabel, { color: colors.blue }]}>{leadingAction.label}</Text>
      </Pressable>
      {clearButton}
    </View>
  </View>
}

export function GoalFeedbackLine({ text, tone = 'status', testID }: {
  text: string
  tone?: 'status' | 'error'
  testID?: string
}) {
  const colors = usePalette()
  return <Text
    testID={testID}
    accessibilityRole={tone === 'error' ? 'alert' : undefined}
    accessibilityLiveRegion="polite"
    style={[styles.feedbackLine, { color: tone === 'error' ? colors.red : colors.muted }]}
  >{text}</Text>
}

export function GoalSheetModal({ visible, title, closeTestID, closeLabel, onClose, children }: {
  visible: boolean
  title: string
  closeTestID: string
  closeLabel: string
  onClose: () => void
  children: ReactNode
}) {
  const colors = usePalette()
  if (!visible) return null
  return <Modal visible animationType="slide" presentationStyle="fullScreen" onRequestClose={onClose}>
    <ModalSafeArea style={[styles.sheet, { backgroundColor: colors.background }]} edges={['top', 'bottom']}>
      <View style={[styles.sheetHeader, { borderBottomColor: colors.border }]}>
        <Goal size={21} color={colors.blue} />
        <Text style={[styles.sheetTitle, styles.grow, { color: colors.text }]}>{title}</Text>
        <SheetCloseButton testID={closeTestID} label={closeLabel} onPress={onClose} />
      </View>
      <ScrollView contentContainerStyle={styles.sheetContent} keyboardShouldPersistTaps="always">
        {children}
      </ScrollView>
    </ModalSafeArea>
  </Modal>
}

export function GoalProgressCard({ status, statusTone = 'blue', objective, metrics, testID }: {
  status: string
  statusTone?: 'blue' | 'orange' | 'green' | 'muted'
  objective: string
  metrics: readonly { label: string; value: string }[]
  testID?: string
}) {
  const colors = usePalette()
  const statusColor = statusTone === 'orange' ? colors.orange : statusTone === 'green' ? colors.green : statusTone === 'muted' ? colors.muted : colors.blue
  return <View testID={testID} style={[styles.progressCard, { backgroundColor: colors.surface, borderColor: colors.border }]}>
    <View style={styles.progressHeader}>
      <Text style={[styles.progressLabel, { color: colors.muted }]}>Current goal</Text>
      <Text style={[styles.progressStatus, { color: statusColor }]}>{status}</Text>
    </View>
    <Text selectable style={[styles.progressObjective, { color: colors.text }]}>{objective}</Text>
    {metrics.length ? <View style={styles.metricsRow}>
      {metrics.map(metric => <View key={metric.label} style={[styles.metricPill, { backgroundColor: colors.raised }]}>
        <Text style={[styles.metricLabel, { color: colors.muted }]}>{metric.label}</Text>
        <Text style={[styles.metricValue, { color: colors.text }]}>{metric.value}</Text>
      </View>)}
    </View> : null}
  </View>
}

export function GoalSheetAction({ testID, label, accessibilityLabel = label, icon: Icon, primary, danger, busy, disabled, onPress }: {
  testID: string
  label: string
  accessibilityLabel?: string
  icon: LucideIcon
  primary?: boolean
  danger?: boolean
  busy?: boolean
  disabled?: boolean
  onPress: () => void
}) {
  const colors = usePalette()
  const backgroundColor = primary ? colors.blue : colors.raised
  const foreground = primary ? colors.textOnAccent : danger ? colors.red : colors.blue
  return <Pressable
    testID={testID}
    accessibilityRole="button"
    accessibilityLabel={accessibilityLabel}
    accessibilityState={{ disabled: Boolean(disabled), busy: Boolean(busy) }}
    disabled={disabled}
    onPress={onPress}
    style={({ pressed }) => [
      styles.sheetAction,
      { backgroundColor, opacity: disabled ? 0.4 : pressed ? 0.65 : 1 },
    ]}
  >
    {busy ? <ActivityIndicator size="small" color={foreground} /> : <Icon size={15} color={foreground} />}
    <Text style={[styles.actionLabel, { color: foreground }]}>{label}</Text>
  </Pressable>
}

/** h:mm:ss, or mm:ss under an hour; null for an unknown duration. */
export function goalElapsed(durationMs: number): string | null {
  if (!Number.isFinite(durationMs)) return null
  const seconds = Math.max(0, Math.floor(durationMs / 1000))
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor(seconds % 3600 / 60)
  return `${hours ? `${hours}:` : ''}${String(minutes).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`
}

export const goalSheetStyles = StyleSheet.create({
  editor: { gap: 10 },
  description: { fontSize: 12.5, lineHeight: 18 },
  fieldLabel: { fontSize: 11.5, fontWeight: '700', marginBottom: 3 },
  textarea: { minHeight: 112, maxHeight: 200, textAlignVertical: 'top', borderWidth: StyleSheet.hairlineWidth, borderRadius: 8, padding: 10, fontSize: 14 },
  help: { fontSize: 11.5, lineHeight: 17 },
  actions: { flexDirection: 'row', flexWrap: 'wrap', gap: 8, marginTop: 4 },
})

const styles = StyleSheet.create({
  card: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 10, paddingHorizontal: 9, paddingVertical: 5, marginBottom: 7, flexDirection: 'row', alignItems: 'center', gap: 8 },
  stackedCard: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 10, paddingHorizontal: 9, paddingVertical: 6, marginBottom: 7, gap: 6 },
  summary: { flex: 1, minWidth: 0, minHeight: 44, flexDirection: 'row', alignItems: 'center', gap: 8 },
  grow: { flex: 1, minWidth: 0 },
  condition: { fontSize: 12, lineHeight: 17 },
  meta: { fontSize: 10.5, lineHeight: 15, fontVariant: ['tabular-nums'] },
  actionRow: { flexDirection: 'row', flexWrap: 'wrap', gap: 6 },
  action: { minHeight: 44, paddingHorizontal: 10, borderRadius: 7, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 5 },
  stackedAction: { flexGrow: 1, minWidth: 96 },
  actionLabel: { fontSize: 12, fontWeight: '700' },
  feedbackLine: { fontSize: 11.5, lineHeight: 16, paddingHorizontal: 4, marginBottom: 6 },
  sheet: { flex: 1 },
  sheetHeader: { minHeight: 64, paddingHorizontal: 14, flexDirection: 'row', alignItems: 'center', gap: 9, borderBottomWidth: StyleSheet.hairlineWidth },
  sheetTitle: { fontSize: 17, fontWeight: '800' },
  sheetContent: { padding: 14, paddingBottom: 40, width: '100%', maxWidth: 700, alignSelf: 'center' },
  progressCard: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 10, padding: 11, gap: 6 },
  progressHeader: { flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between', gap: 8 },
  progressLabel: { fontSize: 11.5, fontWeight: '700' },
  progressStatus: { fontSize: 12, fontWeight: '800' },
  progressObjective: { fontSize: 13.5, lineHeight: 19 },
  metricsRow: { flexDirection: 'row', flexWrap: 'wrap', gap: 6, marginTop: 2 },
  metricPill: { borderRadius: 7, paddingHorizontal: 8, paddingVertical: 5, gap: 1 },
  metricLabel: { fontSize: 10, fontWeight: '600' },
  metricValue: { fontSize: 12, fontWeight: '700', fontVariant: ['tabular-nums'] },
  sheetAction: { minHeight: 44, minWidth: 96, flexGrow: 1, paddingHorizontal: 12, borderRadius: 8, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 6 },
})
