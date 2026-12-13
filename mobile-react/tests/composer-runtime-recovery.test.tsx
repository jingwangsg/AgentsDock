import assert from 'node:assert/strict'
import test from 'node:test'
import { createElement } from 'react'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { ComposerRuntimeSheet } from '../src/components/ComposerRuntimeSheet'

test('an empty catalog can be retried in the open sheet and the returned model can be selected', async () => {
  let calls = 0
  let release!: () => void
  let picked: string | undefined
  const props = {
    section: 'model' as const, models: [], efforts: [], model: 'old-model', effort: 'low',
    onPickModel: (value: string) => { picked = value }, onPickEffort: () => {}, onClose: () => {},
    onReload: (force: boolean) => {
      assert.equal(force, calls > 0)
      calls++
      return new Promise<void>(resolve => { release = resolve })
    },
  }
  let tree!: ReactTestRenderer
  const byId = (id: string) => tree.root.findAll(node => typeof node.type === 'string' && node.props.testID === id)
  await act(async () => { tree = create(createElement(ComposerRuntimeSheet, props)) })
  try {
    assert.equal(calls, 1)
    assert.equal(byId('composer-runtime-model-default').length, 0)
    assert.equal(byId('composer-runtime-retry').length, 0)
    await act(async () => release())
    await act(async () => byId('composer-runtime-retry')[0].props.onPress())
    assert.equal(calls, 2)
    await act(async () => {
      tree.update(createElement(ComposerRuntimeSheet, { ...props, models: [{ value: 'codex-model', label: 'Codex model' }] }))
      release()
    })
    await act(async () => byId('composer-runtime-model-codex-model')[0].props.onPress())
    assert.equal(picked, 'codex-model')
    assert.equal(calls, 2)
  } finally { await act(async () => tree.unmount()) }
})

test('saved models stay selectable during a pending live read and give way to the server response', async () => {
  let picked: string | undefined
  let release!: () => void
  const props = {
    section: 'model' as const, models: [{ label: 'Saved', value: 'saved' }], cached: true, efforts: [],
    model: null, effort: null, onPickModel: (value: string) => { picked = value },
    onPickEffort: () => {}, onClose: () => {},
    onReload: () => new Promise<void>(resolve => { release = resolve }),
  }
  let tree!: ReactTestRenderer
  const rows = (id: string) => tree.root.findAll(node => typeof node.type === 'string' && node.props.testID === 'composer-runtime-model-' + id)
  await act(async () => { tree = create(createElement(ComposerRuntimeSheet, props)) })
  try {
    await act(async () => rows('saved')[0].props.onPress())
    assert.equal(picked, 'saved')
    await act(async () => {
      tree.update(createElement(ComposerRuntimeSheet, { ...props, cached: false, models: [{ label: 'Live', value: 'live' }] }))
      release()
    })
    assert.equal(rows('saved').length, 0)
    assert.equal(rows('live').length, 1)
  } finally { await act(async () => tree.unmount()) }
})
