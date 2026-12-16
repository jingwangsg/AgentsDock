import assert from 'node:assert/strict'
import { test, type TestContext } from 'node:test'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { CanvasSheet } from '../src/components/CanvasSheet'
import type { CanvasCommentReply, CanvasCommentThread, Health, Session } from '../src/types'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import { injectedScripts } from './component-mocks/browser-tab'
import { setMockDocumentPickerResult, setMockImagePickerResult } from './component-mocks/native-wrappers'
import { Alert, AppState, Keyboard } from './component-mocks/react-native'

const anchor = { canvas_id: null, tag: 'h2', text: 'Measurements', html: '' }
const created = '2026-12-16T00:00:00Z'
const reading = { id: 'tool', kind: 'tool', title: 'Read /a folder/with spaces/report/input.txt', status: 'running' } as const
const earlier = { id: 'msg', kind: 'message', title: 'Checking values', status: 'completed' } as const
const finished = { ...reading, status: 'completed', output: 'Verified output' } as const

function thread(reply: CanvasCommentReply, mode: 'ask' | 'edit' = 'ask'): CanvasCommentThread {
  return {
    id: 'one', anchor, status: 'open', created_at: created, updated_at: created,
    messages: [{ id: 'm1', mode, body: 'Question', revision: 1, created_at: created, turn: null, reply }],
  }
}

async function open(t: TestContext, initial: CanvasCommentThread[], client: Parameters<typeof setTestClient>[0] = {}, options = true) {
  resetComponentStore({
    selectedSessionId: 'chat', canvasCommentNotices: {}, syncStatus: 'live',
    sessions: [{ id: 'chat', backend: 'codex', model: 'normal', effort: 'high' } as Session],
    runtime: { backends: { codex: { models: [
      { value: 'normal', label: 'Normal' }, { value: 'fast', label: 'Fast', efforts: [{ value: 'low', label: 'Low' }] },
      { value: 'locked', label: 'Locked', locked: true, locked_reason: 'Not available' },
    ], efforts: [] } } },
    health: { capabilities: { canvas_v1: { comments: true, comment_options: options } } } as Health,
  })
  let threads = initial
  let lists = 0
  const canvas = { name: 'sample', path: 'sample.canvas.tsx', revision: 1, size: 42, updated_at: created }
  setTestClient({
    listCanvases: async () => { lists++; return { canvases: [canvas] } },
    getCanvas: async () => ({ ...canvas, javascript: 'sample', runtime_version: 'test', diagnostics: null, state: {} }),
    canvasRuntimeAsset: async asset => asset === 'shell.html' ? '<!--CANVAS_SCRIPTS-->' : '',
    listCanvasComments: async () => ({ threads }), ...client,
  })
  let view: ReactTestRenderer
  const scrolls: unknown[] = []
  t.after(() => act(() => view.unmount()))
  await act(async () => {
    view = create(<CanvasSheet name="sample" sessionId="chat" onClose={() => {}} />, {
      createNodeMock: node => node.props.testID === 'canvas-comments' ? { scrollTo: (params: unknown) => scrolls.push(params) } : null,
    })
  })
  const host = (testID: string) => view.root.find(node => typeof node.type === 'string' && node.props.testID === testID)
  const press = (id: string) => act(async () => { host(id).props.onPress() })
  const page = (message: object) => act(() => host('canvas-webview').props.onMessage({ nativeEvent: {
    data: JSON.stringify({ source: 'agentsdock-canvas', message }),
  } }))
  let notice = 0
  if (threads.length) page({ kind: 'comment-open', id: 'one' })
  return {
    view, host, press, page, scrolls, lists: () => lists,
    text: () => view.root.findAllByType('Text').map(node => node.children.join('')).join('\n'),
    change: (id: string, value: string) => act(() => host(id).props.onChangeText(value)),
    update: (next: CanvasCommentThread[]) => act(async () => {
      threads = next
      useAppStore.setState({ canvasCommentNotices: { chat: ++notice } })
    }),
  }
}

