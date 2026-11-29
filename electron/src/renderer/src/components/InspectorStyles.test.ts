import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

const styles = readFileSync(
  resolve(process.cwd(), 'src/renderer/src/styles.css'),
  'utf8'
)

function declarations(selector: string): string {
  const start = styles.indexOf(`${selector} {`)
  expect(start).toBeGreaterThanOrEqual(0)
  const end = styles.indexOf('}', start)
  expect(end).toBeGreaterThan(start)
  return styles.slice(start, end)
}

describe('inspector media card styles', () => {
  it('wraps crowded media actions without overlapping file metadata', () => {
    const card = declarations('.inspector-media-grid article')
    const thumbnail = declarations('.inspector-thumb')
    const title = declarations('.inspector-media-grid article > strong')
    const actions = declarations('.inspector-media-grid article > div')
    const actionButton = declarations('.inspector-media-grid article > div button')

    expect(card).toMatch(/display:\s*flex;/)
    expect(card).toMatch(/flex-wrap:\s*wrap;/)
    expect(thumbnail).toMatch(/flex:\s*0 0 100%;/)
    expect(title).toMatch(/flex:\s*0 0 100%;/)
    expect(actions).toMatch(/max-width:\s*100%;/)
    expect(actions).toMatch(/flex-wrap:\s*wrap;/)
    expect(actions).toMatch(/justify-content:\s*flex-end;/)
    expect(actions).not.toMatch(/position:\s*absolute;/)
    expect(actionButton).toMatch(/flex:\s*0 0 20px;/)
  })

  it('gives subagent row grid a flexible trailing track so long details do not crush title or stretch kind', () => {
    const toggle = declarations('.subagent-row-toggle')
    const kind = declarations('.subagent-row-kind')
    const detail = declarations('.subagent-row-detail')

    expect(toggle).toMatch(/flex:\s*1 1 260px;/)
    expect(toggle).toMatch(/grid-template-columns:\s*12px minmax\(0,\s*max-content\) max-content max-content minmax\(0,\s*1fr\);/)
    expect(kind).toMatch(/max-width:\s*110px;/)
    expect(kind).toMatch(/text-overflow:\s*ellipsis;/)
    expect(detail).toMatch(/grid-column:\s*2 \/ -1;/)
  })

  it('preserves green and red subagent status colors in the light theme (C1)', () => {
    const baseLightPos = styles.indexOf(':root[data-theme="light"] .subagent-row-status {')
    const completedLightPos = styles.indexOf(':root[data-theme="light"] .subagent-row.completed .subagent-row-status {')
    const failedLightPos = styles.indexOf(':root[data-theme="light"] .subagent-row.failed .subagent-row-status {')

    expect(completedLightPos).toBeGreaterThan(baseLightPos)
    expect(failedLightPos).toBeGreaterThan(baseLightPos)
    expect(declarations(':root[data-theme="light"] .subagent-row.completed .subagent-row-status')).toMatch(/color:\s*var\(--green\);/)
    expect(declarations(':root[data-theme="light"] .subagent-row.failed .subagent-row-status')).toMatch(/color:\s*var\(--red\);/)
  })
})
