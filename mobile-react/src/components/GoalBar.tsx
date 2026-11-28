import { Pressable, StyleSheet, View } from 'react-native'
import { Goal, Pencil, Trash2 } from 'lucide-react-native'
import { Alert } from '../lib/alert'
import { usePalette } from '../theme'
import { Text } from './AppText'

/** An active provider goal, as the desktop's summary bar shows it. Shared presentation; each provider owns its goal state and actions. */
export function GoalBar({ testID, label, text, metadata, busy, disabled, onEdit, onClear }: {
  testID: string
  label: string
  text: string
  metadata: string | null
  busy: boolean
  disabled: boolean
  onEdit: () => void
  onClear: () => void
}) {
  const colors = usePalette()
  const clearLabel = busy ? 'Clear & stop' : 'Clear'
  const confirmClear = () => {
    Alert.alert(busy ? 'Clear the goal and stop current work?' : `Clear ${label}?`, text, [
      { text: 'Cancel', style: 'cancel' },
      { text: busy ? 'Clear & stop' : 'Clear goal', style: 'destructive', onPress: onClear },
    ])
  }
  return <View testID={`${testID}-bar`} accessibilityLabel={label} style={[styles.card, { backgroundColor: colors.surface, borderColor: colors.blue }]}>
    {/* Saving an edited goal while the agent works stops the current turn first; the editor (Composer.openGoalCommand) says so. */}
    <Pressable testID={`${testID}-edit`} accessibilityRole="button" accessibilityLabel={`Edit ${label}`} disabled={disabled} onPress={onEdit} style={styles.summary}>
      <Goal size={18} color={colors.blue} />
      <View style={styles.grow}>
        <Text testID={`${testID}-condition`} style={[styles.condition, { color: colors.text }]} numberOfLines={2}>{text}</Text>
        {metadata ? <Text style={[styles.meta, { color: colors.muted }]}>{metadata}</Text> : null}
      </View>
      <Pencil size={16} color={colors.muted} />
    </Pressable>
    <Pressable
      testID={`${testID}-clear`}
      accessibilityRole="button"
      accessibilityLabel={busy ? 'Clear the goal and stop current work' : `Clear ${label}`}
      disabled={disabled}
      onPress={confirmClear}
      style={[styles.action, { backgroundColor: colors.raised, opacity: disabled ? 0.5 : 1 }]}
    ><Trash2 size={15} color={colors.red} /><Text style={[styles.actionLabel, { color: colors.red }]}>{clearLabel}</Text></Pressable>
  </View>
}

/** h:mm:ss, or mm:ss under an hour; null for an unknown duration. */
export function goalElapsed(durationMs: number): string | null {
  if (!Number.isFinite(durationMs)) return null
  const seconds = Math.max(0, Math.floor(durationMs / 1000))
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor(seconds % 3600 / 60)
  return `${hours ? `${hours}:` : ''}${String(minutes).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`
}

const styles = StyleSheet.create({
  card: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 10, paddingHorizontal: 9, paddingVertical: 5, marginBottom: 7, flexDirection: 'row', alignItems: 'center', gap: 8 },
  summary: { flex: 1, minWidth: 0, minHeight: 44, flexDirection: 'row', alignItems: 'center', gap: 8 },
  grow: { flex: 1, minWidth: 0 },
  condition: { fontSize: 12, lineHeight: 17 },
  meta: { fontSize: 10.5, lineHeight: 15, fontVariant: ['tabular-nums'] },
  action: { minHeight: 44, paddingHorizontal: 10, borderRadius: 7, flexDirection: 'row', alignItems: 'center', gap: 5 },
  actionLabel: { fontSize: 12, fontWeight: '700' },
})
