import assert from 'node:assert/strict'
import { test } from 'node:test'
import { act, create } from 'react-test-renderer'
import { BackendMark } from '../src/components/BackendMark'
import { StyleSheet } from './component-mocks/react-native'

for (const backend of ['claude', 'codex', 'cursor', 'gemini'] as const) {
  test(`the ${backend} mark is one image at the requested size, not a drawn icon`, async () => {
    let tree!: ReturnType<typeof create>
    await act(async () => { tree = create(<BackendMark backend={backend} size={14} />) })
    const mark = tree.toJSON()
    assert.ok(mark && !Array.isArray(mark))
    assert.equal(mark.type, 'Image')
    assert.equal(mark.children, null)
    assert.ok(mark.props.source)
    const style = StyleSheet.flatten(mark.props.style)
    assert.deepEqual([style?.width, style?.height], [14, 14])
    await act(async () => { tree.unmount() })
  })
}