test('Ask shows the current action even on a detached heading; a push preserves the draft, reading position and open output', async t => {
  const ui = await open(t, [thread({ status: 'running', steps: [earlier, reading] })])
  ui.page({ kind: 'comment-anchors', located: [] })
  assert.match(ui.text(), /Not in this revision/)
  assert.match(ui.text(), /Steps \(2\)/)
  assert.match(ui.text(), /Read input.txt/)
  assert.doesNotMatch(ui.text(), /Checking values|<h2>/)
  assert.match(ui.text(), /H2\nMeasurements/)
  const layout = (y: number, height: number) => ({ nativeEvent: { layout: { y, height } } })
  act(() => ui.host('canvas-comments').props.onLayout(layout(0, 300)))
  act(() => ui.host('canvas-comment-thread-1').props.onLayout(layout(60, 500)))
  ui.scrolls.length = 0
  const scripts = injectedScripts.length
  act(() => ui.host('canvas-comments').props.onTouchStart())
  await ui.press('canvas-comment-steps')
  assert.match(ui.text(), /Checking values/)
  assert.ok(ui.text().includes(reading.title))
  ui.change('canvas-comment-reply-input', 'My draft')
  const next = { ...reading, id: 'next', title: 'Check totals' }
  await ui.update([thread({ status: 'running', steps: [earlier, finished, next] })])
  assert.match(ui.text(), /Check totals/)
  assert.doesNotMatch(ui.text(), /Verified output/)
  await ui.press('canvas-comment-output-tool')
  assert.match(ui.text(), /Verified output/)
  await ui.update([thread({ status: 'done', steps: [earlier, finished, { ...next, status: 'completed' }], text: 'Answer' })])
  act(() => ui.host('canvas-comment-thread-1').props.onLayout(layout(60, 720)))
  assert.match(ui.text(), /Verified output/)
  assert.equal(ui.view.root.findByType('MarkdownContent').props.value, 'Answer')
  assert.equal(ui.view.root.findAllByType('ActivityIndicator').length, 0)
  await ui.press('canvas-comment-steps')
  assert.doesNotMatch(ui.text(), /Verified output|Check totals/)
  assert.equal(ui.host('canvas-comment-reply-input').props.value, 'My draft')
  assert.deepEqual(ui.scrolls, [])
  assert.equal(injectedScripts.length, scripts, 'activity does not reset the pins')
  assert.equal(ui.lists(), 1, 'Ask steps do not recheck the entire canvas')
})

