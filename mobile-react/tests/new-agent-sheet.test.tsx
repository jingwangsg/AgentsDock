import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create } from 'react-test-renderer'
import { resetComponentStore } from './component-mocks/app-store'
import { NewAgentSheet, type NewAgentHosts } from '../src/components/NewAgentSheet'
import type { CrossServerChats, NewAgentSettings, Session } from '../src/types'

let tree: ReturnType<typeof create> | null = null
const byId = (id: string) => tree!.root.findAll(node => typeof node.type === 'string' && node.props.testID === id)[0]
const press = async (id: string) => { await act(async () => { byId(id).props.onPress() }) }

const render = async (servers: CrossServerChats[], options: { currentCwd?: string | null; sessions?: Session[] } = {}) => {
  resetComponentStore({ sessions: options.sessions ?? [] } as never)
  const confirmed: NewAgentSettings[] = []
  const hosts: NewAgentHosts = { servers, localTag: '' }
  await act(async () => {
    tree = create(<NewAgentSheet
      hosts={hosts} backends={['claude', 'codex']} backend="claude" model={null} effort={null} folder="Research"
      currentCwd={options.currentCwd}
      defaultCwd="/home/me" runtime={null} onCancel={() => {}} onConfirm={settings => { confirmed.push(settings) }} onDidDismiss={() => {}}
    />)
  })
  return confirmed
}

afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

test('the working directory starts empty with this server\'s default directory as its placeholder', async () => {
  const confirmed = await render([])
  assert.equal(byId('new-agent-cwd').props.value, '')
  assert.equal(byId('new-agent-cwd').props.placeholder, '/home/me')
  await press('new-agent-confirm')
  // Empty: the server starts the chat in its default directory.
  assert.equal(confirmed[0].cwd, '')
})

test('another server shows its own default directory, and a typed directory is sent trimmed', async () => {
  const confirmed = await render([
    { server_identity: 'srv-gpu', name: 'gpu-box', chats: [], default_cwd: '/home/gpu' },
    { server_identity: 'srv-old', name: 'old-box', chats: [] },
  ])
  await press('new-agent-server-srv-gpu')
  assert.equal(byId('new-agent-cwd').props.placeholder, '/home/gpu')
  // A server listed without default_cwd (an older hub) gets the fallback label.
  await press('new-agent-server-srv-old')
  assert.equal(byId('new-agent-cwd').props.placeholder, 'Server default')
  await press('new-agent-server-srv-gpu')
  await act(async () => { byId('new-agent-cwd').props.onChangeText('  /data/lab  ') })
  await press('new-agent-confirm')
  assert.deepEqual(confirmed, [{ backend: 'claude', model: null, effort: null, server_identity: 'srv-gpu', folder: 'Research', cwd: '/data/lab' }])
})

test('working directory candidates list local and remote server paths, filter on typing, and populate on tap', async () => {
  const confirmed = await render(
    [
      {
        server_identity: 'srv-gpu',
        name: 'gpu-box',
        default_cwd: '/home/gpu',
        chats: [
          { id: 'r1', title: 'Train', backend: 'codex', cwd: '/data/train', updated_at: '2026-12-04T12:00:00Z' },
          { id: 'r2', title: 'Eval', backend: 'claude', cwd: '/data/eval', updated_at: '2026-12-04T11:00:00Z' },
        ],
      },
    ],
    {
      currentCwd: '/work/current',
      sessions: [
        { id: 's1', title: 'Older', backend: 'claude', cwd: '/work/alpha', updated_at: '2026-12-04T09:00:00Z' },
        { id: 's2', title: 'Newer', backend: 'codex', cwd: '/work/beta', updated_at: '2026-12-04T10:00:00Z' },
        { id: 's3', title: 'Archived', backend: 'codex', cwd: '/work/archived', archived: true, updated_at: '2026-12-04T13:00:00Z' },
      ],
    },
  )

  const candidateLabels = () =>
    tree!.root
      .findAll(node => typeof node.type === 'string' && typeof node.props.testID === 'string' && node.props.testID.startsWith('new-agent-cwd-candidate-'))
      .map(node => node.props.accessibilityLabel)

  // Local server: current chat first, then recent non-archived chats, then defaultCwd.
  assert.deepEqual(candidateLabels(), ['/work/current', '/work/beta', '/work/alpha', '/home/me'])

  // Typing narrows candidates; tapping fills the field and keeps all candidates visible for switching.
  await act(async () => { byId('new-agent-cwd').props.onChangeText('beta') })
  assert.deepEqual(candidateLabels(), ['/work/beta'])
  await press('new-agent-cwd-candidate-0')
  assert.equal(byId('new-agent-cwd').props.value, '/work/beta')
  assert.deepEqual(candidateLabels(), ['/work/current', '/work/beta', '/work/alpha', '/home/me'])

  // Switching to a remote server shows that server's chat cwds + default_cwd.
  await press('new-agent-server-srv-gpu')
  await act(async () => { byId('new-agent-cwd').props.onChangeText('') })
  assert.deepEqual(candidateLabels(), ['/data/train', '/data/eval', '/home/gpu'])
  await press('new-agent-cwd-candidate-0')
  assert.equal(byId('new-agent-cwd').props.value, '/data/train')

  await press('new-agent-confirm')
  assert.equal(confirmed[0]?.server_identity, 'srv-gpu')
  assert.equal(confirmed[0]?.cwd, '/data/train')
})
