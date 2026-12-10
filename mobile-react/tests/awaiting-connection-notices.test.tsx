import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create } from 'react-test-renderer'
import { resetComponentStore, useAppStore } from './component-mocks/app-store'
import { RuntimeHealthNotice } from '../src/components/RuntimeHealth'
import { WorkingDirectoryPicker } from '../src/components/WorkingDirectoryPicker'
import type { Health } from '../src/types'

let tree: ReturnType<typeof create> | null = null
const texts = () => tree!.root.findAll(node => node.type === 'Text').map(node => node.props.children).flat().join(' ')
// A null health report means the server has not answered; connectionState is what the server list shows.
const storeState = (connectionState: string, health: Health | null = null) => ({
  health,
  activeProfileId: 'profile-a',
  profiles: [{ id: 'profile-a', connectionState }],
  sessions: [{ id: 's1', backend: 'cursor', cwd: '/work' }],
  snapshots: {},
  runtime: null,
  refreshRuntime: async () => {},
}) as never

afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

test('the folder picker names an offline or connecting server instead of asking for an update', async () => {
  resetComponentStore(storeState('offline'))
  await act(async () => { tree = create(<WorkingDirectoryPicker sessionId="s1" chipVisible open onOpenChange={() => {}} />) })
  assert.match(texts(), /Offline\. Available once this AgentsServer is connected\./)
  assert.doesNotMatch(texts(), /newer AgentsServer/)

  await act(async () => { useAppStore.setState({ profiles: [{ id: 'profile-a', connectionState: 'connecting' }] } as never) })
  assert.match(texts(), /Connecting\. Available once this AgentsServer is connected\./)
})

test('the folder picker still asks for an update when a server that answered lacks folder browsing', async () => {
  resetComponentStore(storeState('online', { ok: true, capabilities: {} }))
  await act(async () => { tree = create(<WorkingDirectoryPicker sessionId="s1" chipVisible open onOpenChange={() => {}} />) })
  assert.match(texts(), /Folder browsing needs a newer AgentsServer\./)
  assert.doesNotMatch(texts(), /Available once/)
})

test('the Cursor notice waits for the connection instead of asking for an update', async () => {
  resetComponentStore(storeState('offline'))
  await act(async () => { tree = create(<RuntimeHealthNotice backend="cursor" sessionId="s1" />) })
  assert.match(texts(), /Cursor status loads once this AgentsServer is connected\./)
  assert.doesNotMatch(texts(), /newer AgentsServer/)

  await act(async () => { useAppStore.setState({ health: { ok: true, capabilities: {} } } as never) })
  assert.match(texts(), /hardened Cursor backend in a newer AgentsServer/)
})

test('a ready Antigravity CLI showing a chat timeout renders Latest chat error without Ready or Recheck', async () => {
  resetComponentStore({
    health: {
      ok: true,
      capabilities: { gemini_backend: { available: true, version: 1 } },
      runtimes: {
        gemini: { backend: 'gemini', status: 'ready', available: true, message: 'Antigravity CLI is ready.' },
      },
    },
    runtime: {
      backends: {
        gemini: {
          available: true,
          default_model: 'gemini-4-neon',
          default_effort: 'xhigh',
          models: [{ value: 'gemini-4-neon', label: 'Gemini 4 Neon', efforts: [{ value: 'xhigh', label: 'XHigh' }] }],
          diagnostic: { backend: 'gemini', status: 'ready', available: true, message: 'Antigravity CLI is ready.' },
        },
      },
    },
    snapshots: {
      s1: {
        events: [
          { id: 'e1', seq: 1, type: 'turn_started', run_id: 'r1', backend: 'gemini' },
          { id: 'e2', seq: 2, type: 'error', run_id: 'r1', backend: 'gemini', message: 'Antigravity CLI timed out.' },
          { id: 'e3', seq: 3, type: 'turn_finished', run_id: 'r1', backend: 'gemini', is_error: true, exit_code: 0, result_text: '' },
        ],
      },
    },
    refreshRuntime: async () => {},
  } as never)
  await act(async () => { tree = create(<RuntimeHealthNotice backend="gemini" sessionId="s1" />) })
  const rendered = texts()
  assert.match(rendered, /Antigravity CLI/)
  assert.match(rendered, /Latest chat error/)
  assert.match(rendered, /Antigravity CLI timed out\./)
  assert.doesNotMatch(rendered, /\bReady\b/)
  assert.doesNotMatch(rendered, /\bRecheck\b/)
})

test('a live Antigravity chat hides passive Not checked notices and ignores shallow unknown health over ready catalog', async () => {
  // 1) Even with no catalog yet, an actively running Antigravity chat never flashes "Not checked".
  resetComponentStore({
    health: {
      ok: true,
      capabilities: { gemini_backend: { available: true, version: 1 } },
      runtimes: {
        gemini: {
          backend: 'gemini',
          status: 'unknown',
          available: false,
          installed: true,
          message: 'Antigravity CLI is installed; checking Hub provider login.',
          checked_at: '2026-12-10T13:25:00Z',
        },
      },
    },
    runtime: null,
    activeSessionIds: new Set(['s1']),
    snapshots: { s1: { events: [] } },
    refreshRuntime: async () => {},
  } as never)
  await act(async () => { tree = create(<RuntimeHealthNotice backend="gemini" sessionId="s1" />) })
  assert.equal(tree!.toJSON(), null)

  // 2) A newer shallow health "unknown" snapshot must never override a verified "ready" catalog diagnostic.
  await act(async () => {
    useAppStore.setState({
      activeSessionIds: new Set(),
      runtime: {
        backends: {
          gemini: {
            available: true,
            default_model: 'gemini-4-neon',
            models: [{ value: 'gemini-4-neon', label: 'Gemini 4 Neon' }],
            efforts: [],
            diagnostic: {
              backend: 'gemini',
              status: 'ready',
              available: true,
              installed: true,
              authenticated: true,
              message: 'Signed in through the hub.',
              checked_at: '2026-12-10T13:00:00Z',
            },
          },
        },
      },
    } as never)
  })
  assert.equal(tree!.toJSON(), null)
})