test('a long executable path does not hide the command in the live summary', async t => {
  const title = '/opt/tools/release/server canvas check /work/reports/sample.canvas.tsx'
  const ui = await open(t, [thread({ status: 'running', steps: [{ ...reading, kind: 'command', title }] })])
  assert.match(ui.text(), /server canvas check sample\.canvas\.tsx/)
  assert.doesNotMatch(ui.text(), /\/opt\//)
  await ui.press('canvas-comment-steps')
  assert.ok(ui.text().includes(title))
})

test('the final answer appears above the fixed input when still following a long thread', async t => {
  const ui = await open(t, [thread({ status: 'running', steps: [reading] })])
  const layout = (height: number) => ({ nativeEvent: { layout: { height, y: 10 } } })
  act(() => ui.host('canvas-comments').props.onLayout(layout(200)))
  act(() => ui.host('canvas-comment-thread-1').props.onLayout(layout(400)))
  await ui.update([thread({ status: 'running', steps: [reading, earlier] })])
  act(() => ui.host('canvas-comment-thread-1').props.onLayout(layout(404)))
  assert.equal(ui.scrolls.length, 1, 'no scroll for an intermediate step')
  await ui.update([thread({ status: 'done', steps: [finished], text: 'Finished' })])
  // The panel can grow to its maximum height before Android delivers the answer's layout.
  act(() => ui.host('canvas-comments').props.onLayout(layout(220)))
  act(() => ui.host('canvas-comment-thread-1').props.onLayout(layout(450)))
  assert.deepEqual(ui.scrolls.at(-1), { y: 248, animated: true })
  act(() => ui.host('canvas-comment-thread-1').props.onLayout(layout(640)))
  assert.equal(ui.scrolls.length, 2, 'no scroll for expanding output after completion')
})

test('typing a follow-up does not rerender the report or previous answers', async t => {
  const ui = await open(t, [thread({ status: 'done', text: 'Report notes' })])
  const report = ui.host('canvas-webview').props
  const answer = ui.view.root.findByType('MarkdownContent').props
  for (const text of ['A', 'Ask', 'Ask again']) ui.change('canvas-comment-reply-input', text)
  assert.equal(ui.host('canvas-comment-reply-input').props.value, 'Ask again')
  assert.equal(ui.view.root.findByType('MarkdownContent').props, answer)
  assert.equal(ui.host('canvas-webview').props, report)
})

test('Edit counts elapsed time without steps, then retains interrupted activity and checks the revision once', async t => {
  t.mock.timers.enable({ apis: ['Date', 'setInterval'], now: Date.parse(created) + 5_000 })
  const ui = await open(t, [thread({ status: 'running' }, 'edit')], {}, false)
  assert.match(ui.text(), /Working for 5s/)
  act(() => t.mock.timers.tick(2_000))
  assert.match(ui.text(), /Working for 7s/)
  act(() => AppState.__emitAppState('background'))
  act(() => t.mock.timers.tick(3_000))
  assert.match(ui.text(), /Working for 7s/)
  act(() => AppState.__emitAppState('active'))
  assert.match(ui.text(), /Working for 10s/)
  await ui.update([thread({ status: 'running', steps: [reading] }, 'edit')])
  assert.doesNotMatch(ui.text(), /Working for/)
  assert.equal(ui.lists(), 1)
  const stopped = thread({ status: 'stopped', steps: [reading], text: 'Timed out' }, 'edit')
  await ui.update([stopped])
  await ui.update([stopped])
  assert.equal(ui.lists(), 2)
  assert.match(ui.text(), /Stopped/)
  await ui.press('canvas-comment-steps')
  assert.ok(ui.text().includes(reading.title))
  assert.equal(ui.view.root.findAllByType('ActivityIndicator').length, 0)
  assert.equal(ui.view.root.findAllByProps({ testID: 'canvas-comment-model' }).length, 0)
  assert.equal(ui.view.root.findAllByProps({ testID: 'canvas-comment-attach' }).length, 0)
})

test('a delayed Ask acknowledgement cannot duplicate a thread or replace the pushed answer', async t => {
  let ack!: (response: { thread: CanvasCommentThread }) => void
  const ui = await open(t, [], { createCanvasComment: () => new Promise(resolve => { ack = resolve }) })
  ui.page({ kind: 'selection', elements: [{ ...anchor, id: null }], complete: true })
  ui.change('canvas-comment-input', 'Question')
  await ui.press('canvas-comment-ask')
  await ui.update([thread({ status: 'done', text: 'Already done' })])
  await act(async () => ack({ thread: thread({ status: 'running' }) }))
  assert.equal(ui.view.root.findAllByType('MarkdownContent').length, 1)
  assert.equal(ui.view.root.findByType('MarkdownContent').props.value, 'Already done')
  assert.equal(ui.host('canvas-comments-toggle').props.accessibilityLabel, 'Comments, 1 open')
})

test('new Ask and follow-up Edit share chat model choices, upload to this session, and leave the main composer alone', async t => {
  const calls: unknown[] = []
  const createdThread = thread({ status: 'done', text: 'Result' })
  const ui = await open(t, [], {
    upload: async (session, file) => {
      assert.equal(session, 'chat')
      return { id: `uploaded-${file.name}`, filename: file.name, size: 4 }
    },
    createCanvasComment: async (session, name, selected, input) => {
      calls.push({ session, name, selected, input })
      return { thread: { ...createdThread, messages: [{ ...createdThread.messages[0], ...input,
        files: [{ id: 'uploaded-notes.txt', filename: 'notes.txt' }] }] } }
    },
    replyCanvasComment: async (session, name, id, input) => {
      calls.push({ session, name, id, input })
      return { thread: createdThread }
    },
  })
  ui.page({ kind: 'selection', elements: [{ ...anchor, id: null }], complete: true })
  assert.doesNotMatch(ui.text(), /<h2>/)
  await ui.press('canvas-comment-model')
  assert.equal(ui.host('composer-runtime-model-normal').props.accessibilityState.selected, true)
  assert.equal(ui.host('composer-runtime-model-locked').props.disabled, true)
  await ui.press('composer-runtime-model-fast')
  ui.change('canvas-comment-input', 'Read these')
  setMockDocumentPickerResult({ canceled: false, assets: [{ uri: 'file:///notes.txt', name: 'notes.txt' }] })
  const dismiss = t.mock.method(Keyboard, 'dismiss')
  await ui.press('canvas-comment-attach')
  assert.equal(dismiss.mock.callCount(), 1, 'release keyboard space before Android opens the picker')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(item => item.text === 'Files')!.onPress!() })
  assert.match(ui.text(), /notes.txt/)
  ui.page({ kind: 'selection', elements: [{ ...anchor, id: null, text: 'Other heading' }], complete: true })
  assert.equal(ui.host('canvas-comment-input').props.value, '')
  assert.match(ui.host('canvas-comment-model').props.accessibilityLabel, /Normal/)
  assert.doesNotMatch(ui.text(), /notes.txt/)
  ui.page({ kind: 'selection', elements: [{ ...anchor, id: null }], complete: true })
  assert.equal(ui.host('canvas-comment-input').props.value, 'Read these')
  assert.match(ui.host('canvas-comment-model').props.accessibilityLabel, /Fast/)
  assert.match(ui.text(), /notes.txt/)
  await ui.press('canvas-comment-ask')
  assert.match(ui.text(), /notes.txt/)
  assert.match(ui.text(), /Fast/)
  await ui.press('canvas-comment-model')
  await ui.press('composer-runtime-model-default')
  setMockImagePickerResult({ canceled: false, assets: [{ uri: 'file:///plot.png', fileName: 'plot.png', mimeType: 'image/png' }] })
  await ui.press('canvas-comment-attach')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(item => item.text === 'Photo Library')!.onPress!() })
  assert.equal(ui.host('canvas-comment-edit').props.disabled, false)
  await ui.press('canvas-comment-edit')
  const common = { revision: 1, side_chat: true, client_capabilities: [] }
  assert.deepEqual(calls, [
    { session: 'chat', name: 'sample', selected: anchor, input: { ...common, mode: 'ask', body: 'Read these', model: 'fast', effort: 'low', file_ids: ['uploaded-notes.txt'] } },
    { session: 'chat', name: 'sample', id: 'one', input: { ...common, mode: 'edit', body: '', model: null, effort: 'high', file_ids: ['uploaded-plot.png'] } },
  ])
  assert.equal(useAppStore.getState().sessions[0].model, 'normal')
  assert.deepEqual(useAppStore.getState().uploads, {})
})

