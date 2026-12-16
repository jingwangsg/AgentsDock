import { useState } from 'react'
import { Pressable, StyleSheet, View } from 'react-native'
import { ChevronDown, ChevronRight, FilePen, Globe, MessageSquare, Terminal, Wrench } from 'lucide-react-native'
import type { SideChatStep } from '../lib/side-chat'
import { fonts } from '../lib/typography'
import { usePalette } from '../theme'
import { Text } from './AppText'
import { CopyTextButton } from './CopyTextButton'
import { ActivityIndicator } from './material/ActivityIndicator'

const STEP_ICONS = { command: Terminal, file_change: FilePen, tool: Wrench, web_search: Globe, message: MessageSquare }

/** The full side chat lists live steps. Canvas has room for one current action above the reply box. */
export function SideChatSteps({ steps, live, compact = false }: { steps: SideChatStep[]; live: boolean; compact?: boolean }) {
  const colors = usePalette()
  const [open, setOpen] = useState(false)
  const [outputs, setOutputs] = useState<string[]>([])
  const latest = live && compact ? steps.filter(step => step.status === 'running').at(-1) ?? steps.at(-1) : undefined
  let label = latest?.title.split('\n', 1)[0] ?? ''
  // A tool's path can contain spaces. A command can name several paths with arguments between them.
  if (latest?.kind === 'tool' || latest?.kind === 'file_change') label = label.replace(/(^|\s)(?:[a-z]:)?[/\\].*[/\\]/i, '$1')
  if (latest?.kind === 'command') label = label.replace(/(^|\s)(?:[a-z]:)?[/\\]\S*[/\\]/gi, '$1')
  const Arrow = open ? ChevronDown : ChevronRight
  return <View style={styles.steps}>
    {compact || !live ? <Pressable accessibilityRole="button" accessibilityState={{ expanded: open }}
      testID={compact ? 'canvas-comment-steps' : undefined} onPress={() => setOpen(!open)} hitSlop={4}
      style={[styles.row, compact && styles.toggle]}>
      {compact ? <Arrow size={14} color={colors.blue} /> : null}
      <Text style={[styles.status, { color: colors.blue }]}>Steps ({steps.length})</Text>
      {latest ? <>
        <ActivityIndicator size="small" color={colors.blue} />
        <Text style={[styles.title, { color: colors.text }]} numberOfLines={1} accessibilityLiveRegion="polite">{label}</Text>
      </> : null}
    </Pressable> : null}
    {(open || (live && !compact)) && steps.map(step => {
      const Icon = STEP_ICONS[step.kind] ?? Wrench
      const color = step.status === 'failed' ? colors.red : colors.muted
      const expanded = outputs.includes(step.id)
      const OutputArrow = expanded ? ChevronDown : ChevronRight
      const row = <>
        {live && step.status === 'running' ? <ActivityIndicator size="small" color={colors.muted} /> : <Icon size={13} color={color} />}
        <Text selectable={!compact || !step.output} style={[styles.title, { color }, step.kind !== 'message' && styles.mono]}
          numberOfLines={compact ? undefined : 3}>{step.title}</Text>
      </>
      return <View key={step.id} style={styles.steps} accessibilityLabel={step.status === 'failed' ? `${step.title}, failed` : undefined}>
        {compact && step.output ? <Pressable testID={`canvas-comment-output-${step.id}`} accessibilityRole="button"
          accessibilityState={{ expanded }} style={[styles.row, styles.toggle]}
          onPress={() => setOutputs(ids => expanded ? ids.filter(id => id !== step.id) : [...ids, step.id])}>
          {row}<OutputArrow size={14} color={colors.blue} />
        </Pressable> : <View style={styles.row}>{row}</View>}
        {step.output && (compact ? expanded : !live) ? <View style={[styles.outputWrap, { backgroundColor: colors.raised }]}>
          <Text selectable style={[styles.output, styles.mono, { color: colors.muted }]} numberOfLines={compact ? undefined : 8}>{step.output}</Text>
          <CopyTextButton text={step.output} label="Copy step output" testID={`side-chat-copy-step-${step.id}`} touchSize={26} />
        </View> : null}
      </View>
    })}
  </View>
}

const styles = StyleSheet.create({
  steps: { gap: 4 },
  row: { flexDirection: 'row', alignItems: 'center', gap: 8 },
  toggle: { minHeight: 32 },
  status: { fontSize: 12.5, lineHeight: 18 },
  title: { flex: 1, minWidth: 0, fontSize: 12, lineHeight: 17 },
  outputWrap: { marginLeft: 21, paddingLeft: 8, paddingRight: 2, paddingVertical: 4, borderRadius: 6, flexDirection: 'row', alignItems: 'flex-start', gap: 4 },
  output: { flex: 1, minWidth: 0, fontSize: 11, lineHeight: 15 },
  mono: { fontFamily: fonts.mono },
})
