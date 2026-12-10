import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create } from 'react-test-renderer'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import { SessionInteractionShelf } from '../src/components/SessionInteractionShelf'
import type { Event, ProviderPendingInteraction, Session } from '../src/types'

let tree: ReturnType<typeof create> | null = null
const texts = () => tree!.root.findAll(node => node.type === 'Text').map(node => node.props.children).flat().join(' ')

const geminiSession = (patch: Partial<Session> = {}): Session => ({
  id: 's1',
  title: 'Python Unified',
  folder: 'codewm',
  backend: 'gemini',
  archived: false,
  ...patch,
})

afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

test('an authoritative empty interactions response dismisses the loading spinner and clears stale waiting flags', async () => {
  let fetches = 0
  setTestClient({
    getSessionInteractions: async () => {
      fetches += 1
      return { session_id: 's1', pending_interactions: [] }
    },
  })
  resetComponentStore({
    switchingProfileId: null,
    sessions: [geminiSession({ needs_user_action: true, pending_interaction_count: 1, latest_event_type: 'reasoning_summary' })],
    snapshots: {
      s1: {
        events: [
          { id: 'e1', seq: 1, type: 'gemini_interaction_requested', interaction_id: 'geminireq_1' } as Event,
          { id: 'e2', seq: 2, type: 'gemini_interaction_resolved', interaction_id: 'geminireq_1', resolution: 'answered' } as Event,
        ],
      } as never,
    },
    activeSessionIds: new Set(['s1']),
  })

  await act(async () => { tree = create(<SessionInteractionShelf sessionId="s1" />) })
  assert.equal(fetches, 1)
  assert.equal(tree!.toJSON(), null, 'confirmed empty response must close the modal and hide the stale shelf')
  const updated = useAppStore.getState().sessions.find(s => s.id === 's1')
  assert.equal(updated?.needs_user_action, false)
  assert.equal(updated?.pending_interaction_count, 0)
})

test('a live unresolved interaction hydrates immediately from snapshot events while HTTP fetch is pending', async () => {
  let resolveFetch!: (val: { session_id: string; pending_interactions: ProviderPendingInteraction[] }) => void
  const interaction: ProviderPendingInteraction = {
    id: 'geminireq_live',
    session_id: 's1',
    thread_id: 't1',
    turn_id: 'r1',
    item_id: null,
    method: 'item/tool/requestUserInput',
    params: {
      questions: [{ id: 'q1', question: 'Continue synthesis?', options: [{ label: 'Yes' }, { label: 'No' }] }],
    },
    created_at: '2026-12-10T14:57:00Z',
    auto_resolution_ms: 600000,
  }
  setTestClient({
    getSessionInteractions: () => new Promise(resolve => { resolveFetch = resolve }),
  })
  resetComponentStore({
    switchingProfileId: null,
    sessions: [geminiSession({ needs_user_action: true, pending_interaction_count: 1, latest_event_type: 'gemini_interaction_requested' })],
    snapshots: {
      s1: {
        events: [
          { id: 'e1', seq: 1, type: 'gemini_interaction_requested', interaction_id: 'geminireq_live', interaction } as Event,
        ],
      } as never,
    },
    activeSessionIds: new Set(['s1']),
  })

  await act(async () => { tree = create(<SessionInteractionShelf sessionId="s1" />) })
  assert.match(texts(), /Continue synthesis\?/)
  assert.doesNotMatch(texts(), /Loading the pending Antigravity request/)

  // Once the fetch finishes and confirms the request already resolved, the modal closes cleanly.
  await act(async () => {
    resolveFetch({ session_id: 's1', pending_interactions: [] })
    await Promise.resolve()
  })
  assert.equal(tree!.toJSON(), null)
})