test('Ask and follow-up Edit keep the original custom Codex catalog across a server endpoint reset', async t => {
  const calls: unknown[] = []
  const result = thread({ status: 'done' })
  const ui = await open(t, [], {
    createCanvasComment: async (_session, _name, _anchor, input) => {
      calls.push(input)
      return { thread: { ...result, messages: [{ ...result.messages[0], ...input }] } }
    },
    replyCanvasComment: async (_session, _name, _thread, input) => {
      calls.push(input)
      return { thread: { ...result, messages: [...result.messages, { ...result.messages[0], ...input, id: 'm2' }] } }
    },
  })
  const provider = {
    available: true, configured: true, model: 'own',
    models: [{ value: 'own', label: 'Original' }, { value: 'fast', label: 'Private fast' }, { value: 'bad', label: 'Unsupported' }],
    model_efforts: { own: [], fast: [{ value: 'medium', label: 'Medium' }] },
    model_capabilities: { bad: { compatibility: 'unsupported' as const } },
  }
  const session: Session = { id: 'chat', title: 'Chat', backend: 'codex', model: 'fast', effort: 'high', codex_provider: 'custom', codex_provider_catalog: provider }
  const { health, runtime } = useAppStore.getState()
  const capabilities = { ...health!.capabilities, codex_provider_v1: { per_chat: true, per_chat_models: true } }
  act(() => useAppStore.setState({ sessions: [session], health: { ...health!, capabilities } }))
  ui.page({ kind: 'selection', elements: [{ ...anchor, id: null }], complete: true })
  assert.match(ui.host('canvas-comment-model').props.accessibilityLabel, /Private fast/)
  await ui.press('canvas-comment-model')
  assert.equal(ui.view.root.findAllByProps({ testID: 'composer-runtime-model-normal' }).length, 0)
  assert.equal(ui.host('composer-runtime-model-bad').props.disabled, true)
  await ui.press('composer-runtime-model-default')
  ui.change('canvas-comment-input', 'Question')
  await ui.press('canvas-comment-ask')
  act(() => useAppStore.setState({ runtime: null, cachedModelChoices: runtime, sessions: [{ ...session, model: 'own' }] }))
  await ui.press('canvas-comment-model')
  assert.equal(ui.host('composer-runtime-model-own').props.accessibilityState.selected, true)
  await ui.press('composer-runtime-model-fast')
  ui.change('canvas-comment-reply-input', 'Change')
  await ui.press('canvas-comment-edit')
  assert.match(ui.text(), /Private fast/)
  ui.change('canvas-comment-reply-input', 'Again')
  await ui.press('canvas-comment-ask')
  const common = { revision: 1, side_chat: true, client_capabilities: [] }
  assert.deepEqual(calls, [
    { ...common, mode: 'ask', body: 'Question', model: null, effort: null },
    { ...common, mode: 'edit', body: 'Change', model: 'fast', effort: 'medium' },
    { ...common, mode: 'ask', body: 'Again', effort: null },
  ])
})

