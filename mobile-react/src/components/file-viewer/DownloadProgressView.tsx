import { useEffect, useRef } from 'react'
import { Animated, Easing, Platform, Pressable, StyleSheet, View } from 'react-native'
import { formatDownloadProgressMetrics, type DownloadProgress } from '../../lib/download-progress'
import { usePalette } from '../../theme'
import { Text } from '../AppText'
import { ActivityIndicator } from '../material/ActivityIndicator'

export interface DownloadProgressViewProps {
  label: string
  progress?: DownloadProgress | null
  onCancel?: () => void
  tone?: 'theme' | 'dark'
  testID?: string
  pointerEvents?: 'auto' | 'none' | 'box-none' | 'box-only'
}

export function DownloadProgressView({
  label,
  progress,
  onCancel,
  tone = 'theme',
  testID = 'download-progress-view',
  pointerEvents,
}: DownloadProgressViewProps) {
  const colors = usePalette()
  const activeLabel = progress?.label?.trim() || label
  // The Android reader may still be opening a local cache entry, with no network transfer.
  const awaitingBytes = Platform.OS === 'android' && !progress?.loadedBytes
  const metrics = progress && !awaitingBytes
    ? formatDownloadProgressMetrics(progress)
    : { fraction: null, percent: null, bytesLabel: '', speedLabel: '', summary: '' }
  const indeterminate = metrics.fraction == null
  const pulse = useRef(new Animated.Value(0)).current

  useEffect(() => {
    if (!indeterminate || typeof Animated.loop !== 'function') return
    pulse.setValue(0)
    const animation = Animated.loop(
      Animated.timing(pulse, {
        toValue: 1,
        duration: 1200,
        easing: Easing.bezier(0.4, 0, 0.2, 1),
        useNativeDriver: false,
      }),
    )
    animation.start()
    return () => animation.stop()
  }, [indeterminate, pulse])

  const fg = tone === 'dark' ? '#e5e7eb' : colors.text
  const muted = tone === 'dark' ? '#b7bbc2' : colors.muted
  const accent = colors.blue
  const trackBg = tone === 'dark' ? '#ffffff29' : colors.raised
  const summaryText = awaitingBytes ? '' : metrics.summary || 'Connecting…'

  const indeterminateLeft = typeof pulse.interpolate === 'function'
    ? pulse.interpolate({ inputRange: [0, 1], outputRange: ['-35%', '100%'] })
    : '0%'

  return <View testID={testID} pointerEvents={pointerEvents} style={styles.root}>
    <ActivityIndicator color={tone === 'dark' ? 'white' : accent} />
    <Text style={[styles.label, { color: fg }]} numberOfLines={2}>{activeLabel}</Text>
    <View
      testID="download-progress-bar"
      accessible
      accessibilityRole="progressbar"
      accessibilityLabel={activeLabel}
      accessibilityValue={metrics.percent == null ? undefined : { min: 0, max: 100, now: metrics.percent }}
      style={[styles.track, { backgroundColor: trackBg }]}
    >
      {metrics.fraction != null
        ? <View testID="download-progress-fill" style={[styles.fill, { backgroundColor: accent, width: `${Math.round(metrics.fraction * 100)}%` }]} />
        : <Animated.View testID="download-progress-indeterminate" style={[styles.indeterminateFill, { backgroundColor: accent, left: indeterminateLeft }]} />}
    </View>
    <Text testID="download-progress-metrics" style={[styles.metrics, { color: muted }]} numberOfLines={2}>
      {summaryText}
    </Text>
    {onCancel ? <Pressable
      accessibilityRole="button"
      accessibilityLabel="Cancel download"
      testID="download-progress-cancel"
      onPress={onCancel}
      style={({ pressed }) => [styles.cancel, { backgroundColor: trackBg, opacity: pressed ? 0.65 : 1 }]}
    >
      <Text style={[styles.cancelText, { color: accent }]}>Cancel</Text>
    </Pressable> : null}
  </View>
}

const styles = StyleSheet.create({
  root: { flex: 1, minHeight: 200, width: '100%', alignItems: 'center', justifyContent: 'center', padding: 24, gap: 10 },
  label: { maxWidth: 320, fontSize: 13, lineHeight: 18, fontWeight: '700', textAlign: 'center' },
  track: { width: '100%', maxWidth: 260, height: 5, borderRadius: 3, overflow: 'hidden', position: 'relative' },
  fill: { height: 5, borderRadius: 3 },
  indeterminateFill: { position: 'absolute', top: 0, bottom: 0, width: '35%', borderRadius: 3 },
  metrics: { maxWidth: 320, fontSize: 11, lineHeight: 16, fontVariant: ['tabular-nums'], textAlign: 'center' },
  cancel: { marginTop: 4, minWidth: 88, minHeight: 38, borderRadius: 8, paddingHorizontal: 14, alignItems: 'center', justifyContent: 'center' },
  cancelText: { fontSize: 12, fontWeight: '700' },
})
