import { useMemo } from 'react'
import { FlatList, ScrollView, StyleSheet, View } from 'react-native'
import { usePalette } from '../../theme'
import { Text } from '../AppText'

// Keep fields as strings. In particular, duplicate headings and leading zeroes are data.
// Stop at a row boundary before a file full of delimiters can allocate millions of cells.
function csvPreview(source: string) {
  const rows: string[][] = []
  const widths: number[] = []
  let row: string[] = []
  let start = source.startsWith('\uFEFF') ? 1 : 0
  let quoted = false
  let cells = 0
  for (let i = start; i <= source.length; i++) {
    const c = source[i]
    if (c === '"') {
      if (i === start) quoted = true
      else if (quoted && source[i + 1] === '"') i++
      else if (quoted) quoted = false
      continue
    }
    if (quoted || (i < source.length && c !== ',' && c !== '\r' && c !== '\n')) continue
    if (i === source.length && i === start && !row.length) break
    if (row.length >= 128 || ++cells > 100_000 || i - start > 16_384) {
      return { rows, widths, notice: 'Table preview limited. Open Source for the full text.' }
    }
    const raw = source.slice(start, i)
    const value = raw.startsWith('"') && raw.endsWith('"') ? raw.slice(1, -1).replace(/""/g, '"') : raw
    widths[row.length] = Math.max(widths[row.length] ?? 84, Math.min(300, 24 + 8 * value.length))
    row.push(value)
    if (c !== ',') {
      rows.push(row)
      row = []
      if (c === '\r' && source[i + 1] === '\n') i++
    }
    start = i + 1
  }
  return { rows, widths, notice: quoted ? 'Unclosed CSV quote. Check Source for the remaining text.' : null }
}

export function CsvTable({ source }: { source: string }) {
  const colors = usePalette()
  const { rows, widths, notice } = useMemo(() => csvPreview(source), [source])
  const renderRow = (fields: string[], index: number) => (
    <View style={[styles.row, { borderColor: colors.border, backgroundColor: index === 0 ? colors.raised : index % 2 ? colors.surface : colors.background }]}>
      {widths.map((width, column) => (
        <Text key={column} selectable accessibilityRole={index === 0 ? 'header' : undefined}
          style={[styles.cell, { width, borderColor: colors.border, color: index === 0 ? colors.blue : colors.text }, index === 0 && styles.heading]}>
          {fields[column] ?? ''}
        </Text>
      ))}
    </View>
  )
  return <View style={styles.fill}>
    {notice || !rows.length ? <Text style={[styles.notice, { color: colors.muted }]}>{notice ?? 'Empty CSV file'}</Text> : null}
    {rows.length > 0 && <ScrollView testID="file-viewer-csv" horizontal style={styles.fill} contentContainerStyle={styles.content}>
      <View style={{ width: widths.reduce((sum, width) => sum + width, 0), flexGrow: 1 }}>
        {renderRow(rows[0], 0)}
        <FlatList data={rows.slice(1)} keyExtractor={(_, index) => String(index)}
          renderItem={({ item, index }) => renderRow(item, index + 1)} />
      </View>
    </ScrollView>}
  </View>
}

const styles = StyleSheet.create({
  fill: { flex: 1, minHeight: 0 },
  content: { flexGrow: 1 },
  row: { flexDirection: 'row', borderBottomWidth: StyleSheet.hairlineWidth },
  cell: { flexGrow: 1, flexShrink: 0, paddingHorizontal: 10, paddingVertical: 9, fontSize: 13, lineHeight: 18, borderRightWidth: StyleSheet.hairlineWidth },
  heading: { fontWeight: '700' },
  notice: { padding: 12, fontSize: 12 },
})