test('a missing custom Codex API, missing catalog or unsupported inherited model blocks both Canvas actions', async t => {
  const ui = await open(t, [thread({ status: 'done' })])
  const { health, sessions } = useAppStore.getState()
  const provider = { available: true, configured: true, model: 'fast' }
  const session: Session = { ...sessions[0], model: null, codex_provider: 'custom', codex_provider_catalog: provider }
  const api = { available: true, per_chat: true, per_chat_models: true }
  ui.change('canvas-comment-reply-input', 'Question')
  for (const [capability, catalog] of [
    [undefined, provider], [{ ...api, available: false }, provider], [api, undefined], [api, { ...provider, available: false }],
    [api, { ...provider, model_capabilities: { fast: { compatibility: 'unsupported' } } }],
  ] as const) {
    act(() => useAppStore.setState({
      health: { ...health!, capabilities: { ...health!.capabilities, codex_provider_v1: capability } },
      sessions: [{ ...session, codex_provider_catalog: catalog }],
    }))
    assert.equal(ui.host('canvas-comment-ask').props.disabled, true)
    assert.equal(ui.host('canvas-comment-edit').props.disabled, true)
    assert.match(ui.text(), /Codex/)
  }
  await ui.press('canvas-comment-model')
  assert.equal(ui.host('composer-runtime-model-default').props.disabled, true)
})

test('a custom model locked while an attachment uploads blocks the POST and retains the draft', async t => {
  let finish!: (file: { id: string; filename: string; size: number }) => void
  let sent = 0
  const initial = thread({ status: 'done' })
  const ui = await open(t, [initial], {
    upload: () => new Promise(resolve => { finish = resolve }),
    replyCanvasComment: async () => { sent++; return { thread: initial } },
  })
  const { health, sessions } = useAppStore.getState()
  const provider = { configured: true, available: true, model: 'normal' }
  const session: Session = { ...sessions[0], codex_provider: 'custom', codex_provider_catalog: provider }
  act(() => useAppStore.setState({
    sessions: [session],
    health: { ...health!, capabilities: { ...health!.capabilities, codex_provider_v1: { per_chat: true, per_chat_models: true } } },
  }))
  ui.change('canvas-comment-reply-input', 'Keep this')
  setMockDocumentPickerResult({ canceled: false, assets: [{ uri: 'file:///notes.txt', name: 'notes.txt' }] })
  await ui.press('canvas-comment-attach')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(item => item.text === 'Files')!.onPress!() })
  await ui.press('canvas-comment-edit')
  act(() => useAppStore.setState({ sessions: [{ ...session, codex_provider_catalog: {
    ...provider, model_capabilities: { normal: { compatibility: 'unsupported' } },
  } }] }))
  await act(async () => finish({ id: 'notes', filename: 'notes.txt', size: 1 }))
  assert.equal(sent, 0)
  assert.match(ui.text(), /compatibility check/)
  assert.equal(ui.host('canvas-comment-reply-input').props.value, 'Keep this')
  assert.match(ui.text(), /notes.txt/)
})

for (const backend of ['opencode', 'gemini'] as const) {
  test(`an existing ${backend} Canvas chat offers that backend’s models and applies only supported effort on Edit`, async t => {
    const submitted: unknown[] = []
    const initial = thread({ status: 'done' })
    const ui = await open(t, [initial], { replyCanvasComment: async (_session, _name, _id, input) => { submitted.push(input); return { thread: initial } } })
    const { health, sessions, runtime } = useAppStore.getState()
    const models = [{ value: 'vendor/a', label: 'Model A' }, { value: 'vendor/b', label: 'Model B' }, { value: 'locked', label: 'Locked', locked: true }]
    const levels = [{ value: 'high', label: 'High' }]
    const catalog = { available: true, models, efforts: [], model_efforts: { 'vendor/a': levels, 'vendor/b': levels } }
    act(() => useAppStore.setState({
      sessions: [{ ...sessions[0], backend, model: 'vendor/a' } as Session],
      health: { ...health!, capabilities: { ...health!.capabilities, [`${backend}_backend`]: { available: true, version: 1 } } },
      runtime: { backends: { ...runtime!.backends, [backend]: catalog } },
    }))
    ui.change('canvas-comment-reply-input', 'Check')
    await ui.press('canvas-comment-ask')
    await ui.press('canvas-comment-model')
    assert.equal(ui.host('composer-runtime-model-vendor/a').props.accessibilityState.selected, true)
    assert.equal(ui.host('composer-runtime-model-locked').props.disabled, true)
    assert.equal(ui.view.root.findAllByProps({ testID: 'composer-runtime-model-normal' }).length, 0)
    await ui.press('composer-runtime-model-vendor/b')
    ui.change('canvas-comment-reply-input', 'Update')
    await ui.press('canvas-comment-edit')
    const common = { revision: 1, side_chat: true, client_capabilities: [] }
    assert.deepEqual(submitted, [
      { ...common, mode: 'ask', body: 'Check', ...(backend === 'opencode' ? { effort: null } : {}) },
      { ...common, mode: 'edit', body: 'Update', model: 'vendor/b', effort: backend === 'gemini' ? 'high' : null },
    ])
  })
}

test('a failed attachment is retried alone, a failed submit keeps the uploaded draft, and a second thread starts clean', async t => {
  const first = thread({ status: 'done', text: 'One' })
  const second = { ...thread({ status: 'done', text: 'Two' }), id: 'two' }
  const uploads: string[] = []
  const posts: string[][] = []
  const ui = await open(t, [first, second], {
    upload: async (_, file) => {
      uploads.push(file.name)
      if (uploads.length === 2) throw new Error('Connection reset')
      return { id: `id-${file.name}`, filename: file.name, size: 1 }
    },
    replyCanvasComment: async (_session, _name, threadId, input) => {
      assert.equal(threadId, 'one')
      posts.push(input.file_ids!)
      if (posts.length === 1) throw new Error('Please retry')
      return { thread: first }
    },
  })
  ui.change('canvas-comment-reply-input', 'Check both files')
  await ui.press('canvas-comment-model')
  await ui.press('composer-runtime-model-fast')
  setMockDocumentPickerResult({ canceled: false, assets: ['a', 'b'].map(name => ({ uri: `file:///${name}`, name })) })
  await ui.press('canvas-comment-attach')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(item => item.text === 'Files')!.onPress!() })
  await ui.press('canvas-comment-ask')
  assert.match(ui.text(), /Could not upload b/)
  assert.equal(posts.length, 0)
  ui.page({ kind: 'comment-open', id: 'two' })
  assert.equal(ui.host('canvas-comment-reply-input').props.value, '')
  assert.match(ui.host('canvas-comment-model').props.accessibilityLabel, /Normal/)
  assert.equal(ui.host('canvas-comment-ask').props.disabled, true)
  ui.page({ kind: 'comment-open', id: 'one' })
  assert.match(ui.host('canvas-comment-model').props.accessibilityLabel, /Fast/)
  await ui.press('canvas-comment-ask')
  assert.match(ui.text(), /Please retry/)
  assert.equal(ui.host('canvas-comment-reply-input').props.value, 'Check both files')
  await ui.press('canvas-comment-ask')
  assert.deepEqual(uploads, ['a', 'b', 'b'])
  assert.deepEqual(posts, [['id-a', 'id-b'], ['id-a', 'id-b']])
  assert.equal(ui.host('canvas-comment-reply-input').props.value, '')
})

test('a late upload from a previous profile cannot post or replace a draft for the same chat id', async t => {
  let finish!: (value: { id: string; filename: string; size: number }) => void
  let sent = 0
  const first = thread({ status: 'done' })
  const ui = await open(t, [first], {
    upload: () => new Promise(resolve => { finish = resolve }),
    replyCanvasComment: async () => { sent++; return { thread: first } },
  })
  setMockDocumentPickerResult({ canceled: false, assets: [{ uri: 'file:///a', name: 'a' }] })
  await ui.press('canvas-comment-attach')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(item => item.text === 'Files')!.onPress!() })
  await ui.press('canvas-comment-edit')
  assert.equal(ui.host('canvas-comment-ask').props.disabled, true)
  await act(async () => { useAppStore.setState({ activeProfileId: 'profile-b', profileGeneration: 2 }) })
  ui.page({ kind: 'comment-open', id: 'one' })
  ui.change('canvas-comment-reply-input', 'Different server')
  await act(async () => finish({ id: 'wrong', filename: 'a', size: 1 }))
  assert.equal(sent, 0)
  assert.equal(ui.host('canvas-comment-reply-input').props.value, 'Different server')
  assert.doesNotMatch(ui.text(), /connection changed/)
})

test('the active reply controls stay outside scrolling history and a foreign file is never submitted', async t => {
  let sent = 0
  const first = thread({ status: 'done', text: 'A long answer\n'.repeat(30) })
  const ui = await open(t, [first], {
    upload: async () => ({ id: 'foreign', session_id: 'another-chat', filename: 'wrong.txt', size: 4 }),
    replyCanvasComment: async () => { sent++; return { thread: first } },
  })
  assert.match(ui.host('canvas-comment-reply-input').props.placeholder, /#1/)
  assert.equal(ui.host('canvas-comments').findAllByProps({ testID: 'canvas-comment-attach' }).length, 0)
  setMockDocumentPickerResult({ canceled: false, assets: [{ uri: 'file:///check.txt', name: 'check.txt' }] })
  await ui.press('canvas-comment-attach')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(item => item.text === 'Files')!.onPress!() })
  await ui.press('canvas-comment-ask')
  assert.equal(sent, 0)
  assert.match(ui.text(), /Could not upload check.txt/)
  await act(async () => { ui.view.root.find(node => typeof node.type === 'string' && node.props.accessibilityLabel === 'Collapse thread').props.onPress() })
  assert.equal(ui.view.root.findAllByProps({ testID: 'canvas-comment-attach' }).length, 0)
})

test('bursts coalesce, and a read that predates a reply cannot erase that reply or its progress', async t => {
  const old = thread({ status: 'done' })
  const next = { ...old, messages: [...old.messages, { ...old.messages[0], id: 'm2', body: 'Follow up', reply: { status: 'running' as const, steps: [reading] } }] }
  let reads = 0
  let finish!: (value: { threads: CanvasCommentThread[] }) => void
  const ui = await open(t, [old], {
    listCanvasComments: async () => {
      if (++reads === 2) return new Promise(resolve => { finish = resolve })
      return { threads: [reads === 1 ? old : next] }
    },
    replyCanvasComment: async (_, _name, _thread, input) => {
      assert.deepEqual(input, { mode: 'ask', body: 'Follow up', revision: 1, side_chat: true, client_capabilities: [] })
      return { thread: next }
    },
  }, false)
  await ui.update([old])
  await ui.update([old])
  await ui.update([old])
  assert.equal(reads, 2)
  ui.change('canvas-comment-reply-input', 'Follow up')
  await ui.press('canvas-comment-ask')
  assert.match(ui.text(), /Read input.txt/)
  await act(async () => finish({ threads: [old] }))
  assert.equal(reads, 3)
  assert.match(ui.text(), /Read input.txt/)
  assert.equal(ui.lists(), 1)
})
