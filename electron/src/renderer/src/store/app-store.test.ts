import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type {
  AgentCrossChatRoute, AgentFile, BootstrapPayload, ChatReference, Event, Health, NativeFileRef, ProfileBootstrapPayload, PublicServerProfile,
  QueuedTurn, Session, SessionSnapshot, TeamReference, TimelinePage, TurnStopResult
} from '@shared/types'
import type { AgentsDockAPI } from '@shared/ipc'
import { RUNNING_FORK_UNAVAILABLE } from '@shared/session-fork'
import { isImportedProviderInterruption } from '@shared/provider-origin'
import { CHAT_FONT_SIZES } from '../lib/chat-font'
import { cancelPendingSteering, isSteeringPending, steerQueuedTurn, type SteeringScope } from '../lib/queue-actions'
import { boundedDeferredTimelineEvents, cacheSnapshot, compactSnapshotEvents, crossChatQueueRefreshSessionId, handleMenuCommand, interactiveClientCapabilities, mergeEvents, mergeSnapshots, ingestTimeline, reconcileSessions, replaceSnapshot, snapshotNeedsAuthoritativeTail, syncSnapshotSessions, timelineReplacementIsDiscontinuous, updateActiveSessions, updateQueuedTurns, useAppStore } from './app-store'

const analytics = vi.hoisted(() => ({ trackEvent: vi.fn() }))
vi.mock('../lib/analytics', () => analytics)

const event = (type: string, patch: Partial<Event> = {}): Event => ({ id: `event-${type}`, session_id: 'chat-1', seq: 1, type, ts: '2026-07-09T10:00:00Z', ...patch })
const providerInterruption = (patch: Partial<Event> = {}): Event => event('provider_interruption', {
  imported: true,
  backend: 'claude',
  provider_origin: {
    provider: 'claude', kind: 'interruption',
    event_id: '11111111-1111-4111-8111-111111111111',
    session_id: '22222222-2222-4222-8222-222222222222',
    timestamp: '2026-09-09T10:00:00Z', cause: 'unknown'
  },
  ...patch
})
const providerControlCompanion = (patch: Partial<Event> = {}): Event => event('turn_finished', {
  imported: true, metadata_only: true, backend: 'claude', run_id: 'import_control-only', ...patch
})

describe('ingestTimeline', () => {
  const base = () => snapshot('chat-a', [eventFor('chat-a', 1), eventFor('chat-a', 2)])
  const queued = eventFor('chat-a', 3, { type: 'turn_queued', queued_id: 'q1', prompt: 'Later', position: 1 })
  const started = eventFor('chat-a', 4, { type: 'turn_started', queued_id: 'q1', run_id: 'run-4', prompt: 'Later' })

  it('folds only rows newer than the sequence the queue is current for, so a receipt the socket passed changes nothing', () => {
    const live = ingestTimeline(base(), { events: [queued, started] })
    expect(live.queuedTurns).toEqual([])
    expect(live.queuedAsOfSeq).toBe(4)
    expect(ingestTimeline(live, { events: [queued] })).toBe(live)
    // The receipt arriving first queues the row; the socket's rows then consume it exactly once.
    const receiptFirst = ingestTimeline(base(), { events: [queued] })
    expect(receiptFirst.queuedTurns.map(turn => turn.queued_id)).toEqual(['q1'])
    expect(ingestTimeline(receiptFirst, { events: [queued, started] }).queuedTurns).toEqual([])
  })

  it('starts from a page queue current as of its latest sequence and folds retained newer rows on top', () => {
    const live = ingestTimeline(base(), { events: [eventFor('chat-a', 5, { type: 'turn_queued', queued_id: 'q5', prompt: 'Five', position: 1 })] })
    expect(ingestTimeline(live, { events: [eventFor('chat-a', 3)], queue: { turns: [], asOfSeq: 4 } }).queuedTurns.map(turn => turn.queued_id)).toEqual(['q5'])
    expect(ingestTimeline(live, { events: [], queue: { turns: [], asOfSeq: 5 } }).queuedTurns).toEqual([])
  })

  it('prunes rows and files inside a tombstone range from any source and advances the generations once', () => {
    const previous = {
      ...snapshot('chat-a', [1, 2, 3, 4, 5].map(seq => eventFor('chat-a', seq))),
      files: [{ id: 'f4', session_id: 'chat-a', filename: 'four.png', seq: 4 }], filesTotal: 1, eventsTotal: 5, generation: 2, timelineListGeneration: 1
    }
    const tombstone = eventFor('chat-a', 6, { type: 'history_rewound', from_seq: 3, through_seq: 5 })
    const viaRow = ingestTimeline(previous, { events: [tombstone] })
    expect(viaRow.events.map(event => event.seq)).toEqual([1, 2, 6])
    expect(viaRow.files).toEqual([])
    expect([viaRow.eventsTotal, viaRow.filesTotal, viaRow.generation, viaRow.timelineListGeneration]).toEqual([2, 0, 3, 2])
    expect(ingestTimeline(previous, { rewound: [[3, 5]] }).events.map(event => event.seq)).toEqual([1, 2])
    // Replaying the tombstone changes nothing.
    expect(ingestTimeline(viaRow, { events: [tombstone] })).toBe(viaRow)
  })

  it('adds files only from rows newer than the shown tail', () => {
    const artifact = (seq: number) => eventFor('chat-a', seq, { type: 'artifact_created', artifact: { id: `a${seq}`, session_id: 'chat-a', filename: `${seq}.png`, seq } })
    const previous = snapshot('chat-a', [eventFor('chat-a', 5)])
    expect(ingestTimeline(previous, { events: [artifact(6)] }).files.map(file => file.id)).toEqual(['a6'])
    expect(ingestTimeline(previous, { events: [artifact(2)] }).files).toEqual([])
  })

  it('adds mail attachments the chat owns, not the copies a sent message gave another chat', () => {
    const mail = (seq: number, owner: string) => eventFor('chat-a', seq, { type: 'chat_conversation_message_received',
      attachments: [{ id: `mail${seq}`, session_id: owner, filename: 'report.pdf', size: 10, path: `/files/mail${seq}/report.pdf` }] })
    const previous = snapshot('chat-a', [eventFor('chat-a', 5)])
    expect(ingestTimeline(previous, { events: [mail(6, 'chat-a'), mail(7, 'chat-b')] }).files.map(file => file.id)).toEqual(['mail6'])
  })

  it('drops the files of a cancelled message, which the server deletes', () => {
    const files = [{ id: 'mail6', session_id: 'chat-a', filename: 'report.pdf', size: 10 }]
    const received = ingestTimeline(snapshot('chat-a', [eventFor('chat-a', 5)]), {
      events: [eventFor('chat-a', 6, { type: 'chat_conversation_message_received', attachments: files })]
    })
    const cancelled = ingestTimeline(received, {
      events: [eventFor('chat-a', 7, { type: 'chat_conversation_message_cancelled', attachments: files })]
    })
    expect([received.files.length, received.filesTotal]).toEqual([1, 1])
    expect([cancelled.files, cancelled.filesTotal]).toEqual([[], 0])
  })
})

describe('cross-chat queue refresh signals', () => {
  it('refreshes only the target timeline after a durable delivery owns a queue row', () => {
    expect(crossChatQueueRefreshSessionId(event('cross_chat_handoff_queued', {
      queued_id: 'queued-1', target_session_id: 'chat-1'
    }))).toBe('chat-1')
    expect(crossChatQueueRefreshSessionId(event('cross_chat_exchange_leg_started', {
      queued_id: 'queued-2', target_session_id: 'chat-1'
    }))).toBe('chat-1')
  })

  it('ignores source copies and lifecycle events without a committed queue owner', () => {
    expect(crossChatQueueRefreshSessionId(event('cross_chat_handoff_queued', {
      queued_id: 'queued-1', target_session_id: 'chat-2'
    }))).toBeNull()
    expect(crossChatQueueRefreshSessionId(event('cross_chat_handoff_received', {
      target_session_id: 'chat-1'
    }))).toBeNull()
    expect(crossChatQueueRefreshSessionId(event('turn_queued', {
      queued_id: 'queued-user', target_session_id: 'chat-1'
    }))).toBeNull()
  })
})

const durableRouteHealth = (): Health => ({
  ok: true,
  capabilities: {
    cross_chat_handoffs_v1: {
      available: true,
      required: false,
      message: 'ready',
      action: null,
      version: 7,
      actions: ['route', 'instruction', 'request_reply'],
      supported_target_backends: ['codex', 'claude'],
      features: {
        durable_route_grants: true,
        agent_cross_chat_routes: true,
        agent_ambient_local_handoffs: false
      },
      agent_routes: {
        client_capability: 'agent_cross_chat_routes_v2',
        policy: 'default_deny',
        actions: ['instruction', 'request_reply'],
        default_actions: ['instruction', 'request_reply']
      }
    }
  }
})

describe('interactive provider capabilities', () => {
  const claude = { id: 'claude-chat', title: 'Claude', backend: 'claude' } satisfies Session
  const codex = { id: 'codex-chat', title: 'Codex', backend: 'codex' } satisfies Session
  const supportedHealth = {
    ok: true,
    capabilities: {
      claude_controls: {
        available: true,
        required: false,
        message: '',
        action: null,
        interactive_client_capability: 'claude_sdk_interactive_v1'
      }
    }
  } satisfies Health

  it('opts Claude into SDK interactions only when the server advertises the exact capability', () => {
    expect(interactiveClientCapabilities(claude, supportedHealth)).toEqual([
      'codex_interactive_v1',
      'codex_goal_steer_v1',
      'claude_sdk_interactive_v1'
    ])
    expect(interactiveClientCapabilities(claude, { ok: true })).toEqual(['codex_interactive_v1', 'codex_goal_steer_v1'])
    expect(interactiveClientCapabilities(claude, {
      ok: true,
      capabilities: { claude_controls: { available: true, required: false, message: '', action: null } }
    })).toEqual(['codex_interactive_v1', 'codex_goal_steer_v1'])
  })

  it('does not advertise Claude SDK interactions for Codex turns', () => {
    expect(interactiveClientCapabilities(codex, supportedHealth)).toEqual(['codex_interactive_v1', 'codex_goal_steer_v1'])
  })

  it('advertises bounded exchange v2 for every turn on a v2-capable server', () => {
    const v2Health: Health = {
      ok: true,
      capabilities: {
        cross_chat_handoffs_v1: {
          available: true, required: false, message: '', action: null,
          version: 2, actions: ['request_reply', 'instruction'], supported_target_backends: ['codex', 'claude']
        }
      }
    }

    expect(interactiveClientCapabilities(codex, v2Health)).toEqual([
      'codex_interactive_v1', 'codex_goal_steer_v1', 'cross_chat_handoffs_v1', 'cross_chat_handoffs_v2'
    ])
    expect(interactiveClientCapabilities(codex, v2Health)).toEqual([
      'codex_interactive_v1', 'codex_goal_steer_v1', 'cross_chat_handoffs_v1', 'cross_chat_handoffs_v2'
    ])
    expect(interactiveClientCapabilities(codex, {
      ...v2Health,
      capabilities: { cross_chat_handoffs_v1: { ...v2Health.capabilities!.cross_chat_handoffs_v1!, version: 1 } }
    })).toEqual(['codex_interactive_v1', 'codex_goal_steer_v1', 'cross_chat_handoffs_v1'])
  })

  it('advertises durable-route v2 only for the exact v7 default-deny contract', () => {
    const v7Health: Health = {
      ok: true,
      capabilities: {
        cross_chat_handoffs_v1: {
          available: true, required: false, message: '', action: null,
          version: 7, actions: ['route', 'request_reply', 'instruction'],
          supported_target_backends: ['codex', 'claude'],
          features: {
            durable_route_grants: true,
            agent_cross_chat_routes: true,
            agent_ambient_local_handoffs: false
          },
          agent_routes: { client_capability: 'agent_cross_chat_routes_v2', policy: 'default_deny' }
        }
      }
    }
    expect(interactiveClientCapabilities(codex, v7Health)).toEqual([
      'codex_interactive_v1', 'codex_goal_steer_v1', 'cross_chat_handoffs_v1', 'cross_chat_handoffs_v2',
      'agent_cross_chat_routes_v2'
    ])
    expect(interactiveClientCapabilities(codex, {
      ...v7Health,
      capabilities: { cross_chat_handoffs_v1: { ...v7Health.capabilities!.cross_chat_handoffs_v1!, available: false } }
    })).not.toContain('agent_cross_chat_routes_v2')
    expect(interactiveClientCapabilities(codex, {
      ...v7Health,
      capabilities: { cross_chat_handoffs_v1: {
        ...v7Health.capabilities!.cross_chat_handoffs_v1!,
        agent_routes: { client_capability: 'wrong-client' }
      } }
    })).not.toContain('agent_cross_chat_routes_v2')
    expect(interactiveClientCapabilities(codex, {
      ...v7Health,
      capabilities: { cross_chat_handoffs_v1: {
        ...v7Health.capabilities!.cross_chat_handoffs_v1!,
        version: 6,
        features: { route_hint_mentions: true, agent_cross_chat_routes: true }
      } }
    })).not.toContain('agent_cross_chat_routes_v2')
  })

  it('uses automatic ambient v4 access without a per-turn client capability', () => {
    const v4Health: Health = {
      ok: true,
      capabilities: {
        cross_chat_handoffs_v1: {
          available: true, required: false, message: '', action: null,
          version: 4, actions: ['request_reply', 'instruction'],
          supported_target_backends: ['codex', 'claude'],
          features: { agent_cross_chat_routes: false, agent_ambient_local_handoffs: true },
          ambient_local_handoffs: {
            enabled: true, policy: 'automatic', scope: 'all_same_server_chats', setup_required: false,
            actions: ['instruction', 'request_reply'], transcript_access: false
          }
        }
      }
    }

    expect(interactiveClientCapabilities(codex, v4Health)).toEqual([
      'codex_interactive_v1', 'codex_goal_steer_v1', 'cross_chat_handoffs_v1', 'cross_chat_handoffs_v2'
    ])
    expect(interactiveClientCapabilities(codex, {
      ...v4Health,
      capabilities: { cross_chat_handoffs_v1: {
        ...v4Health.capabilities!.cross_chat_handoffs_v1!,
        features: { agent_cross_chat_routes: true, agent_ambient_local_handoffs: false },
        agent_routes: { client_capability: 'agent_cross_chat_routes_v1' }
      } }
    })).not.toContain('agent_cross_chat_routes_v1')
  })
})

describe('live run state', () => {
  it('does not let a stale admission release unlock a newer send', () => {
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      turnAdmissionTokens: {}
    })

    const first = useAppStore.getState().beginTurnAdmission('chat-1')
    expect(first).toBeTruthy()
    useAppStore.getState().endTurnAdmission('chat-1', first as string)
    const second = useAppStore.getState().beginTurnAdmission('chat-1')
    expect(second).toBeTruthy()

    useAppStore.getState().endTurnAdmission('chat-1', first as string)
    expect(useAppStore.getState().turnAdmissionTokens['chat-1']).toBe(second)

    useAppStore.getState().endTurnAdmission('chat-1', second as string)
    expect(useAppStore.getState().turnAdmissionTokens['chat-1']).toBeUndefined()
  })

  it('tracks start and explicit terminal lifecycle events without mutating the previous set', () => {
    const empty = new Set<string>()
    const running = updateActiveSessions(empty, event('turn_started'))
    expect([...running]).toEqual(['chat-1'])
    expect(empty.size).toBe(0)
    expect(updateActiveSessions(running, event('turn_finished')).size).toBe(0)
    expect(updateActiveSessions(running, event('turn_stopped')).size).toBe(0)
    expect(updateActiveSessions(running, event('error'))).toBe(running)
    expect(updateActiveSessions(running, event('tool_finished'))).toBe(running)
    expect(updateActiveSessions(running, event('turn_started'))).toBe(running)
  })

  it('tracks standalone scheduled-job run sessions from job_ran and job_finished events', () => {
    const empty = new Set<string>()
    const withStandalone = updateActiveSessions(empty, event('job_ran', {
      job_id: 'job-cursor-1',
      run_id: 'run-1',
      run_session_id: 'run-chat-cursor-1'
    }))
    expect([...withStandalone]).toEqual(['run-chat-cursor-1'])
    expect(updateActiveSessions(withStandalone, event('job_finished', {
      job_id: 'job-cursor-1',
      run_id: 'run-1',
      run_session_id: 'run-chat-cursor-1'
    })).size).toBe(0)
    // Chat-mode job_ran has no distinct run_session_id and leaves activeSessionIds to turn_started.
    expect(updateActiveSessions(empty, event('job_ran', { job_id: 'job-chat-1', run_id: 'run-2' }))).toBe(empty)
    expect(updateActiveSessions(empty, event('job_ran', { job_id: 'job-chat-1', run_id: 'run-2', run_session_id: 'chat-1' }))).toBe(empty)
  })

  it('does not flash idle for a native-steer logical transition', () => {
    const running = new Set(['chat-1'])

    expect(updateActiveSessions(running, event('turn_stopped', {
      run_id: 'old-logical-run',
      native_steer: true
    }))).toBe(running)
    expect(updateActiveSessions(running, event('turn_stopped', {
      run_id: 'older-server-run',
      superseded_by_run_id: 'steered-run'
    }))).toBe(running)
    expect([...running]).toEqual(['chat-1'])
    expect(updateActiveSessions(running, event('turn_stopped'))).toEqual(new Set())
  })

  it.each(['steer', 'stop', 'unknown'] as const)('does not change live run state for an imported %s interruption', cause => {
    const control = providerInterruption()
    if (!isImportedProviderInterruption(control)) throw new Error('Invalid interruption fixture')
    control.provider_origin = { ...control.provider_origin!, cause }
    const idle = new Set<string>()
    const running = new Set(['chat-1'])
    expect(updateActiveSessions(idle, control)).toBe(idle)
    expect(updateActiveSessions(running, control)).toBe(running)
  })

  it('keeps genuine starts and stops authoritative even when their text or origin resembles an interruption', () => {
    const start = providerInterruption({ type: 'turn_started', imported: false, prompt: '[Request interrupted by user]' })
    const running = updateActiveSessions(new Set(), start)
    expect(running).toEqual(new Set(['chat-1']))
    expect(updateActiveSessions(running, providerInterruption({ type: 'turn_stopped', imported: false }))).toEqual(new Set())
  })

  it.each(['history_imported', 'turn_finished'])('does not change live run state for a control-only %s companion', type => {
    const control = providerControlCompanion({ type })
    const idle = new Set<string>()
    const running = new Set(['chat-1'])
    expect(updateActiveSessions(idle, control)).toBe(idle)
    expect(updateActiveSessions(running, control)).toBe(running)
  })

  it('does not suppress genuine terminals that fail the exact control-only import contract', () => {
    for (const patch of [{ imported: false }, { run_id: 'native-run' }]) {
      expect(updateActiveSessions(new Set(['chat-1']), providerControlCompanion(patch))).toEqual(new Set())
    }
    const running = new Set(['chat-1'])
    // A normal (non-control-only) historical import still is not a live stop.
    expect(updateActiveSessions(running, providerControlCompanion({ metadata_only: false }))).toBe(running)
  })

  it('keeps the chat active until Stop is terminally acknowledged', async () => {
    let resolveStop!: (result: TurnStopResult) => void
    const stop = vi.fn(() => new Promise<TurnStopResult>(resolve => { resolveStop = resolve }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { stop } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [sessionFor('chat-1')],
      selectedSessionId: 'chat-1',
      activeSessionIds: new Set(['chat-1']),
      stoppingSessionIds: new Set(),
      activeProfileId: 'local',
      profileGeneration: 1,
      switchingProfileId: null,
      error: null
    })

    const request = useAppStore.getState().stopTurn()
    expect(useAppStore.getState().stoppingSessionIds).toContain('chat-1')
    await useAppStore.getState().stopTurn()
    expect(stop).toHaveBeenCalledTimes(1)

    resolveStop({
      ok: true,
      stopped: false,
      pending: true,
      native_interrupt: true,
      message: 'Stop was sent; waiting for Codex to finish stopping.'
    })
    await request

    expect(stop).toHaveBeenCalledWith('chat-1')
    expect(useAppStore.getState().activeSessionIds).toContain('chat-1')
    expect(useAppStore.getState().stoppingSessionIds).not.toContain('chat-1')
    expect(useAppStore.getState().error).toBe('Stop was sent; waiting for Codex to finish stopping.')
  })

  it('clears the active marker after Stop is terminally acknowledged', async () => {
    const stop = vi.fn().mockResolvedValue({ ok: true, stopped: true, pending: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { stop } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [sessionFor('chat-1')],
      selectedSessionId: 'chat-1',
      activeSessionIds: new Set(['chat-1']),
      stoppingSessionIds: new Set(),
      activeProfileId: 'local',
      profileGeneration: 1,
      switchingProfileId: null
    })

    await useAppStore.getState().stopTurn()

    expect(useAppStore.getState().activeSessionIds).not.toContain('chat-1')
    expect(useAppStore.getState().stoppingSessionIds).not.toContain('chat-1')
  })
})

describe('chat forking', () => {
  it('does not call an older server to fork an active turn', async () => {
    const fork = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { fork } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-1')], activeSessionIds: new Set(['chat-1']),
      turnAdmissionTokens: {}, error: null, health: null
    })

    await useAppStore.getState().forkSession('chat-1')

    expect(fork).not.toHaveBeenCalled()
    expect(useAppStore.getState().error).toBe(RUNNING_FORK_UNAVAILABLE)
  })

  it('forks a supported running chat without stopping it or clearing its admission', async () => {
    analytics.trackEvent.mockClear()
    const fork = vi.fn().mockResolvedValue(sessionFor('child-chat'))
    const stop = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { fork }, turns: { stop } } as unknown as AgentsDockAPI
    })
    const originalRefresh = useAppStore.getState().refreshSessions
    const originalSelect = useAppStore.getState().selectSession
    const refreshSessions = vi.fn().mockResolvedValue(undefined)
    const selectSession = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [{ ...sessionFor('chat-1'), backend: 'claude' }], activeSessionIds: new Set(['chat-1']),
      turnAdmissionTokens: { 'chat-1': 'admission-1' }, error: null, refreshSessions, selectSession,
      health: { ok: true, capabilities: { session_fork_completed_prefix_v1: {
        available: true, version: 1, supported_backends: ['claude']
      } } }
    })
    try {
      await useAppStore.getState().forkSession('chat-1')
      expect(fork).toHaveBeenCalledExactlyOnceWith('chat-1')
      expect(selectSession).toHaveBeenCalledExactlyOnceWith('child-chat')
      expect(stop).not.toHaveBeenCalled()
      expect(useAppStore.getState().activeSessionIds).toContain('chat-1')
      expect(useAppStore.getState().turnAdmissionTokens['chat-1']).toBe('admission-1')
      expect(useAppStore.getState().error).toBeNull()
      expect(analytics.trackEvent).toHaveBeenCalledExactlyOnceWith('chat_forked')
    } finally {
      useAppStore.setState({ refreshSessions: originalRefresh, selectSession: originalSelect })
    }
  })

  it.each([
    ['wait for or stop the active turn before forking this chat', RUNNING_FORK_UNAVAILABLE],
    [
      'The native completed-turn fork could not be verified. The running chat was left unchanged.',
      'The native completed-turn fork could not be verified. The running chat was left unchanged.'
    ]
  ])('shows a readable fork failure for %s', async (detail, expectedMessage) => {
    const fork = vi.fn().mockRejectedValue(new Error(
      `Error invoking remote method 'sessions:fork': Error: ${detail}`
    ))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { fork } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-1')], activeSessionIds: new Set(),
      turnAdmissionTokens: {}, error: null
    })

    await useAppStore.getState().forkSession('chat-1')

    expect(fork).toHaveBeenCalledWith('chat-1')
    expect(useAppStore.getState().error).toBe(expectedMessage)
  })
})

describe('turn editing and history rewind', () => {
  const rewindHealth: Health = { ok: true, capabilities: { session_rewind_v1: {
    available: true, version: 1, supported_backends: ['codex'], checkpoint_restore: true
  } } }
  const gitStatus = (revision: string) => ({
    root: '/work', branch: 'main', head: 'abc', revision, operation: null, files: [], staged_count: 0, conflict_count: 0
  })
  const seeded = () => {
    const events = [1, 2, 3, 4, 5].map(seq => eventFor('chat-1', seq))
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null, profiles: [],
      sessions: [{ ...sessionFor('chat-1'), latest_event_seq: 4 }],
      snapshots: { 'chat-1': { ...snapshot('chat-1', events), generation: 2, timelineListGeneration: 0, eventsTotal: 5 } },
      activeSessionIds: new Set(), turnAdmissionTokens: {}, drafts: { 'chat-1': 'Half-typed follow-up' }, editingTurn: {},
      health: rewindHealth, error: null
    })
  }

  it('seeds the draft with the original prompt on edit and restores the previous draft on cancel', () => {
    seeded()
    useAppStore.getState().beginEditingTurn('chat-1', 'run-3', 'Original third prompt')
    expect(useAppStore.getState().editingTurn['chat-1']).toEqual({
      runId: 'run-3', originalPrompt: 'Original third prompt', previousDraft: 'Half-typed follow-up', previousUploads: []
    })
    expect(useAppStore.getState().drafts['chat-1']).toBe('Original third prompt')

    useAppStore.getState().cancelEditingTurn('chat-1')

    expect(useAppStore.getState().editingTurn['chat-1']).toBeNull()
    expect(useAppStore.getState().drafts['chat-1']).toBe('Half-typed follow-up')
  })

  it('returns the edited message\'s attachments to the composer and the previous ones on cancel', () => {
    seeded()
    const attachment = (id: string) => ({ id, session_id: 'chat-1', kind: 'upload', filename: `${id}.png`, size: 1, content_type: 'image/png', created_at: '2026-10-03T00:00:00Z' }) as unknown as AgentFile
    useAppStore.setState({ uploadsBySession: { 'chat-1': [attachment('shelf-file')] } })
    useAppStore.getState().beginEditingTurn('chat-1', 'run-3', 'Original third prompt', 3, [attachment('third-file')])
    expect(useAppStore.getState().uploadsBySession['chat-1'].map(file => file.id)).toEqual(['third-file'])

    useAppStore.getState().cancelEditingTurn('chat-1')

    expect(useAppStore.getState().uploadsBySession['chat-1'].map(file => file.id)).toEqual(['shelf-file'])
  })

  it('reload history trims the removed import batches locally', async () => {
    seeded()
    const reloadHistory = vi.fn().mockResolvedValue({
      ok: true, removed: [{ from_seq: 2, through_seq: 2 }, { from_seq: 4, through_seq: 5 }], removed_events: 3, imported: 0, message: '', session: sessionFor('chat-1')
    })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sessions: { reloadHistory } } as unknown as AgentsDockAPI })

    await expect(useAppStore.getState().reloadHistory('chat-1')).resolves.toBe(true)

    expect(reloadHistory).toHaveBeenCalledExactlyOnceWith('chat-1')
    expect(useAppStore.getState().snapshots['chat-1'].events.map(event => event.seq)).toEqual([1, 3])
  })

  it('sends the freshest known latest seq, trims the rewound range locally, and leaves edit mode', async () => {
    seeded()
    const rewind = vi.fn().mockResolvedValue({
      ok: true, from_seq: 3, through_seq: 5, removed_events: 3, provider_rewind: 'codex_rollback', session: sessionFor('chat-1')
    })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sessions: { rewind } } as unknown as AgentsDockAPI })
    useAppStore.getState().beginEditingTurn('chat-1', 'run-3', 'Original third prompt')

    await expect(useAppStore.getState().rewindSession('chat-1', 'run-3')).resolves.toBe(true)

    // The rendered tail (seq 5) is newer than the published session field (4).
    expect(rewind).toHaveBeenCalledExactlyOnceWith('chat-1', 'run-3', 5, undefined)
    const next = useAppStore.getState().snapshots['chat-1']
    expect(next.events.map(event => event.seq)).toEqual([1, 2])
    expect(next.generation).toBe(3)
    expect(next.timelineListGeneration).toBe(1)
    expect(useAppStore.getState().editingTurn['chat-1']).toBeNull()
    expect(useAppStore.getState().drafts['chat-1']).toBe('Original third prompt')
    expect(useAppStore.getState().error).toBeNull()
  })

  const refusals: Array<[string, () => void, string]> = [
    ['a running turn', () => useAppStore.setState({ activeSessionIds: new Set(['chat-1']) }),
      'Wait for the current turn to finish before editing an earlier turn or restoring a checkpoint.'],
    ['a pending admission', () => useAppStore.setState({ turnAdmissionTokens: { 'chat-1': 'admission-1' } }),
      'Wait for the current turn to finish before editing an earlier turn or restoring a checkpoint.'],
    ['an older server', () => useAppStore.setState({ health: { ok: true } }),
      'Update AgentsServer to edit earlier turns or restore checkpoints in this chat.']
  ]
  it.each(refusals)('refuses to rewind during %s without calling the server', async (_label, arrange, message) => {
    seeded()
    const rewind = vi.fn()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sessions: { rewind } } as unknown as AgentsDockAPI })
    arrange()
    useAppStore.getState().beginEditingTurn('chat-1', 'run-3', 'Original third prompt')

    await expect(useAppStore.getState().rewindSession('chat-1', 'run-3')).resolves.toBe(false)

    expect(rewind).not.toHaveBeenCalled()
    expect(useAppStore.getState().error).toBe(message)
    expect(useAppStore.getState().editingTurn['chat-1']).toMatchObject({ runId: 'run-3' })
  })

  it('surfaces the server refusal without the IPC prefix and keeps edit mode for a retry', async () => {
    seeded()
    const rewind = vi.fn().mockRejectedValue(new Error(
      "Error invoking remote method 'sessions:rewind': Error: Wait for the active turn to finish."
    ))
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sessions: { rewind } } as unknown as AgentsDockAPI })
    useAppStore.getState().beginEditingTurn('chat-1', 'run-3', 'Original third prompt')

    await expect(useAppStore.getState().rewindSession('chat-1', 'run-3')).resolves.toBe(false)

    expect(useAppStore.getState().error).toBe('Wait for the active turn to finish.')
    expect(useAppStore.getState().editingTurn['chat-1']).toMatchObject({ runId: 'run-3' })
    expect(useAppStore.getState().snapshots['chat-1'].events).toHaveLength(5)
  })

  it('refuses an incomplete rewind response without from_seq/through_seq so edit-turn never appends silently', async () => {
    seeded()
    const rewind = vi.fn().mockResolvedValue({ ok: true, deleted: 3, session: sessionFor('chat-1') })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sessions: { rewind } } as unknown as AgentsDockAPI })
    useAppStore.getState().beginEditingTurn('chat-1', 'run-3', 'Original third prompt')

    await expect(useAppStore.getState().rewindSession('chat-1', 'run-3')).resolves.toBe(false)

    expect(useAppStore.getState().error).toMatch(/incomplete rewind response/i)
    expect(useAppStore.getState().editingTurn['chat-1']).toMatchObject({ runId: 'run-3' })
    expect(useAppStore.getState().snapshots['chat-1'].events).toHaveLength(5)
  })

  it('restores the checkpoint against the current git revision, refreshes the changes panel, then rewinds', async () => {
    seeded()
    const calls: string[] = []
    const status = vi.fn(async () => { calls.push('status'); return gitStatus('r'.repeat(64)) })
    const restoreCheckpoint = vi.fn(async () => { calls.push('restore'); return gitStatus('s'.repeat(64)) })
    const rewind = vi.fn(async () => {
      calls.push('rewind')
      return { ok: true, from_seq: 3, through_seq: 5, removed_events: 3, provider_rewind: 'codex_rollback', session: sessionFor('chat-1') }
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { rewind, restoreCheckpoint }, workspaceGit: { status } } as unknown as AgentsDockAPI
    })
    const changed = vi.fn()
    window.addEventListener('agentsdock:workspace-git-changed', changed)
    try {
      const attachment = { id: 'third-file', session_id: 'chat-1', kind: 'upload', filename: 'third-file.png', size: 1, content_type: 'image/png', created_at: '2026-10-03T00:00:00Z' } as unknown as AgentFile
      await expect(useAppStore.getState().restoreCheckpoint('chat-1', 'run-3', [attachment])).resolves.toBe(true)
      expect(useAppStore.getState().uploadsBySession['chat-1'].map(file => file.id)).toEqual(['third-file'])
    } finally {
      window.removeEventListener('agentsdock:workspace-git-changed', changed)
    }

    expect(calls).toEqual(['status', 'restore', 'rewind'])
    expect(status).toHaveBeenCalledWith({ profileId: 'local', profileGeneration: 1, serverIdentity: null }, 'chat-1')
    expect(restoreCheckpoint).toHaveBeenCalledExactlyOnceWith('chat-1', 'run-3', 'r'.repeat(64))
    expect(changed).toHaveBeenCalledOnce()
    expect((changed.mock.calls[0][0] as CustomEvent<string>).detail).toBe('chat-1')
    expect(useAppStore.getState().snapshots['chat-1'].events.map(event => event.seq)).toEqual([1, 2])
  })
})

describe('snapshot file isolation', () => {
  it('removes explicit foreign file ownership without collapsing a paginated total', () => {
    const local: AgentFile = { id: 'local', session_id: 'chat-1', filename: 'local.txt' }
    const foreign: AgentFile = { id: 'foreign', session_id: 'other-chat', filename: 'foreign.txt' }
    const current = snapshot('chat-1', [
      event('artifact_created', { artifact: local }),
      event('artifact_created', { id: 'foreign-event', seq: 2, artifact: foreign })
    ])
    current.files = [local, foreign]
    current.filesTotal = 20

    const result = cacheSnapshot({}, 'chat-1', current, 'chat-1')['chat-1']

    expect(result.files).toEqual([local])
    expect(result.filesTotal).toBe(19)
    expect(result.events).toHaveLength(1)
    expect(result.events[0].artifact).toBe(local)
  })
})

describe('session refresh identity', () => {
  it('reuses unchanged session objects and the containing array', () => {
    const previous = [sessionFor('chat-a'), sessionFor('chat-b')]
    const identical = previous.map(session => ({ ...session }))
    const reconciled = reconcileSessions(previous, identical)

    expect(reconciled).toBe(previous)
    expect(reconciled[0]).toBe(previous[0])
    expect(reconciled[1]).toBe(previous[1])
  })

  it('replaces only sessions whose server metadata changed', () => {
    const previous = [sessionFor('chat-a'), sessionFor('chat-b')]
    const reconciled = reconcileSessions(previous, [
      { ...previous[0] },
      { ...previous[1], title: 'Updated B' }
    ])

    expect(reconciled).not.toBe(previous)
    expect(reconciled[0]).toBe(previous[0])
    expect(reconciled[1]).not.toBe(previous[1])
    expect(reconciled[1].title).toBe('Updated B')
  })
})

describe('session permission updates', () => {
  it.each<Partial<Session>>([
    { provider_jobs_access: 'read_only' },
    { gemini_permission_mode: 'plan' }
  ])('passes the selected permission through to the server: %o', async patch => {
    const session = { ...sessionFor('chat-1'), provider_jobs_access: 'full' as const }
    const update = vi.fn().mockImplementation(async (_sessionId: string, patch: Partial<Session>) => ({
      ...session,
      ...Object.fromEntries(Object.entries(patch).filter(([, value]) => value !== undefined))
    }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local',
      profileGeneration: 1,
      switchingProfileId: null,
      sessions: [session],
      error: null
    })

    await useAppStore.getState().updateSession('chat-1', patch)

    expect(update).toHaveBeenCalledWith('chat-1', patch)
    expect(useAppStore.getState().sessions[0]).toMatchObject(patch)
  })
})

describe('server shortcut navigation', () => {
  const realSwitchServer = useAppStore.getState().switchServer
  const realSelectAdjacent = useAppStore.getState().selectAdjacent
  const realRequestNewChat = useAppStore.getState().requestNewChat
  const alpha = { id: 'alpha', name: 'Alpha' } as PublicServerProfile
  const beta = { id: 'beta', name: 'Beta' } as PublicServerProfile
  const gamma = { id: 'gamma', name: 'Gamma' } as PublicServerProfile
  afterEach(() => useAppStore.setState({
    switchServer: realSwitchServer,
    selectAdjacent: realSelectAdjacent,
    requestNewChat: realRequestNewChat,
    switchingProfileId: null,
    error: null,
    modals: { settings: false, newChat: false, resume: false, folder: false, digest: false, job: false, search: false, review: false, importChats: false }
  }))

  it('cycles in saved order and wraps around', async () => {
    const switchServer = vi.fn().mockResolvedValue(true)
    useAppStore.setState({ profiles: [beta, alpha, gamma], activeProfileId: 'gamma', switchingProfileId: null, modals: { settings: false, newChat: false, resume: false, folder: false, digest: false, job: false, search: false, review: false, importChats: false }, switchServer })

    await useAppStore.getState().selectAdjacentServer(1)

    expect(switchServer).toHaveBeenCalledWith('beta')
  })

  it('routes the native menu shortcut through the same guarded action', async () => {
    const switchServer = vi.fn().mockResolvedValue(true)
    useAppStore.setState({ profiles: [alpha, beta], activeProfileId: 'alpha', switchingProfileId: null, modals: { settings: false, newChat: false, resume: false, folder: false, digest: false, job: false, search: false, review: false, importChats: false }, switchServer })

    handleMenuCommand('next-server', useAppStore.getState, value => useAppStore.setState(value))
    await vi.waitFor(() => expect(switchServer).toHaveBeenCalledWith('beta'))
  })

  it('routes app settings and update commands without stacking server settings', () => {
    const check = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { updates: { check } } as unknown as AgentsDockAPI
    })
    const selectSection = vi.fn()
    window.addEventListener('agentsdock:app-settings-section', selectSection)
    useAppStore.getState().setModal('settings', true)

    handleMenuCommand('settings', useAppStore.getState, value => useAppStore.setState(value))
    expect(useAppStore.getState().modals).toMatchObject({ settings: false, appSettings: true })

    useAppStore.getState().setModal('settings', true)
    handleMenuCommand('check-update', useAppStore.getState, value => useAppStore.setState(value))
    window.removeEventListener('agentsdock:app-settings-section', selectSection)

    expect(useAppStore.getState().modals).toMatchObject({ settings: false, appSettings: true })
    expect(selectSection).toHaveBeenCalledWith(expect.objectContaining({ detail: 'updates' }))
    expect(check).toHaveBeenCalledOnce()
  })

  it('applies an exact native-menu chat font size from the expanded size list', () => {
    expect(CHAT_FONT_SIZES).toEqual([13, 14, 15, 16, 18, 20, 22, 24])
    handleMenuCommand('chat-font-size:24', useAppStore.getState, value => useAppStore.setState(value))

    expect(document.documentElement.style.getPropertyValue('--chat-font-size')).toBe('24px')
    expect(localStorage.getItem('agentsdock:chat-font-size')).toBe('24')
  })

  it('routes Open Workspace File to the editor without opening chat search', () => {
    const openWorkspaceFile = vi.fn()
    window.addEventListener('agentsdock:open-workspace-file', openWorkspaceFile)

    handleMenuCommand('open-workspace-file', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:open-workspace-file', openWorkspaceFile)
    expect(openWorkspaceFile).toHaveBeenCalledOnce()
    expect(useAppStore.getState().modals.search).toBe(false)
  })

  it('lets the focused workspace toggle Cmd+O without dispatching a second open', () => {
    const activeSurfaceQuickOpen = vi.fn((event: globalThis.Event) => event.preventDefault())
    const openWorkspaceFile = vi.fn()
    window.addEventListener('agentsdock:quick-open-active-surface', activeSurfaceQuickOpen)
    window.addEventListener('agentsdock:open-workspace-file', openWorkspaceFile)

    handleMenuCommand('open-workspace-file', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:quick-open-active-surface', activeSurfaceQuickOpen)
    window.removeEventListener('agentsdock:open-workspace-file', openWorkspaceFile)
    expect(activeSurfaceQuickOpen).toHaveBeenCalledOnce()
    expect(openWorkspaceFile).not.toHaveBeenCalled()
  })

  it('routes Cmd+P straight to chat search even when a workspace offers contextual quick open', () => {
    const activeSurfaceQuickOpen = vi.fn((event: globalThis.Event) => event.preventDefault())
    window.addEventListener('agentsdock:quick-open-active-surface', activeSurfaceQuickOpen)

    handleMenuCommand('find-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:quick-open-active-surface', activeSurfaceQuickOpen)
    expect(activeSurfaceQuickOpen).not.toHaveBeenCalled()
    expect(useAppStore.getState().modals.search).toBe(true)
  })

  it('opens Rename Chat for the selected chat on Cmd+R and does nothing without one', () => {
    const renameChat = vi.fn()
    window.addEventListener('agentsdock:rename-chat', renameChat)
    const session = { id: 'chat-a', title: 'Draft', backend: 'claude' as const }
    useAppStore.setState({ sessions: [session], selectedSessionId: 'chat-a' })
    handleMenuCommand('rename-chat', useAppStore.getState, value => useAppStore.setState(value))
    useAppStore.setState({ selectedSessionId: null })
    handleMenuCommand('rename-chat', useAppStore.getState, value => useAppStore.setState(value))
    // An open dialog (Rename itself included) keeps its input.
    useAppStore.setState({ selectedSessionId: 'chat-a' })
    const dialog = document.createElement('div')
    dialog.setAttribute('role', 'dialog')
    dialog.dataset.state = 'open'
    document.body.append(dialog)
    handleMenuCommand('rename-chat', useAppStore.getState, value => useAppStore.setState(value))
    dialog.remove()

    window.removeEventListener('agentsdock:rename-chat', renameChat)
    expect(renameChat).toHaveBeenCalledOnce()
    expect((renameChat.mock.calls[0][0] as CustomEvent).detail).toEqual(session)
  })

  it('renames the browser or terminal tab in front on Cmd+R, not the chat behind it', () => {
    const renameChat = vi.fn()
    const renameSurface = vi.fn()
    window.addEventListener('agentsdock:rename-chat', renameChat)
    window.addEventListener('agentsdock:rename-surface', renameSurface)
    const surface = { id: 'surface-a', kind: 'terminal' as const, name: null, folder: '', cwd: null, url: null, page_title: null, created_at: '', updated_at: '' }
    useAppStore.setState({
      sessions: [{ id: 'chat-a', title: 'Draft', backend: 'claude' as const }],
      selectedSessionId: 'chat-a',
      surfaces: [surface],
      selectedSurfaceId: 'surface-a'
    })
    handleMenuCommand('rename-chat', useAppStore.getState, value => useAppStore.setState(value))
    // A stale tab id (its surface already gone) falls back to the chat that is actually shown.
    useAppStore.setState({ surfaces: [] })
    handleMenuCommand('rename-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:rename-chat', renameChat)
    window.removeEventListener('agentsdock:rename-surface', renameSurface)
    useAppStore.setState({ surfaces: [], selectedSurfaceId: null })
    expect(renameSurface).toHaveBeenCalledOnce()
    expect((renameSurface.mock.calls[0][0] as CustomEvent).detail).toEqual({ surfaceId: 'surface-a' })
    expect(renameChat).toHaveBeenCalledOnce()
  })

  it('keeps an open chat search open and asks it to restore focus', () => {
    const focusChatSwitcher = vi.fn()
    window.addEventListener('agentsdock:focus-chat-switcher', focusChatSwitcher)
    useAppStore.setState(state => ({ modals: { ...state.modals, search: true } }))

    handleMenuCommand('find-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:focus-chat-switcher', focusChatSwitcher)
    expect(useAppStore.getState().modals.search).toBe(true)
    expect(focusChatSwitcher).toHaveBeenCalledOnce()
  })

  it('replaces an open workspace file picker with chat search', () => {
    const picker = document.createElement('div')
    picker.className = 'workspace-editor-palette'
    picker.setAttribute('aria-modal', 'true')
    document.body.appendChild(picker)
    const dismiss = vi.fn(() => picker.remove())
    window.addEventListener('agentsdock:dismiss-workspace-file-picker', dismiss)

    handleMenuCommand('find-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:dismiss-workspace-file-picker', dismiss)
    expect(dismiss).toHaveBeenCalledOnce()
    expect(useAppStore.getState().modals.search).toBe(true)
    expect(picker).not.toBeInTheDocument()
  })

  it('does not stack chat search over another blocking modal', () => {
    const modal = document.createElement('div')
    modal.setAttribute('aria-modal', 'true')
    document.body.appendChild(modal)

    handleMenuCommand('find-chat', useAppStore.getState, value => useAppStore.setState(value))

    modal.remove()
    expect(useAppStore.getState().modals.search).toBe(false)
  })

  it('routes native Edit-menu undo and redo to the active editing surface', () => {
    const editHistory = vi.fn((event: globalThis.Event) => event.preventDefault())
    window.addEventListener('agentsdock:edit-history', editHistory)

    handleMenuCommand('undo', useAppStore.getState, value => useAppStore.setState(value))
    handleMenuCommand('redo', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:edit-history', editHistory)
    expect(editHistory).toHaveBeenCalledTimes(2)
    expect(editHistory).toHaveBeenNthCalledWith(1, expect.objectContaining({
      detail: { direction: 'undo' }
    }))
    expect(editHistory).toHaveBeenNthCalledWith(2, expect.objectContaining({
      detail: { direction: 'redo' }
    }))
  })

  it('routes New to the active surface before falling back to New Chat', () => {
    const requestNewChat = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({ requestNewChat })
    const activeSurfaceNew = vi.fn((event: globalThis.Event) => event.preventDefault())
    window.addEventListener('agentsdock:new-active-surface', activeSurfaceNew)

    handleMenuCommand('new-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:new-active-surface', activeSurfaceNew)
    expect(activeSurfaceNew).toHaveBeenCalledOnce()
    expect(requestNewChat).not.toHaveBeenCalled()
  })

  it('requests a chat when no active surface handles New', () => {
    const requestNewChat = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({ requestNewChat })
    handleMenuCommand('new-chat', useAppStore.getState, value => useAppStore.setState(value))

    expect(requestNewChat).toHaveBeenCalledOnce()
  })

  it('routes native workspace-tab navigation without switching chats', () => {
    const navigate = vi.fn()
    const selectAdjacent = vi.fn()
    useAppStore.setState({ selectAdjacent })
    window.addEventListener('agentsdock:navigate-workspace-tab', navigate)

    handleMenuCommand('next-workspace-tab', useAppStore.getState, value => useAppStore.setState(value))
    handleMenuCommand('previous-workspace-tab', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:navigate-workspace-tab', navigate)
    expect(selectAdjacent).not.toHaveBeenCalled()
    expect(navigate).toHaveBeenNthCalledWith(1, expect.objectContaining({ detail: { direction: 1 } }))
    expect(navigate).toHaveBeenNthCalledWith(2, expect.objectContaining({ detail: { direction: -1 } }))
  })

  it('routes Find to the active surface before falling back to chat', () => {
    const activeSurfaceFind = vi.fn((event: globalThis.Event) => event.preventDefault())
    const chatFind = vi.fn()
    window.addEventListener('agentsdock:find-active-surface', activeSurfaceFind)
    window.addEventListener('agentsdock:find-in-chat', chatFind)

    handleMenuCommand('find-in-current-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:find-active-surface', activeSurfaceFind)
    window.removeEventListener('agentsdock:find-in-chat', chatFind)
    expect(activeSurfaceFind).toHaveBeenCalledOnce()
    expect(chatFind).not.toHaveBeenCalled()
  })

  it('falls back to chat Find when no active surface handles it', () => {
    const chatFind = vi.fn()
    window.addEventListener('agentsdock:find-in-chat', chatFind)

    handleMenuCommand('find-in-current-chat', useAppStore.getState, value => useAppStore.setState(value))

    window.removeEventListener('agentsdock:find-in-chat', chatFind)
    expect(chatFind).toHaveBeenCalledOnce()
  })

  it('keeps an Attach Files picker targeted at the chat that opened it', async () => {
    const chosen = deferred<NativeFileRef[]>()
    const attachPathsForSession = vi.fn().mockResolvedValue(undefined)
    const realAttachPathsForSession = useAppStore.getState().attachPathsForSession
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { choose: vi.fn(() => chosen.promise) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')],
      chatPanes: { primary: 'chat-a', secondary: 'chat-b' }, focusedChatPane: 'primary', selectedSessionId: 'chat-a',
      attachPathsForSession
    })

    handleMenuCommand('attach-files', useAppStore.getState, value => useAppStore.setState(value))
    useAppStore.getState().focusChatPane('secondary')
    const file = { path: '/tmp/report.txt', name: 'report.txt' }
    chosen.resolve([file])
    await settleMicrotasks()

    expect(attachPathsForSession).toHaveBeenCalledWith('chat-a', [file])
    expect(attachPathsForSession).not.toHaveBeenCalledWith('chat-b', expect.anything())
    useAppStore.setState({ attachPathsForSession: realAttachPathsForSession })
  })

  it.each(['closed', 'archived'] as const)('cancels an Attach Files picker when its chat is %s', async disposition => {
    const chosen = deferred<NativeFileRef[]>()
    const attachPathsForSession = vi.fn().mockResolvedValue(undefined)
    const realAttachPathsForSession = useAppStore.getState().attachPathsForSession
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { choose: vi.fn(() => chosen.promise) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')],
      chatPanes: { primary: 'chat-a', secondary: 'chat-b' }, focusedChatPane: 'primary', selectedSessionId: 'chat-a',
      attachPathsForSession
    })

    handleMenuCommand('attach-files', useAppStore.getState, value => useAppStore.setState(value))
    if (disposition === 'closed') {
      useAppStore.setState({ chatPanes: { primary: 'chat-b', secondary: null }, focusedChatPane: 'primary', selectedSessionId: 'chat-b' })
    } else {
      useAppStore.setState({ sessions: [{ ...sessionFor('chat-a'), archived: true }, sessionFor('chat-b')] })
    }
    chosen.resolve([{ path: '/tmp/report.txt', name: 'report.txt' }])
    await settleMicrotasks()

    expect(attachPathsForSession).not.toHaveBeenCalled()
    useAppStore.setState({ attachPathsForSession: realAttachPathsForSession })
  })

  it('contains a rejected Attach Files picker after a profile switch', async () => {
    const chosen = deferred<NativeFileRef[]>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { choose: vi.fn(() => chosen.promise) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null, error: null,
      sessions: [sessionFor('chat-a')],
      chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary', selectedSessionId: 'chat-a'
    })

    handleMenuCommand('attach-files', useAppStore.getState, value => useAppStore.setState(value))
    useAppStore.setState({ activeProfileId: 'remote', profileGeneration: 2, selectedSessionId: null })
    chosen.reject(new Error('The picker belongs to a retired profile.'))
    await settleMicrotasks()

    expect(useAppStore.getState().error).toBeNull()
  })

  it('does not interrupt another switch or an open dialog', async () => {
    const switchServer = vi.fn().mockResolvedValue(true)
    useAppStore.setState({ profiles: [alpha, beta], activeProfileId: 'alpha', switchingProfileId: 'beta', switchServer })
    await useAppStore.getState().selectAdjacentServer(1)
    expect(switchServer).not.toHaveBeenCalled()

    useAppStore.setState({ switchingProfileId: null, modals: { settings: true, newChat: false, resume: false, folder: false, digest: false, job: false, search: false, review: false, importChats: false } })
    await useAppStore.getState().selectAdjacentServer(1)
    expect(switchServer).not.toHaveBeenCalled()
  })

  it('surfaces a failed shortcut switch without rejecting globally', async () => {
    const switchServer = vi.fn().mockRejectedValue(new Error('Beta is offline'))
    useAppStore.setState({ profiles: [alpha, beta], activeProfileId: 'alpha', switchingProfileId: null, error: null, modals: { settings: false, newChat: false, resume: false, folder: false, digest: false, job: false, search: false, review: false, importChats: false }, switchServer })

    await expect(useAppStore.getState().selectAdjacentServer(1)).resolves.toBeUndefined()

    expect(useAppStore.getState().error).toBe('Beta is offline')
  })
})

describe('instant new chat defaults', () => {
  const requestNewChat = useAppStore.getState().requestNewChat
  const refreshSessions = useAppStore.getState().refreshSessions
  const selectSession = useAppStore.getState().selectSession
  const profile: PublicServerProfile = {
    id: 'quick-chat-profile',
    name: 'Quick chat',
    serverUrl: 'http://127.0.0.1:7850',
    serverIdentity: 'quick-chat-server',
    hasAccessToken: true,
    serverSetupComplete: true,
    connectionState: 'online',
    cachedUnreadCount: 0
  }
  const closedModals = { settings: false, appSettings: false, newChat: false, resume: false, folder: false, digest: false, job: false, search: false, review: false, importChats: false }

  afterEach(() => useAppStore.setState({
    requestNewChat,
    refreshSessions,
    selectSession,
    creatingChat: false,
    error: null,
    modals: closedModals
  }))

  it.each([true, false])('preserves custom Codex defaults and fails closed when readiness is %s', async ready => {
    const stored = { version: 1, folder: 'Saved', cwd: '/work/saved', backend: 'codex', codex_provider: 'custom', model: 'gpt-6-astra', effort: null }
    const create = vi.fn().mockResolvedValue({ id: 'custom-created', title: 'New chat', ...stored })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      native: { analyticsDisabled: true }, preferences: { getScoped: vi.fn().mockResolvedValue(stored), setScoped: vi.fn().mockResolvedValue(undefined) }, sessions: { create }
    } as unknown as AgentsDockAPI })
    useAppStore.setState({ requestNewChat, profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [], selectedSessionId: null, folderOrder: [], creatingChat: false, modals: closedModals,
      health: { ok: true, capabilities: { codex_provider_v1: { per_chat: true, per_chat_models: true } } },
      runtimeCatalog: { backends: { codex: { models: [], efforts: [], custom_provider: {
        configured: ready, available: ready, model: ready ? 'gpt-6-astra' : null, base_url: ready ? 'https://inference.example/v1' : null
      } } } }, refreshSessions: vi.fn().mockResolvedValue(undefined), selectSession: vi.fn().mockResolvedValue(undefined)
    })
    await useAppStore.getState().requestNewChat()
    if (ready) expect(create).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ backend: 'codex', codex_provider: 'custom', model: 'gpt-6-astra' }))
    else {
      expect(create).not.toHaveBeenCalled()
      expect(useAppStore.getState().modals.newChat).toBe(true)
    }
  })

  it('opens the chooser for the first chat in an empty workspace', async () => {
    const create = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        native: { analyticsDisabled: true },
        preferences: { getScoped: vi.fn().mockResolvedValue(null) },
        sessions: { create }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      requestNewChat,
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [], selectedSessionId: null, folderOrder: [], health: { ok: true }, runtimeCatalog: null,
      creatingChat: false, modals: closedModals
    })

    await useAppStore.getState().requestNewChat()

    expect(create).not.toHaveBeenCalled()
    expect(useAppStore.getState().modals.newChat).toBe(true)
    expect(useAppStore.getState().creatingChat).toBe(false)
  })

  it.each(['create', 'fork'])('opens a confirmed %s before the list returns without refreshing the previous panes', async action => {
    const previous = useAppStore.getState()
    const source = sessionFor('source')
    const other = sessionFor('other')
    const created = sessionFor('new-id')
    const list = deferred<Session[]>()
    const listStarted = deferred<void>()
    const open = vi.fn(async (id: string) => snapshot(id, [eventFor(id, 1)]))
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sessions: { [action]: async () => created, list: () => { listStarted.resolve(); return list.promise } },
      preferences: { getScoped: async () => null, setScoped: async () => undefined },
      timeline: { cached: async () => null, open, unsubscribe: async () => undefined }
    } as unknown as AgentsDockAPI })
    useAppStore.setState({
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [source, other], selectedSessionId: source.id, chatPanes: { primary: source.id, secondary: other.id },
      focusedChatPane: 'primary', snapshots: {}, creatingChat: false, health: { ok: true }, runtimeCatalog: null,
      activeSessionIds: new Set(), turnAdmissionTokens: {}, requestNewChat, selectSession, refreshSessions
    })
    try {
      const state = useAppStore.getState()
      const pending = action === 'create' ? state.requestNewChat() : state.forkSession(source.id)
      await listStarted.promise
      const panesBeforeList = useAppStore.getState().chatPanes
      list.resolve([source, created, other])
      await pending
      await settleMicrotasks()
      expect(panesBeforeList).toEqual({ primary: created.id, secondary: other.id })
      expect(useAppStore.getState().sessions).toEqual([source, created, other])
      expect(open.mock.calls.map(([id]) => id)).toEqual([created.id])

      await useAppStore.getState().refreshSessions()
      expect(open.mock.calls.map(([id]) => id)).toEqual([created.id, created.id, other.id])
    } finally {
      useAppStore.setState(previous)
    }
  })

  it('ignores an older list that would remove a newer chat or undo its live title', async () => {
    const first = sessionFor('first')
    const second = sessionFor('second')
    const renamed = { ...first, title: 'Live title' }
    const older = deferred<Session[]>()
    const newer = deferred<Session[]>()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sessions: { list: vi.fn().mockReturnValueOnce(older.promise).mockReturnValueOnce(newer.promise) }
    } as unknown as AgentsDockAPI })
    useAppStore.setState({ sessions: [], switchingProfileId: null })
    const pendingFirst = refreshSessions(first)
    const pendingSecond = refreshSessions(second)
    newer.resolve([renamed, second])
    await pendingSecond
    older.resolve([first])
    await pendingFirst
    expect(useAppStore.getState().sessions).toEqual([renamed, second])
  })

  it('keeps the newer chat summary and timeline error when a background list fails', async () => {
    const created = sessionFor('confirmed')
    const live = { ...created, title: 'Already renamed' }
    const list = deferred<Session[]>()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sessions: { list: () => list.promise }
    } as unknown as AgentsDockAPI })
    useAppStore.setState({ sessions: [live], switchingProfileId: null })
    const pending = refreshSessions(created)
    useAppStore.getState().setError('Could not load this chat')
    list.reject(new Error('List failed'))
    await pending
    expect(useAppStore.getState().sessions).toEqual([live])
    expect(useAppStore.getState().error).toBe('Could not load this chat')
  })

  it('creates once from the last-opened chat location and saved runtime defaults', async () => {
    const stored = { version: 1, folder: 'Saved', cwd: '/work/saved', backend: 'claude', model: 'claude-sonnet', effort: 'high' }
    const created = deferred<Session>()
    const create = vi.fn(() => created.promise)
    const setScoped = vi.fn().mockResolvedValue(undefined)
    const refresh = vi.fn().mockResolvedValue(undefined)
    const select = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        native: { analyticsDisabled: true },
        preferences: { getScoped: vi.fn().mockResolvedValue(stored), setScoped },
        sessions: { create }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      requestNewChat,
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [{ id: 'older', title: 'Older chat', folder: 'Older', cwd: '/work/older', backend: 'codex', model: 'gpt-old' }],
      selectedSessionId: 'older', folderOrder: ['Older', 'Fresh'], health: { ok: true }, runtimeCatalog: null,
      refreshSessions: refresh, selectSession: select, creatingChat: false, modals: closedModals
    })

    const first = useAppStore.getState().requestNewChat()
    const duplicate = useAppStore.getState().requestNewChat()
    await vi.waitFor(() => expect(create).toHaveBeenCalledOnce())
    expect(create).toHaveBeenCalledWith(expect.objectContaining({
      title: 'New chat', folder: 'Older', cwd: '/work/older', backend: 'claude', model: 'claude-sonnet', effort: 'high'
    }))
    created.resolve({ id: 'created', title: 'New chat', folder: 'Older', cwd: '/work/older', backend: 'claude', model: 'claude-sonnet', effort: 'high' })
    await Promise.all([first, duplicate])

    expect(setScoped).toHaveBeenCalledWith(expect.objectContaining({ profileId: profile.id, serverIdentity: profile.serverIdentity }), 'newChatDefaults:v1', expect.objectContaining({ folder: 'Older', cwd: '/work/older', backend: 'claude', model: 'claude-sonnet' }))
    expect(setScoped).toHaveBeenCalledWith(
      expect.objectContaining({ profileId: profile.id, serverIdentity: profile.serverIdentity }),
      'directChatPlaceholder:v1:created',
      { version: 1, fingerprint: expect.any(String) }
    )
    expect(refresh).toHaveBeenCalledOnce()
    expect(select).toHaveBeenCalledWith('created')
    expect(useAppStore.getState().creatingChat).toBe(false)
  })

  it('uses the last-opened chat folder and working directory ahead of saved location defaults', async () => {
    const stored = { version: 1, folder: 'Older', cwd: '/work/older', backend: 'claude', model: 'claude-sonnet', effort: 'high' }
    const setScoped = vi.fn().mockResolvedValue(undefined)
    const create = vi.fn().mockResolvedValue({
      id: 'created', title: 'New chat', folder: 'Research', cwd: '/work/research', backend: 'claude', model: 'claude-sonnet', effort: 'high'
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        native: { analyticsDisabled: true },
        preferences: { getScoped: vi.fn().mockResolvedValue(stored), setScoped },
        sessions: { create }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      requestNewChat,
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [{ id: 'selected', title: 'Selected chat', folder: 'Research', cwd: '/work/research', backend: 'codex', model: 'gpt-current' }],
      selectedSessionId: 'selected', folderOrder: ['Older', 'Research'], health: { ok: true }, runtimeCatalog: null,
      refreshSessions: vi.fn().mockResolvedValue(undefined), selectSession: vi.fn().mockResolvedValue(undefined),
      creatingChat: false, modals: closedModals
    })

    await useAppStore.getState().requestNewChat()

    expect(create).toHaveBeenCalledWith(expect.objectContaining({
      folder: 'Research', cwd: '/work/research', backend: 'claude', model: 'claude-sonnet', effort: 'high'
    }))
    expect(setScoped).toHaveBeenCalledWith(
      expect.objectContaining({ profileId: profile.id, serverIdentity: profile.serverIdentity }),
      'newChatDefaults:v1',
      expect.objectContaining({ folder: 'Research', cwd: '/work/research', backend: 'claude', model: 'claude-sonnet', effort: 'high' })
    )
  })

  it('keeps the location from the chat that was open when creation started', async () => {
    const stored = deferred<unknown>()
    const create = vi.fn().mockResolvedValue({
      id: 'created', title: 'New chat', folder: 'First', cwd: '/work/first', backend: 'claude', model: 'claude-sonnet', effort: 'high'
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        native: { analyticsDisabled: true },
        preferences: { getScoped: vi.fn(() => stored.promise), setScoped: vi.fn().mockResolvedValue(undefined) },
        sessions: { create }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      requestNewChat,
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [
        { id: 'first', title: 'First chat', folder: 'First', cwd: '/work/first', backend: 'codex' },
        { id: 'second', title: 'Second chat', folder: 'Second', cwd: '/work/second', backend: 'codex' }
      ],
      selectedSessionId: 'first', folderOrder: ['First', 'Second'], health: { ok: true }, runtimeCatalog: null,
      refreshSessions: vi.fn().mockResolvedValue(undefined), selectSession: vi.fn().mockResolvedValue(undefined),
      creatingChat: false, modals: closedModals
    })

    const request = useAppStore.getState().requestNewChat()
    useAppStore.setState({ selectedSessionId: 'second' })
    stored.resolve({ version: 1, folder: 'Saved', cwd: '/work/saved', backend: 'claude', model: 'claude-sonnet', effort: 'high' })
    await request

    expect(create).toHaveBeenCalledWith(expect.objectContaining({ folder: 'First', cwd: '/work/first' }))
  })

  it('falls back to the chooser when persisted runtime defaults are stale', async () => {
    const create = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        native: { analyticsDisabled: true },
        preferences: { getScoped: vi.fn().mockResolvedValue({ version: 1, folder: 'General', cwd: '/work', backend: 'cursor', model: 'auto', effort: null }) },
        sessions: { create }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      requestNewChat,
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [{ id: 'chat', title: 'Existing', folder: 'General', backend: 'codex' }],
      selectedSessionId: 'chat', folderOrder: ['General'], health: { ok: true, capabilities: {} }, runtimeCatalog: null,
      creatingChat: false, modals: closedModals
    })

    await useAppStore.getState().requestNewChat()

    expect(create).not.toHaveBeenCalled()
    expect(useAppStore.getState().modals.newChat).toBe(true)
  })
})

describe('folder deletion', () => {
  it('moves every matching chat to General before removing the folder preference', async () => {
    const update = vi.fn(async (sessionId: string) => ({ ...sessionFor(sessionId), folder: 'General' }))
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        sessions: { update, list: vi.fn().mockResolvedValue([]) },
        preferences: { set: setPreference }
      } as unknown as AgentsDockAPI
    })
    const research = { ...sessionFor('research'), folder: 'Research' }
    const pinned = { ...sessionFor('pinned'), folder: 'Research', pinned: true }
    const general = { ...sessionFor('general'), folder: 'General' }
    useAppStore.setState({
      sessions: [research, pinned, general],
      snapshots: { research: snapshot('research', []) },
      folderOrder: ['Research', 'General'],
      collapsedFolders: new Set(['Research'])
    })

    await useAppStore.getState().deleteFolder('Research')

    expect(update).toHaveBeenCalledTimes(2)
    expect(update).toHaveBeenCalledWith('research', { folder: 'General' })
    expect(update).toHaveBeenCalledWith('pinned', { folder: 'General' })
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['General', 'General', 'General'])
    expect(useAppStore.getState().snapshots.research.session.folder).toBe('General')
    expect(useAppStore.getState().folderOrder).toEqual(['General'])
    expect(useAppStore.getState().collapsedFolders.has('Research')).toBe(false)
    expect(setPreference).toHaveBeenCalledWith('folderOrder', ['General'])
    expect(setPreference).toHaveBeenCalledWith('collapsedFolders', [])
  })

  it('deletes a subfolder with its subfolders and sends their chats to its parent', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: vi.fn().mockResolvedValue(undefined) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [
        { ...sessionFor('papers'), folder: 'Work/Papers' },
        { ...sessionFor('old'), folder: 'Work/Papers/2026' },
        { ...sessionFor('papershop'), folder: 'Work/Papershop' },
        { ...sessionFor('general'), folder: 'General' }
      ],
      snapshots: {},
      folderOrder: ['Work', 'Work/Papers', 'Work/Papers/2026', 'Work/Papershop', 'General'],
      collapsedFolders: new Set(['Work/Papers/2026', 'Work/Papershop']),
      error: null
    })

    await useAppStore.getState().deleteFolder('Work/Papers')

    expect(update.mock.calls).toEqual([['papers', { folder: 'Work' }], ['old', { folder: 'Work' }]])
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['Work', 'Work', 'Work/Papershop', 'General'])
    expect(useAppStore.getState().folderOrder).toEqual(['Work', 'Work/Papershop', 'General'])
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Work/Papershop'])
  })

  it('sends the chats to the parent as the list spells it, and keeps a parent this device\'s own order lists only in the deleted path', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [{ ...sessionFor('spaced'), folder: 'Lab / Runs' }, { ...sessionFor('old'), folder: 'Lab/Runs/Old' }],
      snapshots: {},
      folderOrder: ['Work/Papers', 'Lab / Runs', 'Lab/Runs/Old', 'General'],
      sharedFolderOrder: false,
      collapsedFolders: new Set(),
      error: null
    })

    await useAppStore.getState().deleteFolder('Lab/Runs/Old')
    // Not to "Lab/Runs", which would be a second folder beside the one stored as "Lab / Runs".
    expect(update.mock.calls).toEqual([['old', { folder: 'Lab / Runs' }]])

    await useAppStore.getState().deleteFolder('Work/Papers')
    // Work stays where it was, before Lab.
    expect(useAppStore.getState().folderOrder).toEqual(['Work', 'Lab', 'Lab / Runs', 'General'])
  })

  it('deletes a top-level folder with its subfolders and sends their chats to the first folder outside it', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: vi.fn().mockResolvedValue(undefined) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [{ ...sessionFor('work'), folder: 'Work' }, { ...sessionFor('papers'), folder: 'Work/Papers' }, { ...sessionFor('lab'), folder: 'Lab' }],
      snapshots: {},
      folderOrder: ['Work', 'Work/Papers', 'Lab'],
      collapsedFolders: new Set(),
      error: null
    })

    await useAppStore.getState().deleteFolder('Work')

    // Not to Work/Papers, the next folder in the list: it is deleted too.
    expect(update.mock.calls).toEqual([['work', { folder: 'Lab' }], ['papers', { folder: 'Lab' }]])
    expect(useAppStore.getState().folderOrder).toEqual(['Lab'])
  })

  it('deletes General by moving its chats, including chats without a folder, to the first other folder', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [{ ...sessionFor('general'), folder: 'General' }, { ...sessionFor('loose'), folder: null }, { ...sessionFor('research'), folder: 'Research' }],
      snapshots: {},
      folderOrder: ['General', 'Research', 'Ideas'],
      collapsedFolders: new Set(['General']),
      error: null
    })

    await useAppStore.getState().deleteFolder('General')

    expect(update).toHaveBeenCalledTimes(2)
    expect(update).toHaveBeenCalledWith('general', { folder: 'Research' })
    expect(update).toHaveBeenCalledWith('loose', { folder: 'Research' })
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['Research', 'Research', 'Research'])
    expect(useAppStore.getState().folderOrder).toEqual(['Research', 'Ideas'])
    expect(useAppStore.getState().collapsedFolders.has('General')).toBe(false)
    expect(setPreference).toHaveBeenCalledWith('folderOrder', ['Research', 'Ideas'])
    expect(useAppStore.getState().error).toBeNull()
  })

  it('falls back to General when a folder is deleted and nothing else is listed', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: vi.fn().mockResolvedValue(undefined) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ sessions: [{ ...sessionFor('solo'), folder: 'Solo' }], snapshots: {}, folderOrder: ['Solo'], collapsedFolders: new Set(), error: null })

    await useAppStore.getState().deleteFolder('Solo')

    expect(update).toHaveBeenCalledWith('solo', { folder: 'General' })
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['General'])
    expect(useAppStore.getState().folderOrder).toEqual([])
  })

  it('refuses to delete the last listed folder while it still holds chats', async () => {
    const update = vi.fn()
    const setPreference = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ sessions: [{ ...sessionFor('general'), folder: 'General' }], folderOrder: ['General'], collapsedFolders: new Set(), error: null })

    await useAppStore.getState().deleteFolder('General')

    expect(update).not.toHaveBeenCalled()
    expect(setPreference).not.toHaveBeenCalled()
    expect(useAppStore.getState().folderOrder).toEqual(['General'])
    expect(useAppStore.getState().error).toBe('Create another folder first, so the chats in General have somewhere to go.')
  })

  it('removes an empty last folder, General included, without needing a destination', async () => {
    const update = vi.fn()
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ sessions: [], folderOrder: ['General'], collapsedFolders: new Set(['General']), error: null })

    await useAppStore.getState().deleteFolder('General')

    expect(update).not.toHaveBeenCalled()
    expect(useAppStore.getState().folderOrder).toEqual([])
    expect(useAppStore.getState().collapsedFolders.size).toBe(0)
    expect(setPreference).toHaveBeenCalledWith('folderOrder', [])
    expect(useAppStore.getState().error).toBeNull()
  })

  it('removes an empty folder without issuing chat updates', async () => {
    const update = vi.fn()
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ sessions: [], folderOrder: ['Empty', 'General'], collapsedFolders: new Set(['Empty']) })

    await useAppStore.getState().deleteFolder('Empty')

    expect(update).not.toHaveBeenCalled()
    expect(useAppStore.getState().folderOrder).toEqual(['General'])
    expect(useAppStore.getState().collapsedFolders.has('Empty')).toBe(false)
  })
})

describe('folder rename', () => {
  it('moves every matching chat and renames the folder preferences in place', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    const research = { ...sessionFor('research'), folder: 'Research' }
    const pinned = { ...sessionFor('pinned'), folder: 'Research', pinned: true }
    const general = { ...sessionFor('general'), folder: 'General' }
    useAppStore.setState({
      sessions: [research, pinned, general],
      snapshots: { research: snapshot('research', []) },
      folderOrder: ['Research', 'General'],
      collapsedFolders: new Set(['Research']),
      error: null
    })

    await expect(useAppStore.getState().renameFolder('Research', '  Papers ')).resolves.toBe(true)

    expect(update).toHaveBeenCalledTimes(2)
    expect(update).toHaveBeenCalledWith('research', { folder: 'Papers' })
    expect(update).toHaveBeenCalledWith('pinned', { folder: 'Papers' })
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['Papers', 'Papers', 'General'])
    expect(useAppStore.getState().snapshots.research.session.folder).toBe('Papers')
    expect(useAppStore.getState().folderOrder).toEqual(['Papers', 'General'])
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Papers'])
    expect(setPreference).toHaveBeenCalledWith('folderOrder', ['Papers', 'General'])
    expect(setPreference).toHaveBeenCalledWith('collapsedFolders', ['Papers'])
    expect(useAppStore.getState().error).toBeNull()
  })

  it('renames General, moving chats whose folder is unset along with it', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [{ ...sessionFor('general'), folder: 'General' }, { ...sessionFor('loose'), folder: null }, { ...sessionFor('research'), folder: 'Research' }],
      snapshots: {},
      folderOrder: ['General', 'Research'],
      collapsedFolders: new Set(['General']),
      error: null
    })

    await expect(useAppStore.getState().renameFolder('General', 'Inbox')).resolves.toBe(true)

    expect(update).toHaveBeenCalledTimes(2)
    expect(update).toHaveBeenCalledWith('general', { folder: 'Inbox' })
    expect(update).toHaveBeenCalledWith('loose', { folder: 'Inbox' })
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['Inbox', 'Inbox', 'Research'])
    expect(useAppStore.getState().folderOrder).toEqual(['Inbox', 'Research'])
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Inbox'])
    expect(setPreference).toHaveBeenCalledWith('folderOrder', ['Inbox', 'Research'])
    expect(useAppStore.getState().error).toBeNull()
  })

  it('refuses unchanged names and names that already exist in any case', async () => {
    const update = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: vi.fn() } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [{ ...sessionFor('general'), folder: 'General' }, { ...sessionFor('research'), folder: 'Research' }],
      folderOrder: ['Research', 'Archive'],
      collapsedFolders: new Set(),
      error: null
    })

    await expect(useAppStore.getState().renameFolder('Research', 'Research')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBeNull()
    await expect(useAppStore.getState().renameFolder('Research', 'archive')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBe('A folder named archive already exists.')
    // General is only a chat's folder here, not in folderOrder, and still counts as taken.
    await expect(useAppStore.getState().renameFolder('Research', 'general')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBe('A folder named general already exists.')

    expect(update).not.toHaveBeenCalled()
    expect(useAppStore.getState().folderOrder).toEqual(['Research', 'Archive'])
  })

  it('renames a folder into another parent with its subfolders, their chats and their tabs', async () => {
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => ({ ...sessionFor(sessionId), ...patch }))
    const updateSurface = vi.fn(async (surfaceId: string, patch: { folder: string }) => ({ id: surfaceId, kind: 'terminal', ...patch }))
    const setPreference = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, surfaces: { update: updateSurface }, preferences: { set: setPreference } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [
        { ...sessionFor('papers'), folder: 'Work/Papers' },
        { ...sessionFor('old'), folder: 'Work/Papers/2026' },
        { ...sessionFor('work'), folder: 'Work' },
        { ...sessionFor('papershop'), folder: 'Work/Papershop' }
      ],
      surfaces: [{ id: 'tab', kind: 'terminal', folder: 'Work/Papers/2026' }, { id: 'other', kind: 'terminal', folder: 'Work' }] as never,
      snapshots: {},
      folderOrder: ['Work', 'Work/Papers', 'Work/Papers/2026', 'Work/Papershop', 'Lab', 'Lab/Runs', 'General'],
      collapsedFolders: new Set(['Work/Papers/2026', 'Work']),
      error: null
    })

    await expect(useAppStore.getState().renameFolder('Work/Papers', 'Lab/Papers')).resolves.toBe(true)

    expect(update.mock.calls).toEqual([['papers', { folder: 'Lab/Papers' }], ['old', { folder: 'Lab/Papers/2026' }]])
    expect(updateSurface.mock.calls.map(([id, patch]) => [id, patch])).toEqual([['tab', { folder: 'Lab/Papers/2026' }]])
    expect(useAppStore.getState().sessions.map(session => session.folder)).toEqual(['Lab/Papers', 'Lab/Papers/2026', 'Work', 'Work/Papershop'])
    expect(useAppStore.getState().surfaces.map(surface => surface.folder)).toEqual(['Lab/Papers/2026', 'Work'])
    // Last in its new folder.
    expect(useAppStore.getState().folderOrder).toEqual(['Work', 'Work/Papershop', 'Lab', 'Lab/Runs', 'Lab/Papers', 'Lab/Papers/2026', 'General'])
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Lab/Papers/2026', 'Work'])
  })

  it('sends the shared folder order first, with the folder last in its new parent, and expands a collapsed folder it goes into', async () => {
    const calls: string[] = []
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => { calls.push(`chat ${sessionId}`); return { ...sessionFor(sessionId), ...patch } })
    const setOrder = vi.fn(async (_scope: unknown, order: string[]) => { calls.push(`order ${order.join(',')}`) })
    const profile = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, folders: { setOrder }, preferences: { setScoped: vi.fn().mockResolvedValue(undefined) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 1, switchingProfileId: null,
      sessions: [{ ...sessionFor('papers'), folder: 'Papers' }, { ...sessionFor('run'), folder: 'Lab/Runs' }],
      surfaces: [], snapshots: {},
      folderOrder: ['Papers', 'Lab', 'Lab/Runs', 'General'],
      sharedFolderOrder: true,
      collapsedFolders: new Set(['Lab', 'General']),
      error: null
    })

    await expect(useAppStore.getState().renameFolder('Papers', 'Lab/Papers')).resolves.toBe(true)

    expect(calls).toEqual(['order Lab,Lab/Runs,Lab/Papers,General', 'chat papers'])
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['General'])
    useAppStore.setState({ profiles: [], activeProfileId: null, profileGeneration: 0, sharedFolderOrder: false })
  })

  it('renames the tabs of a folder with it, also of a folder holding only tabs, and reports a tab that could not be renamed', async () => {
    const updateSurface = vi.fn(async (surfaceId: string, patch: { folder: string }) => ({ id: surfaceId, kind: 'terminal', ...patch }))
    const list = vi.fn().mockResolvedValue([])
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update: vi.fn(), list: vi.fn().mockResolvedValue([]) }, surfaces: { update: updateSurface, list }, preferences: { set: vi.fn().mockResolvedValue(undefined) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [], surfaces: [{ id: 'tab', kind: 'terminal', folder: 'Logs' }] as never, snapshots: {},
      folderOrder: [], collapsedFolders: new Set(), error: null
    })

    await expect(useAppStore.getState().renameFolder('Logs', 'Shells')).resolves.toBe(true)
    expect(updateSurface.mock.calls).toEqual([['tab', { folder: 'Shells' }]])
    expect(useAppStore.getState().surfaces.map(surface => surface.folder)).toEqual(['Shells'])

    updateSurface.mockRejectedValueOnce(new Error('tab update refused'))
    await expect(useAppStore.getState().renameFolder('Shells', 'Logs')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBe('tab update refused')
  })

  it('refuses to rename a folder into itself or onto a folder that is only the parent of another', async () => {
    const update = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update }, preferences: { set: vi.fn() } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [{ ...sessionFor('papers'), folder: 'Papers' }, { ...sessionFor('deep'), folder: 'Lab/Papers/2026' }],
      surfaces: [],
      folderOrder: ['Papers', 'Lab/Papers/2026'],
      collapsedFolders: new Set(),
      error: null
    })

    await expect(useAppStore.getState().renameFolder('Papers', 'Papers/Old')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBe('A folder cannot be put inside itself.')
    // The same path in another spelling is no rename, and no error.
    useAppStore.setState({ error: null })
    await expect(useAppStore.getState().renameFolder('Papers', ' Papers / ')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBeNull()
    await expect(useAppStore.getState().renameFolder('Papers', 'Lab/Papers')).resolves.toBe(false)
    expect(useAppStore.getState().error).toBe('A folder named Lab/Papers already exists.')

    expect(update).not.toHaveBeenCalled()
  })
})

describe('shared folder order', () => {
  const profile: PublicServerProfile = {
    id: 'profile-a', name: 'Alpha', serverUrl: 'https://alpha.example:7850', serverIdentity: 'server-a',
    hasAccessToken: true, serverSetupComplete: true, connectionState: 'online', cachedUnreadCount: 0
  }
  const scope = { profileId: 'profile-a', profileGeneration: 2, serverIdentity: 'server-a' }
  // Server writes in the order they were sent: `order:` the shared folder order, `chat:` a chat filed under a folder.
  let writes: string[]
  let api: { setOrder: ReturnType<typeof vi.fn>; setScoped: ReturnType<typeof vi.fn>; set: ReturnType<typeof vi.fn> }

  beforeEach(() => {
    writes = []
    api = {
      setOrder: vi.fn(async (_scope: unknown, order: string[]) => { writes.push(`order:${order.join(',')}`) }),
      setScoped: vi.fn().mockResolvedValue(undefined),
      set: vi.fn().mockResolvedValue(undefined)
    }
    const update = vi.fn(async (sessionId: string, patch: Partial<Session>) => {
      writes.push(`chat:${sessionId}:${patch.folder}`)
      return { ...sessionFor(sessionId), ...patch }
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        folders: { setOrder: api.setOrder },
        sessions: { update, list: vi.fn().mockResolvedValue([]) },
        preferences: { set: api.set, setScoped: api.setScoped }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      profiles: [profile], activeProfileId: profile.id, profileGeneration: 2, switchingProfileId: null,
      sessions: [{ ...sessionFor('research'), folder: 'Research' }, { ...sessionFor('loose'), folder: null }],
      snapshots: {}, folderOrder: ['Research', 'Ideas'], sharedFolderOrder: true, collapsedFolders: new Set(), error: null
    })
  })
  afterEach(() => useAppStore.setState({ profiles: [], activeProfileId: null, profileGeneration: 0, sharedFolderOrder: false }))

  it('sends a reorder to the server instead of this device\'s preferences, and reports a refusal', async () => {
    useAppStore.getState().setFolderOrder(['Ideas', 'Research', 'General'])

    expect(useAppStore.getState().folderOrder).toEqual(['Ideas', 'Research', 'General'])
    expect(api.setOrder).toHaveBeenCalledExactlyOnceWith(scope, ['Ideas', 'Research', 'General'])
    expect(api.setScoped).not.toHaveBeenCalled()
    expect(api.set).not.toHaveBeenCalled()

    api.setOrder.mockRejectedValueOnce(new Error('Server unavailable'))
    useAppStore.getState().setFolderOrder(['Research', 'Ideas', 'General'])
    await vi.waitFor(() => expect(useAppStore.getState().error).toBe('Server unavailable'))
  })

  it('renames by sending the new name in the old one\'s place before filing any chat under it', async () => {
    await expect(useAppStore.getState().renameFolder('Research', 'Papers')).resolves.toBe(true)

    // General, the folder of the chat without one, is listed after the ordered folders, as the sidebar shows it.
    expect(writes).toEqual(['order:Papers,Ideas,General', 'chat:research:Papers'])
    expect(api.setOrder).toHaveBeenCalledWith(scope, ['Papers', 'Ideas', 'General'])
    expect(api.setScoped.mock.calls.map(([, key]) => key)).toEqual(['collapsedFolders'])
    expect(useAppStore.getState().folderOrder).toEqual(['Papers', 'Ideas'])
    expect(useAppStore.getState().sessions[0].folder).toBe('Papers')
  })

  it('deletes by moving the chats out first, then sending the sidebar\'s remaining folder list', async () => {
    await useAppStore.getState().deleteFolder('Research')

    expect(writes).toEqual(['chat:research:General', 'order:Ideas,General'])
    expect(api.setScoped.mock.calls.map(([, key]) => key)).toEqual(['collapsedFolders'])
    expect(useAppStore.getState().folderOrder).toEqual(['Ideas', 'General'])
    expect(useAppStore.getState().error).toBeNull()
  })

  it('keeps saving this device\'s own order on a server without a shared folder order', async () => {
    useAppStore.setState({ sharedFolderOrder: false })

    useAppStore.getState().setFolderOrder(['Ideas', 'Research'])
    await expect(useAppStore.getState().renameFolder('Research', 'Papers')).resolves.toBe(true)

    expect(api.setOrder).not.toHaveBeenCalled()
    expect(writes).toEqual(['chat:research:Papers'])
    expect(api.setScoped.mock.calls.filter(([, key]) => key === 'folderOrder')).toEqual([
      [scope, 'folderOrder', ['Ideas', 'Research']],
      [scope, 'folderOrder', ['Ideas', 'Papers']]
    ])
  })

  it('shows the order main sends, from the bootstrap and from each push for the active profile', async () => {
    const handlers = new Map<string, (payload: unknown) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: ['Lab'], sharedFolderOrder: true, collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        preferences: { get: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: unknown) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0, sharedFolderOrder: false })
    await useAppStore.getState().initialize()
    expect(useAppStore.getState()).toMatchObject({ folderOrder: ['Lab'], sharedFolderOrder: true })

    handlers.get('server:folder-order')?.({ profileId: 'other', profileGeneration: 0, folderOrder: ['Other'], sharedFolderOrder: true })
    expect(useAppStore.getState().folderOrder).toEqual(['Lab'])
    handlers.get('server:folder-order')?.({ profileId: null, profileGeneration: 0, folderOrder: ['Notes', 'Lab'], sharedFolderOrder: true })
    expect(useAppStore.getState()).toMatchObject({ folderOrder: ['Notes', 'Lab'], sharedFolderOrder: true })
    // The server no longer keeps a shared folder order: this device's own order again.
    handlers.get('server:folder-order')?.({ profileId: null, profileGeneration: 0, folderOrder: ['Lab', 'Notes'], sharedFolderOrder: false })
    expect(useAppStore.getState()).toMatchObject({ folderOrder: ['Lab', 'Notes'], sharedFolderOrder: false })
  })
})

describe('live queue state', () => {
  it('applies only the latest queue request per session', () => {
    const a = snapshot('chat-a', [])
    const b = snapshot('chat-b', [])
    const latestA: QueuedTurn[] = [{
      queued_id: 'latest-a', session_id: 'chat-a', prompt: 'Latest A', file_ids: [], position: 1
    }]
    const latestB: QueuedTurn[] = [{
      queued_id: 'latest-b', session_id: 'chat-b', prompt: 'Latest B', file_ids: [], position: 1
    }]
    useAppStore.setState({ snapshots: { 'chat-a': a, 'chat-b': b } })

    const staleARequest = useAppStore.getState().beginQueuedTurnsRequest('chat-a')
    const bRequest = useAppStore.getState().beginQueuedTurnsRequest('chat-b')
    const latestARequest = useAppStore.getState().beginQueuedTurnsRequest('chat-a')

    expect(useAppStore.getState().applyQueuedTurnsResponse('chat-a', staleARequest, [{
      queued_id: 'stale-a', session_id: 'chat-a', prompt: 'Stale A', file_ids: [], position: 1
    }])).toBe(false)
    expect(useAppStore.getState().applyQueuedTurnsResponse('chat-b', bRequest, latestB)).toBe(true)
    expect(useAppStore.getState().applyQueuedTurnsResponse('chat-a', latestARequest, latestA)).toBe(true)
    expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual(latestA)
    expect(useAppStore.getState().snapshots['chat-b'].queuedTurns).toEqual(latestB)
  })

  it('invalidates an outstanding queue request when newer queue state is set directly', () => {
    const current: QueuedTurn[] = [{
      queued_id: 'current', session_id: 'chat-a', prompt: 'Current', file_ids: [], position: 1
    }]
    useAppStore.setState({ snapshots: { 'chat-a': snapshot('chat-a', []) } })
    const staleRequest = useAppStore.getState().beginQueuedTurnsRequest('chat-a')

    useAppStore.getState().setQueued('chat-a', current)

    expect(useAppStore.getState().applyQueuedTurnsResponse('chat-a', staleRequest, [{
      queued_id: 'stale', session_id: 'chat-a', prompt: 'Stale', file_ids: [], position: 1
    }])).toBe(false)
    expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual(current)
  })

  it('rejects an old queue list response after an authoritative timeline updates the queue', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    const staleList = deferred<QueuedTurn[]>()
    const list = vi.fn(() => staleList.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: [], collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        preferences: { get: vi.fn().mockResolvedValue(undefined) },
        queue: { list },
        events: {
          on: vi.fn((channel: string, handler: (payload: any) => void) => {
            handlers.set(channel, handler)
            return () => {}
          })
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, activeProfileId: null, profileGeneration: 0,
      switchingProfileId: null, selectedSessionId: null, sessions: [], snapshots: {}
    })
    await useAppStore.getState().initialize()
    const oldQueue: QueuedTurn[] = [{
      queued_id: 'queued-old', session_id: 'chat-a', prompt: 'Old queue', file_ids: [], position: 1
    }]
    const authoritativeQueue: QueuedTurn[] = [{
      queued_id: 'queued-new', session_id: 'chat-a', prompt: 'Authoritative queue', file_ids: [], position: 1
    }]
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': { ...snapshot('chat-a', []), queuedTurns: oldQueue } }
    })

    const request = useAppStore.getState().beginQueuedTurnsRequest('chat-a')
    const applyingList = window.agentsDock.queue.list('chat-a').then(turns => (
      useAppStore.getState().applyQueuedTurnsResponse('chat-a', request, turns)
    ))
    handlers.get('server:timeline')?.({
      profileId: null, profileGeneration: 0, sessionId: 'chat-a',
      snapshot: { ...snapshot('chat-a', []), queuedTurns: authoritativeQueue },
      source: 'server', mode: 'replace'
    })
    staleList.resolve(oldQueue)

    await expect(applyingList).resolves.toBe(false)
    expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual(authoritativeQueue)

    const introducedRequest = useAppStore.getState().beginQueuedTurnsRequest('chat-b')
    handlers.get('server:timeline')?.({
      profileId: null, profileGeneration: 0, sessionId: 'chat-b',
      snapshot: { ...snapshot('chat-b', []), queuedTurns: authoritativeQueue.map(turn => ({ ...turn, session_id: 'chat-b' })) },
      source: 'server', mode: 'replace'
    })
    expect(useAppStore.getState().applyQueuedTurnsResponse('chat-b', introducedRequest, oldQueue)).toBe(false)
    expect(useAppStore.getState().snapshots['chat-b'].queuedTurns).toMatchObject([{ queued_id: 'queued-new' }])
  })

  it('takes a warmed chat’s rows only into a copy it holds for a chat no pane shows, in place', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: [], collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        preferences: { get: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, activeProfileId: null, profileGeneration: 0,
      switchingProfileId: null, selectedSessionId: null, sessions: [], snapshots: {}
    })
    await useAppStore.getState().initialize()
    const held = { ...snapshot('held', [eventFor('held', 1), eventFor('held', 2)], true), nextTimelineBefore: 1 }
    const shown = snapshot('shown', [eventFor('shown', 1)])
    // A copy at the memory bound of a chat no pane shows (1,440 rows), one that ends before the warmed rows begin, and
    // one emptied by that bound.
    const full = snapshot('full', Array.from({ length: 1_440 }, (_, index) => eventFor('full', index + 1)))
    const behind = snapshot('behind', [eventFor('behind', 1)])
    const emptied = { ...snapshot('emptied', [], true), historyVerified: false, eventsTotal: 2_000 }
    // One turn at the bound: 40 more rows of it make the turn alone longer than the bound.
    const giant = snapshot('giant', Array.from({ length: 1_440 }, (_, index) => eventFor('giant', index + 1, { run_id: 'run-1' })))
    useAppStore.setState({
      selectedSessionId: 'shown', chatPanes: { primary: 'shown', secondary: null },
      sessions: ['held', 'shown', 'absent', 'full', 'behind', 'emptied', 'giant'].map(sessionFor),
      snapshots: { held, shown, full, behind, emptied, giant }
    })
    // Rows after `after`, as the main process's cache held them before the read.
    const warmed = (sessionId: string, mode: 'merge' | 'replace', events: Event[], after = events[0].seq - 1) => handlers.get('server:timeline')?.({
      profileId: null, profileGeneration: 0, sessionId, source: 'server', mode, warmed: { after },
      snapshot: { ...snapshot(sessionId, events), queuedAsOfSeq: events.at(-1)?.seq }
    })

    warmed('held', 'merge', [eventFor('held', 3), eventFor('held', 4)])
    warmed('absent', 'merge', [eventFor('absent', 9)])
    warmed('shown', 'merge', [eventFor('shown', 2)])
    const merged = useAppStore.getState().snapshots.held
    expect(merged.events.map(event => event.seq)).toEqual([1, 2, 3, 4])
    // The copy keeps what it knew about older history; only its rows and queue moved.
    expect(merged).toMatchObject({ hasMoreEvents: true, nextTimelineBefore: 1 })
    expect(useAppStore.getState().snapshots.absent).toBeUndefined()
    expect(useAppStore.getState().snapshots.shown).toBe(shown)
    // Warmed rows keep a copy within that bound: the newest rows stay, older ones go back to on-demand history.
    warmed('full', 'merge', Array.from({ length: 40 }, (_, index) => eventFor('full', 1_441 + index)))
    const bounded = useAppStore.getState().snapshots.full
    expect(bounded.events.length).toBeLessThanOrEqual(1_440)
    expect(bounded.events.at(-1)?.seq).toBe(1_480)
    expect(bounded.hasMoreEvents).toBe(true)
    // A copy the rows do not join would show a gap: it goes, and the next open reads the main process's cache.
    warmed('behind', 'merge', [eventFor('behind', 6), eventFor('behind', 7)])
    warmed('emptied', 'merge', [eventFor('emptied', 1_801)])
    expect(useAppStore.getState().snapshots.behind).toBeUndefined()
    expect(useAppStore.getState().snapshots.emptied).toBeUndefined()
    // A copy the bound would empty goes too: an empty copy sends the next open to the server, not to the cache.
    warmed('giant', 'merge', Array.from({ length: 40 }, (_, index) => eventFor('giant', 1_441 + index, { run_id: 'run-1' })))
    expect(useAppStore.getState().snapshots.giant).toBeUndefined()

    // A replacement window need not join the copy: the copy goes, and the next open reads the cache.
    warmed('held', 'replace', [eventFor('held', 90)])
    expect(useAppStore.getState().snapshots.held).toBeUndefined()
    expect(useAppStore.getState().snapshots.shown).toBe(shown)
  })

  it('rejects a queue response that predates a queued send result', async () => {
    const send = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'),
      queued: true,
      event: eventFor('chat-a', 2, {
        type: 'turn_queued', queued_id: 'queued-from-send', prompt: 'Queue this', position: 1
      })
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], health: null, runtimeCatalog: null,
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) },
      drafts: {}, uploadsBySession: {}, uploadPathsBySession: {}, turnAdmissionTokens: {}
    })
    const staleRequest = useAppStore.getState().beginQueuedTurnsRequest('chat-a')

    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'Queue this')).resolves.toBe(true)

    expect(useAppStore.getState().applyQueuedTurnsResponse('chat-a', staleRequest, [{
      queued_id: 'stale', session_id: 'chat-a', prompt: 'Stale', file_ids: [], position: 1
    }])).toBe(false)
    expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toMatchObject([{
      queued_id: 'queued-from-send', prompt: 'Queue this'
    }])
  })

  it('does not resurrect a queued turn from a send receipt the live stream has already passed', async () => {
    const receipt = eventFor('chat-a', 2, { type: 'turn_queued', queued_id: 'queued-from-send', prompt: 'Queue this', position: 1 })
    const send = vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: true, event: receipt })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    // Before the HTTP receipt landed, the socket delivered the queue row and the turn that consumed it.
    useAppStore.setState({
      activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], health: null, runtimeCatalog: null,
      snapshots: { 'chat-a': snapshot('chat-a', [
        eventFor('chat-a', 1),
        receipt,
        eventFor('chat-a', 3, { type: 'turn_started', queued_id: 'queued-from-send', run_id: 'run-3', prompt: 'Queue this' })
      ]) },
      drafts: {}, uploadsBySession: {}, uploadPathsBySession: {}, turnAdmissionTokens: {}
    })

    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'Queue this')).resolves.toBe(true)

    expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual([])
  })

  it('resends a message whose send failed with the same request id, and a new message with a new one', async () => {
    // The first send can still reach the server after the app gave up on it.
    const send = vi.fn()
      .mockRejectedValueOnce(new Error('The operation was aborted due to timeout'))
      .mockResolvedValue({ session: sessionFor('chat-a') })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], health: null, runtimeCatalog: null,
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) },
      drafts: {}, uploadsBySession: {}, uploadPathsBySession: {}, turnAdmissionTokens: {}
    })

    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'Run the eval')).resolves.toBe(false)
    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'Run the eval')).resolves.toBe(true)
    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'Run the eval')).resolves.toBe(true)

    const ids = send.mock.calls.map(([input]) => input.clientRequestId)
    expect(ids[0]).toMatch(/^[A-Za-z0-9_-]{8,128}$/)
    expect(ids[1]).toBe(ids[0])
    expect(ids[2]).not.toBe(ids[0])
  })

  it('adds, edits, reorders, and removes queued messages from stream events', () => {
    let queue: QueuedTurn[] = []
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'a', prompt: 'First', position: 1 }))
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'b', prompt: 'Second', position: 2 }))
    queue = updateQueuedTurns(queue, event('turn_queue_updated', { queued_id: 'b', prompt: 'Edited' }))
    expect(queue.map(turn => turn.prompt)).toEqual(['First', 'Edited'])
    queue = updateQueuedTurns(queue, event('turn_queue_reordered', { positions: [{ queued_id: 'a', position: 2 }, { queued_id: 'b', position: 1 }] }))
    expect(queue.map(turn => turn.queued_id)).toEqual(['b', 'a'])
    queue = updateQueuedTurns(queue, event('turn_started', { queued_id: 'b' }))
    expect(queue.map(turn => turn.queued_id)).toEqual(['a'])
    queue = updateQueuedTurns(queue, event('turn_unqueued', { queued_id: 'a' }))
    expect(queue).toEqual([])
  })

  it('marks only the promoted turn as starting until its provider turn begins', () => {
    let queue: QueuedTurn[] = []
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'a', prompt: 'First', position: 1 }))
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'b', prompt: 'Second', position: 2 }))
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'c', prompt: 'Third', position: 3 }))

    queue = updateQueuedTurns(queue, event('turn_queue_run_now', {
      queued_id: 'b'
    }))

    expect(queue.map(turn => turn.queued_id)).toEqual(['a', 'b', 'c'])
    expect(queue.find(turn => turn.queued_id === 'b')).toMatchObject({
      promoted: true,
      paused: false,
      pause_reason: null
    })
    queue = updateQueuedTurns(queue, event('turn_started', { queued_id: 'b' }))
    expect(queue.map(turn => turn.queued_id)).toEqual(['a', 'c'])
  })

  it('projects durable stopped and delivery-uncertain queue holds', () => {
    let queue: QueuedTurn[] = []
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'a', prompt: 'First', position: 1 }))
    queue = updateQueuedTurns(queue, event('turn_queued', { queued_id: 'b', prompt: 'Second', position: 2 }))

    const beforePause = queue
    queue = updateQueuedTurns(queue, event('turn_queue_paused', { queued_ids: ['a', 'b'] }))
    expect(queue).not.toBe(beforePause)
    expect(queue).toMatchObject([
      { queued_id: 'a', paused: true, pause_reason: 'stopped' },
      { queued_id: 'b', paused: true, pause_reason: 'stopped' }
    ])
    expect(updateQueuedTurns(queue, event('turn_queue_paused', { queued_ids: ['a', 'b'] }))).toBe(queue)

    queue = updateQueuedTurns(queue, event('turn_unqueued', { queued_id: 'a' }))
    queue = updateQueuedTurns(queue, event('turn_queue_delivery_fenced', {
      queued_id: 'a', prompt: 'First', file_ids: ['proof.png'], position: 1
    }))
    expect(queue).toMatchObject([
      { queued_id: 'a', file_ids: ['proof.png'], paused: true, pause_reason: 'delivery_uncertain' },
      { queued_id: 'b', paused: true, pause_reason: 'stopped' }
    ])

    const beforeRepeatedPause = queue
    queue = updateQueuedTurns(queue, event('turn_queue_paused', { queued_ids: ['a', 'b'] }))
    expect(queue).toBe(beforeRepeatedPause)
    expect(queue[0]).toMatchObject({
      queued_id: 'a',
      paused: true,
      pause_reason: 'delivery_uncertain'
    })
  })

  it('projects exact encrypted peer delivery identity directly from queue events', () => {
    let queue = updateQueuedTurns([], event('turn_queued', {
      queued_id: 'peer-a', prompt: 'Encrypted delivery', position: 1,
      purpose: 'secure_peer_handoff_delivery', secure_peer_envelope_id: 'peer-envelope-a'
    }))
    expect(queue).toMatchObject([{
      queued_id: 'peer-a', secure_peer_envelope_id: 'peer-envelope-a', paused: false
    }])

    queue = updateQueuedTurns(queue, event('turn_queue_delivery_fenced', {
      queued_id: 'peer-a', prompt: 'Encrypted delivery', position: 1,
      purpose: 'secure_peer_handoff_delivery', secure_peer_envelope_id: 'peer-envelope-a'
    }))
    expect(queue).toMatchObject([{
      queued_id: 'peer-a', secure_peer_envelope_id: 'peer-envelope-a',
      paused: true, pause_reason: 'delivery_uncertain'
    }])
  })

  it('updates the requested chat even when another chat is selected', () => {
    const a = snapshot('chat-a', [eventFor('chat-a', 1)])
    const b = snapshot('chat-b', [eventFor('chat-b', 1)])
    useAppStore.setState({ selectedSessionId: 'chat-b', snapshots: { 'chat-a': a, 'chat-b': b } })
    const queue = [{ queued_id: 'qa', prompt: 'For A', display_prompt: 'For A', file_ids: [] }]
    useAppStore.getState().setQueued('chat-a', queue)
    expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual(queue)
    expect(useAppStore.getState().snapshots['chat-b'].queuedTurns).toEqual([])
  })
})

describe('send rollback', () => {
  afterEach(() => useAppStore.setState({
    agentRoutesBySession: {},
    agentRouteLoadingSessionIds: new Set(),
    agentRouteErrorsBySession: {},
    revokingAgentRouteIds: new Set(),
    chatReferencesBySession: {},
    teamReferencesBySession: {},
    turnAdmissionTokens: {},
    pendingTurnSubmissions: {},
    activeSessionIds: new Set(),
    health: null,
    error: null
  }))

  it('keeps a memory-only pending submission until authoritative history follows an eventless success', async () => {
    const pendingSend = deferred<{ session: Session; queued: boolean; event?: Event }>()
    const send = vi.fn(() => pendingSend.promise)
    const timelineOpen = vi.fn().mockRejectedValue(new Error('temporary timeline failure'))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        turns: { send },
        timeline: { cached: vi.fn().mockResolvedValue(null), open: timelineOpen }
      } as unknown as AgentsDockAPI
    })
    const image: AgentFile = { id: 'image-1', filename: 'screen.png', content_type: 'image/png' }
    const reference: ChatReference = {
      session_id: 'chat-b', display_title_snapshot: 'Target',
      source_text_start: 6, source_text_end: 13, action: 'instruction'
    }
    const localSend = vi.fn()
    window.addEventListener('agentsdock:local-send', localSend)
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [{ ...sessionFor('chat-a'), latest_event_seq: 7 }, { ...sessionFor('chat-b'), title: 'Target' }],
      health: {
        ok: true,
        capabilities: { cross_chat_handoffs_v1: { available: true, required: false, message: '', action: null, version: 1 } }
      },
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 9)]) },
      drafts: { 'chat-a': '  Ask @Target  ' },
      uploadsBySession: { 'chat-a': [image] }, uploadPathsBySession: {},
      chatReferencesBySession: { 'chat-a': [reference] }, teamReferencesBySession: {},
      activeSessionIds: new Set(), turnAdmissionTokens: {}, pendingTurnSubmissions: {}, error: null
    })

    try {
      const request = useAppStore.getState().sendPrompt()
      const submission = useAppStore.getState().pendingTurnSubmissions['chat-a']

      expect(send).toHaveBeenCalledTimes(1)
      expect(localSend).toHaveBeenCalledTimes(1)
      expect(submission).toMatchObject({
        token: expect.any(String),
        prompt: 'Ask @Target',
        files: [image],
        chatReferences: [{ ...reference, source_text_start: 4, source_text_end: 11 }],
        teamReferences: [],
        createdAt: expect.any(Number),
        afterSeq: 9,
        mode: 'start',
        phase: 'submitting',
        consumeComposer: true
      })
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(false)
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(1)

      pendingSend.resolve({ session: sessionFor('chat-a'), queued: false })
      await expect(request).resolves.toBe(true)
      expect(useAppStore.getState().pendingTurnSubmissions['chat-a']).toMatchObject({
        token: expect.any(String),
        prompt: 'Ask @Target',
        phase: 'submitted'
      })
      await vi.waitFor(() => expect(timelineOpen).toHaveBeenCalledWith('chat-a', true))
      expect(useAppStore.getState().error).toBeNull()
      expect(useAppStore.getState().pendingTurnSubmissions['chat-a']?.phase).toBe('submitted')
    } finally {
      window.removeEventListener('agentsdock:local-send', localSend)
    }
  })

  it('sends a chip for a chat on another server only to a server that takes it, and keeps it pending either way', async () => {
    const send = vi.fn(async () => ({ session: sessionFor('chat-a'), queued: false }))
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { turns: { send } } as unknown as AgentsDockAPI })
    const remote: ChatReference = {
      session_id: 'sess_remote', display_title_snapshot: 'Launch check · osmo_dev_l40', source_text_start: 0,
      source_text_end: 28, action: 'route', target_kind: 'cross_server', target_server_identity: 'srv-l40'
    }
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')],
      health: { ok: true, capabilities: { cross_chat_handoffs_v1: { available: true, required: false, message: '', action: null, version: 1 } } },
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) },
      drafts: { 'chat-a': '@Launch check · osmo_dev_l40 ping' }, uploadsBySession: {}, uploadPathsBySession: {},
      chatReferencesBySession: { 'chat-a': [remote] }, teamReferencesBySession: {},
      activeSessionIds: new Set(), turnAdmissionTokens: {}, pendingTurnSubmissions: {}, error: null
    })

    const request = useAppStore.getState().sendPrompt()
    expect(useAppStore.getState().pendingTurnSubmissions['chat-a']?.chatReferences).toEqual([remote])
    await expect(request).resolves.toBe(true)
    expect(useAppStore.getState().error).toBeNull()
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ prompt: '@Launch check · osmo_dev_l40 ping', chatReferences: [] }))

    // A server that takes the chip gets it, so the sent message keeps it.
    useAppStore.setState({
      health: { ok: true, capabilities: { cross_chat_handoffs_v1: {
        available: true, required: false, message: '', action: null, version: 1,
        features: { cross_server_chat_references: true }
      } } },
      drafts: { 'chat-a': '@Launch check · osmo_dev_l40 ping' }, chatReferencesBySession: { 'chat-a': [remote] },
      turnAdmissionTokens: {}, pendingTurnSubmissions: {}
    })
    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(true)
    expect(send).toHaveBeenLastCalledWith(expect.objectContaining({ chatReferences: [remote] }))
  })

  it('removes the matching pending submission in the authoritative response commit', async () => {
    const pendingSend = deferred<{ session: Session; queued: boolean; event: Event }>()
    const send = vi.fn(() => pendingSend.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) },
      drafts: { 'chat-a': 'Start now' }, uploadsBySession: {}, uploadPathsBySession: {},
      chatReferencesBySession: {}, teamReferencesBySession: {}, activeSessionIds: new Set(),
      turnAdmissionTokens: {}, pendingTurnSubmissions: {}
    })
    const observed: Array<{ eventApplied: boolean; pending: boolean }> = []
    const unsubscribe = useAppStore.subscribe(state => {
      observed.push({
        eventApplied: state.snapshots['chat-a']?.events.some(item => item.id === 'accepted-start') ?? false,
        pending: Boolean(state.pendingTurnSubmissions['chat-a'])
      })
    })

    try {
      const request = useAppStore.getState().sendPrompt()
      expect(useAppStore.getState().pendingTurnSubmissions['chat-a']).toBeDefined()
      pendingSend.resolve({
        session: sessionFor('chat-a'), queued: false,
        event: eventFor('chat-a', 2, { id: 'accepted-start', type: 'turn_started', prompt: 'Start now' })
      })

      await expect(request).resolves.toBe(true)
      expect(useAppStore.getState().pendingTurnSubmissions['chat-a']).toBeUndefined()
      expect(useAppStore.getState().snapshots['chat-a'].events.some(item => item.id === 'accepted-start')).toBe(true)
      expect(observed).not.toContainEqual({ eventApplied: true, pending: true })
    } finally {
      unsubscribe()
    }
  })

  it('rejects direct store sends when the selected Cursor backend contract is unavailable', async () => {
    const send = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-cursor', chatPanes: { primary: 'chat-cursor', secondary: null },
      sessions: [{ ...sessionFor('chat-cursor'), backend: 'cursor', model: 'auto' }],
      health: { ok: true, capabilities: {} },
      runtimeCatalog: { backends: { cursor: { available: true, models: [{ value: 'auto', label: 'Auto' }], efforts: [] } } },
      drafts: { 'chat-cursor': 'Inspect this workspace' },
      uploadsBySession: {}, uploadPathsBySession: {}, snapshots: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(false)

    expect(send).not.toHaveBeenCalled()
    expect(useAppStore.getState().drafts['chat-cursor']).toBe('Inspect this workspace')
    expect(useAppStore.getState().turnAdmissionTokens['chat-cursor']).toBeUndefined()
    expect(useAppStore.getState().error).toMatch(/Cursor is unavailable/)
  })

  it('rejects direct store sends with more than 16 chat references', async () => {
    const send = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    const tokens = Array.from({ length: 17 }, (_, index) => `@Target${index}`)
    const prompt = tokens.join(' ')
    let offset = 0
    const references: ChatReference[] = tokens.map((token, index) => {
      const reference: ChatReference = {
        session_id: `target-${index}`, display_title_snapshot: `Target${index}`,
        source_text_start: offset, source_text_end: offset + token.length,
        action: 'instruction'
      }
      offset += token.length + 1
      return reference
    })
    useAppStore.setState({
      switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')],
      drafts: { 'chat-a': prompt }, chatReferencesBySession: { 'chat-a': references },
      uploadsBySession: {}, uploadPathsBySession: {}, error: null
    })

    await expect(useAppStore.getState().sendPromptForSession('chat-a')).resolves.toBe(false)
    expect(send).not.toHaveBeenCalled()
    expect(useAppStore.getState().error).toMatch(/at most 16 chats/i)
  })

  it('rejects a new pending grant when the known route snapshot is full', async () => {
    const send = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    const existingRoute: AgentCrossChatRoute = {
      route_id: 'route-existing', revision: `rev_${'a'.repeat(32)}`, alias: 'Existing',
      target_session_id: 'chat-existing', actions: ['instruction'],
      created_at: '2026-09-05T00:00:00Z', updated_at: '2026-09-05T00:00:00Z',
      target: { title: 'Existing', folder: null, backend: 'codex', available: true, unavailable_reason: null }
    }
    const reference: ChatReference = {
      session_id: 'chat-new', display_title_snapshot: 'New',
      source_text_start: 4, source_text_end: 8, action: 'route', grant_intent: true
    }
    useAppStore.setState({
      switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a'), { ...sessionFor('chat-new'), title: 'New' }],
      health: durableRouteHealth(),
      drafts: { 'chat-a': 'Ask @New' }, chatReferencesBySession: { 'chat-a': [reference] },
      uploadsBySession: {}, uploadPathsBySession: {},
      agentRoutesBySession: { 'chat-a': { routes: [existingRoute], max_routes: 1 } },
      error: null
    })

    await expect(useAppStore.getState().sendPromptForSession('chat-a')).resolves.toBe(false)
    expect(send).not.toHaveBeenCalled()
    expect(useAppStore.getState().error).toMatch(/route access limit/i)
  })

  it('admits a new pending grant beyond sixteen stored routes when max_routes is null', async () => {
    const routes: AgentCrossChatRoute[] = Array.from({ length: 20 }, (_, index) => ({
      route_id: `route-${index}`, revision: `rev_${'a'.repeat(32)}`, alias: `Existing ${index}`,
      target_session_id: `chat-existing-${index}`, actions: ['instruction'],
      created_at: '2026-09-05T00:00:00Z', updated_at: '2026-09-05T00:00:00Z',
      target: { title: `Existing ${index}`, folder: null, backend: 'codex', available: true, unavailable_reason: null }
    }))
    const snapshot = { routes, max_routes: null }
    const send = vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: false })
    const list = vi.fn().mockResolvedValue(snapshot)
    Object.defineProperty(window, 'agentsDock', { configurable: true,
      value: { turns: { send }, agentRoutes: { list } } as unknown as AgentsDockAPI })
    const reference: ChatReference = { session_id: 'chat-new', display_title_snapshot: 'New',
      source_text_start: 4, source_text_end: 8, action: 'route', grant_intent: true }
    useAppStore.setState({ activeProfileId: 'profile-a', profileGeneration: 7, switchingProfileId: null,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a'), { ...sessionFor('chat-new'), title: 'New' }], snapshots: {},
      health: durableRouteHealth(), drafts: { 'chat-a': 'Ask @New' }, chatReferencesBySession: { 'chat-a': [reference] },
      uploadsBySession: {}, uploadPathsBySession: {}, agentRoutesBySession: { 'chat-a': snapshot }, error: null })
    await expect(useAppStore.getState().sendPromptForSession('chat-a')).resolves.toBe(true)
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ chatReferences: [reference] }))
    expect(useAppStore.getState().error).toBeNull()
  })

  it('persists a pending @ grant only after ordinary turn admission succeeds, then refreshes the scoped grant list', async () => {
    const pendingSend = deferred<{ session: Session; queued: boolean }>()
    const send = vi.fn(() => pendingSend.promise)
    const route: AgentCrossChatRoute = {
      route_id: 'route-1', revision: `rev_${'a'.repeat(32)}`, alias: 'Target', target_session_id: 'chat-b',
      actions: ['instruction', 'request_reply'], created_at: '2026-08-27T00:00:00Z', updated_at: '2026-08-27T00:00:00Z',
      target: { title: 'Target', folder: null, backend: 'codex', available: true, unavailable_reason: null }
    }
    const list = vi.fn().mockResolvedValue({ routes: [route], max_routes: 16 })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send }, agentRoutes: { list } } as unknown as AgentsDockAPI
    })
    const reference: ChatReference = {
      session_id: 'chat-b', display_title_snapshot: 'Target', source_text_start: 4, source_text_end: 11,
      action: 'route', grant_intent: true
    }
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 7, switchingProfileId: null,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a'), { ...sessionFor('chat-b'), title: 'Target' }], health: durableRouteHealth(), snapshots: {},
      drafts: { 'chat-a': 'Ask @Target' }, chatReferencesBySession: { 'chat-a': [reference] },
      uploadsBySession: {}, uploadPathsBySession: {}, agentRoutesBySession: {}
    })

    const request = useAppStore.getState().sendPrompt()
    expect(list).not.toHaveBeenCalled()
    pendingSend.resolve({ session: sessionFor('chat-a'), queued: false })
    await expect(request).resolves.toBe(true)

    expect(send).toHaveBeenCalledWith(expect.objectContaining({
      chatReferences: [reference],
      clientCapabilities: expect.arrayContaining(['agent_cross_chat_routes_v2'])
    }))
    await vi.waitFor(() => expect(list).toHaveBeenCalledWith({
      profileId: 'profile-a', profileGeneration: 7, serverIdentity: 'server-a'
    }, 'chat-a'))
    await vi.waitFor(() => expect(useAppStore.getState().agentRoutesBySession['chat-a']?.routes).toEqual([route]))
  })

  it('does not refresh or persist a pending @ grant when admission fails', async () => {
    const send = vi.fn().mockRejectedValue(new Error('offline'))
    const list = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send }, agentRoutes: { list } } as unknown as AgentsDockAPI
    })
    const reference: ChatReference = {
      session_id: 'chat-b', display_title_snapshot: 'Target', source_text_start: 4, source_text_end: 11,
      action: 'route', grant_intent: true
    }
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 7, switchingProfileId: null,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a'), { ...sessionFor('chat-b'), title: 'Target' }], health: durableRouteHealth(), snapshots: {},
      drafts: { 'chat-a': 'Ask @Target' }, chatReferencesBySession: { 'chat-a': [reference] },
      uploadsBySession: {}, uploadPathsBySession: {}, agentRoutesBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(false)
    expect(list).not.toHaveBeenCalled()
    expect(useAppStore.getState().chatReferencesBySession['chat-a']).toEqual([reference])
  })

  it('uses revision CAS for explicit revoke and refreshes a conflicting grant without deleting draft text', async () => {
    const oldRoute: AgentCrossChatRoute = {
      route_id: 'route-1', revision: `rev_${'a'.repeat(32)}`, alias: 'Target', target_session_id: 'chat-b',
      actions: ['instruction', 'request_reply'], created_at: '2026-08-27T00:00:00Z', updated_at: '2026-08-27T00:00:00Z',
      target: { title: 'Target', folder: null, backend: 'codex', available: true, unavailable_reason: null }
    }
    const currentRoute = { ...oldRoute, revision: `rev_${'b'.repeat(32)}` }
    const remove = vi.fn().mockResolvedValue({ status: 'revision_conflict' })
    const list = vi.fn().mockResolvedValue({ routes: [currentRoute], max_routes: 16 })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { agentRoutes: { remove, list } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 7, switchingProfileId: null,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      sessions: [sessionFor('chat-a')], health: durableRouteHealth(), drafts: { 'chat-a': 'Keep this draft' },
      agentRoutesBySession: { 'chat-a': { routes: [oldRoute], max_routes: 16 } }
    })

    await expect(useAppStore.getState().revokeAgentRoute('chat-a', oldRoute.route_id, oldRoute.revision)).resolves.toBe(false)
    expect(remove).toHaveBeenCalledWith({ profileId: 'profile-a', profileGeneration: 7, serverIdentity: 'server-a' }, 'chat-a', 'route-1', oldRoute.revision)
    expect(useAppStore.getState().agentRoutesBySession['chat-a'].routes).toEqual([currentRoute])
    expect(useAppStore.getState().agentRouteErrorsBySession['chat-a']).toMatch(/changed on the server/i)
    expect(useAppStore.getState().drafts['chat-a']).toBe('Keep this draft')
  })

  it('fences an old route revoke across a server restart without clearing a newer revoke', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    const oldRemoval = deferred<{ status: 'deleted'; deleted: boolean; route_id: string }>()
    const newRemoval = deferred<{ status: 'deleted'; deleted: boolean; route_id: string }>()
    const remove = vi.fn()
      .mockImplementationOnce(() => oldRemoval.promise)
      .mockImplementationOnce(() => newRemoval.promise)
    const list = vi.fn().mockResolvedValue({ routes: [], max_routes: 16 })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: [], collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        agentRoutes: { remove, list },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, connected: false, sessions: [], snapshots: {} })
    await useAppStore.getState().initialize()
    const route: AgentCrossChatRoute = {
      route_id: 'route-1', revision: `rev_${'a'.repeat(32)}`, alias: 'Target', target_session_id: 'chat-b',
      actions: ['instruction'], created_at: '2026-09-05T00:00:00Z', updated_at: '2026-09-05T00:00:00Z',
      target: { title: 'Target', folder: null, backend: 'codex', available: true, unavailable_reason: null }
    }
    const oldHealth = { ...durableRouteHealth(), server_identity: 'server-a', server_instance_id: 'instance-old' }
    const newHealth = { ...oldHealth, server_instance_id: 'instance-new' }
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 7, switchingProfileId: null, connected: true,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      sessions: [sessionFor('chat-a')], selectedSessionId: 'chat-a',
      chatPanes: { primary: 'chat-a', secondary: null }, health: oldHealth,
      agentRoutesBySession: { 'chat-a': { routes: [route], max_routes: 16 } }, revokingAgentRouteIds: new Set()
    })

    const oldRequest = useAppStore.getState().revokeAgentRoute('chat-a', route.route_id, route.revision)
    handlers.get('server:connection')?.({
      connected: true, profileId: 'profile-a', profileGeneration: 7, health: newHealth
    })
    const newRequest = useAppStore.getState().revokeAgentRoute('chat-a', route.route_id, route.revision)
    oldRemoval.resolve({ status: 'deleted', deleted: true, route_id: route.route_id })

    await expect(oldRequest).resolves.toBe(false)
    expect(useAppStore.getState().revokingAgentRouteIds).toContain('chat-a:route-1')
    expect(list).toHaveBeenCalledTimes(1)

    newRemoval.resolve({ status: 'deleted', deleted: true, route_id: route.route_id })
    await expect(newRequest).resolves.toBe(true)
    expect(useAppStore.getState().revokingAgentRouteIds).not.toContain('chat-a:route-1')
    expect(list).toHaveBeenCalledTimes(2)
  })

  it('sends and consumes structured cross-chat references when the server advertises support', async () => {
    const reference: ChatReference = {
      session_id: 'chat-b',
      display_title_snapshot: 'Target',
      source_text_start: 4,
      source_text_end: 11,
      action: 'instruction'
    }
    const send = vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      sessions: [sessionFor('chat-a'), { ...sessionFor('chat-b'), title: 'Target' }],
      health: {
        ok: true,
        capabilities: {
          cross_chat_handoffs_v1: {
            available: true,
            required: false,
            message: '',
            action: null,
            version: 1
          }
        }
      },
      snapshots: {},
      drafts: { 'chat-a': 'Ask @Target' },
      chatReferencesBySession: { 'chat-a': [reference] },
      uploadsBySession: {},
      uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(true)

    expect(send).toHaveBeenCalledWith(expect.objectContaining({
      sessionId: 'chat-a',
      prompt: 'Ask @Target',
      chatReferences: [reference],
      clientCapabilities: expect.arrayContaining(['cross_chat_handoffs_v1'])
    }))
    expect(useAppStore.getState().chatReferencesBySession['chat-a']).toEqual([])
  })

  it('sends request-reply authority unchanged on v2 and refuses to downgrade it on v1', async () => {
    const reference: ChatReference = {
      session_id: 'chat-b', display_title_snapshot: 'Target',
      source_text_start: 4, source_text_end: 11, action: 'request_reply'
    }
    const send = vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    const capableHealth = {
      ok: true,
      capabilities: {
        cross_chat_handoffs_v1: {
          available: true, required: false, message: '', action: null,
          version: 2, actions: ['request_reply', 'instruction'],
          supported_target_backends: ['codex', 'claude']
        }
      }
    } satisfies Health
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      sessions: [sessionFor('chat-a'), { ...sessionFor('chat-b'), title: 'Target', backend: 'claude' }],
      health: capableHealth,
      snapshots: {}, drafts: { 'chat-a': 'Ask @Target' },
      chatReferencesBySession: { 'chat-a': [reference] }, uploadsBySession: {}, uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(true)
    expect(send).toHaveBeenCalledWith(expect.objectContaining({
      chatReferences: [reference],
      clientCapabilities: expect.arrayContaining(['cross_chat_handoffs_v1', 'cross_chat_handoffs_v2'])
    }))

    send.mockClear()
    useAppStore.setState({
      health: {
        ...capableHealth,
        capabilities: { cross_chat_handoffs_v1: { ...capableHealth.capabilities.cross_chat_handoffs_v1, version: 1 } }
      },
      drafts: { 'chat-a': 'Ask @Target' }, chatReferencesBySession: { 'chat-a': [reference] }
    })
    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(false)
    expect(send).not.toHaveBeenCalled()
    expect(useAppStore.getState().chatReferencesBySession['chat-a']).toEqual([reference])
    expect(useAppStore.getState().error).toContain('not supported')
    useAppStore.setState({ chatReferencesBySession: {}, error: null })
  })

  it('rejects a secure-peer @ route before desktop turn admission', async () => {
    const canonical: ChatReference = {
      session_id: '22e7bb2e-3b47-4be7-89fc-2cecd90f4434',
      display_title_snapshot: 'Studio/training',
      source_text_start: 4,
      source_text_end: 20,
      action: 'request_reply',
      target_kind: 'secure_peer',
      target_server_identity: 'server-studio',
      target_connection_id: '09d7bb2e-3b47-4be7-89fc-2cecd90f4434',
      target_route_id: '22e7bb2e-3b47-4be7-89fc-2cecd90f4434',
      target_route_revision: `rev_${'a'.repeat(32)}`
    }
    const hostile = {
      ...canonical,
      transcript: 'not-authorized',
      file_grants: ['/private/data'],
      remote_hub_token: 'not-authorized'
    } as ChatReference
    const send = vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      sessions: [sessionFor('chat-a')],
      health: {
        ok: true,
        capabilities: {
          cross_chat_handoffs_v1: {
            available: true, required: false, message: '', action: null,
            version: 2, actions: ['request_reply', 'instruction'],
            supported_target_backends: ['codex', 'claude']
          }
        }
      },
      snapshots: {}, drafts: { 'chat-a': 'Ask @Studio/training' },
      chatReferencesBySession: { 'chat-a': [hostile] }, uploadsBySession: {}, uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(false)
    expect(send).not.toHaveBeenCalled()
    expect(useAppStore.getState().error).toMatch(/use @@ Team Network Inbox/i)
    expect(useAppStore.getState().drafts['chat-a']).toBe('Ask @Studio/training')
    expect(useAppStore.getState().chatReferencesBySession['chat-a']).toEqual([hostile])
    useAppStore.setState({ chatReferencesBySession: {}, error: null })
  })

  it('advertises Claude SDK interactions on capable Claude chats', async () => {
    const claudeSession: Session = { ...sessionFor('chat-a'), backend: 'claude' }
    const send = vi.fn().mockResolvedValue({ session: claudeSession, queued: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      sessions: [claudeSession],
      health: {
        ok: true,
        capabilities: {
          claude_controls: {
            available: true,
            required: false,
            message: '',
            action: null,
            interactive_client_capability: 'claude_sdk_interactive_v1'
          }
        }
      },
      snapshots: {},
      drafts: { 'chat-a': 'Use the SDK' },
      uploadsBySession: {},
      uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(true)

    expect(send).toHaveBeenCalledWith(expect.objectContaining({
      sessionId: 'chat-a',
      clientCapabilities: ['codex_interactive_v1', 'codex_goal_steer_v1', 'claude_sdk_interactive_v1']
    }))
  })

  it('merges failed-send state without overwriting the next draft or attachments', async () => {
    let rejectSend!: (error: Error) => void
    const send = vi.fn(() => new Promise((_resolve, reject) => { rejectSend = reject }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    const oldFile: AgentFile = { id: 'old-file', filename: 'old.txt', content_type: 'text/plain' }
    const newFile: AgentFile = { id: 'new-file', filename: 'new.txt', content_type: 'text/plain' }
    const newPath: NativeFileRef = { path: '/tmp/new.txt', name: 'new.txt' }
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], snapshots: {},
      drafts: { 'chat-a': 'First request' }, uploadsBySession: { 'chat-a': [oldFile] },
      uploadPathsBySession: { 'chat-a': [] }, activeSessionIds: new Set(), pendingTurnSubmissions: {}
    })

    const pending = useAppStore.getState().sendPrompt()
    expect(useAppStore.getState().drafts['chat-a']).toBe('')
    expect(useAppStore.getState().turnAdmissionTokens['chat-a']).toBeTruthy()
    expect(useAppStore.getState().pendingTurnSubmissions['chat-a']).toMatchObject({
      prompt: 'First request', files: [oldFile], mode: 'start', phase: 'submitting'
    })
    useAppStore.setState({
      drafts: { 'chat-a': 'Next request' }, uploadsBySession: { 'chat-a': [newFile] },
      uploadPathsBySession: { 'chat-a': [newPath] }
    })
    const genericIpcError = "Error invoking remote method 'turns:send': Error: connection closed"
    rejectSend(new Error(genericIpcError))

    await expect(pending).resolves.toBe(false)
    expect(useAppStore.getState().drafts['chat-a']).toBe('First request\n\nNext request')
    expect(useAppStore.getState().uploadsBySession['chat-a'].map(file => file.id)).toEqual(['new-file', 'old-file'])
    expect(useAppStore.getState().uploadPathsBySession['chat-a'].map(file => file.path)).toEqual(['/tmp/new.txt'])
    expect(useAppStore.getState().turnAdmissionTokens['chat-a']).toBeUndefined()
    expect(useAppStore.getState().pendingTurnSubmissions['chat-a']).toBeUndefined()
    expect(useAppStore.getState().error).toBe(genericIpcError)
  })

  it.each(['Continue', '  Continue\n'])('preserves an identical next draft %j when the staged send fails', async newerDraft => {
    let rejectSend!: (error: Error) => void
    const send = vi.fn(() => new Promise((_resolve, reject) => { rejectSend = reject }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], snapshots: {},
      drafts: { 'chat-a': 'Continue' }, uploadsBySession: {}, uploadPathsBySession: {},
      activeSessionIds: new Set(), pendingTurnSubmissions: {}
    })

    const pending = useAppStore.getState().sendPrompt()
    useAppStore.setState({ drafts: { 'chat-a': newerDraft } })
    rejectSend(new Error('connection closed'))

    await expect(pending).resolves.toBe(false)
    expect(useAppStore.getState().drafts['chat-a']).toBe(newerDraft)
    expect(send).toHaveBeenCalledTimes(1)
  })

  it('keeps current reference selections and attachments when identical preflight text is restored', () => {
    const prompt = 'Ask @Target and @@Team'
    const oldReference: ChatReference = {
      session_id: 'old-target', display_title_snapshot: 'Target',
      source_text_start: 4, source_text_end: 11, action: 'instruction'
    }
    const oldTeamReference: TeamReference = {
      kind: 'recipient', recipient_kind: 'server', team_id: 'old-team', target_id: 'old-member',
      display_name_snapshot: 'Team', source_text_start: 16, source_text_end: 22, grant_intent: true
    }
    const oldFile: AgentFile = { id: 'old-file', filename: 'old.txt', content_type: 'text/plain' }
    const newFile: AgentFile = { id: 'new-file', filename: 'new.txt', content_type: 'text/plain' }
    const oldPath: NativeFileRef = { path: '/tmp/old.txt', name: 'old.txt' }
    const newPath: NativeFileRef = { path: '/tmp/new.txt', name: 'new.txt' }
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], snapshots: {},
      drafts: { 'chat-a': prompt }, chatReferencesBySession: { 'chat-a': [oldReference] },
      teamReferencesBySession: { 'chat-a': [oldTeamReference] },
      uploadsBySession: { 'chat-a': [oldFile] }, uploadPathsBySession: { 'chat-a': [oldPath] },
      turnAdmissionTokens: {}, pendingTurnSubmissions: {}, activeSessionIds: new Set()
    })
    const token = useAppStore.getState().beginTurnAdmission('chat-a')!
    expect(useAppStore.getState().stagePendingTurnSubmission('chat-a', token, { prompt })).toBe(true)
    const newerReference = { ...oldReference, session_id: 'new-target', source_text_start: 6, source_text_end: 13 }
    useAppStore.setState({
      drafts: { 'chat-a': `  ${prompt}  ` },
      chatReferencesBySession: { 'chat-a': [newerReference] },
      teamReferencesBySession: { 'chat-a': [] },
      uploadsBySession: { 'chat-a': [newFile, oldFile] },
      uploadPathsBySession: { 'chat-a': [newPath, oldPath] }
    })

    useAppStore.getState().rollbackPendingTurnSubmission('chat-a', token)

    const state = useAppStore.getState()
    expect(state.drafts['chat-a']).toBe(`  ${prompt}  `)
    expect(state.chatReferencesBySession['chat-a']).toEqual([newerReference])
    expect(state.teamReferencesBySession['chat-a']).toEqual([])
    expect(state.uploadsBySession['chat-a']).toEqual([newFile, oldFile])
    expect(state.uploadPathsBySession['chat-a']).toEqual([newPath, oldPath])
    expect(state.pendingTurnSubmissions['chat-a']).toBeUndefined()
  })

  it('does not restore a failed send into another profile using the same chat ID', async () => {
    const pendingSend = deferred<never>()
    const send = vi.fn(() => pendingSend.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true, value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], snapshots: {}, drafts: { 'chat-a': 'Old profile prompt' },
      uploadsBySession: {}, uploadPathsBySession: {}, turnAdmissionTokens: {}, pendingTurnSubmissions: {}
    })
    const request = useAppStore.getState().sendPrompt()
    useAppStore.setState({
      activeProfileId: 'profile-b', profileGeneration: 2, drafts: { 'chat-a': 'New profile draft' },
      turnAdmissionTokens: {}, pendingTurnSubmissions: {}, error: null
    })
    pendingSend.reject(new Error('old connection closed'))

    await expect(request).resolves.toBe(false)
    expect(useAppStore.getState().drafts['chat-a']).toBe('New profile draft')
    expect(useAppStore.getState().error).toBeNull()
    expect(send).toHaveBeenCalledTimes(1)
  })

  it('turns the screenshot-shaped FastAPI Team reference failure into upgrade guidance', async () => {
    const prompt = 'Then, post the time-critical skill to @@bulletin'
    const sourceStart = prompt.indexOf('@@bulletin')
    const reference = {
      kind: 'recipient' as const,
      recipient_kind: 'all' as const,
      team_id: 'team_93daaefe6a0',
      target_id: 'all',
      display_name_snapshot: 'bulletin',
      source_text_start: sourceStart,
      source_text_end: sourceStart + '@@bulletin'.length,
      grant_intent: true as const
    }
    const detail = [{
      type: 'value_error',
      loc: ['body', 'team_references', 0],
      msg: "Value error, team-wide recipients use the visible token '@@all'",
      input: reference,
      ctx: { error: {} }
    }]
    const send = vi.fn().mockRejectedValue(new Error(
      `Error invoking remote method 'turns:send': Error: ${JSON.stringify(detail)}`
    ))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], snapshots: {},
      health: { ok: true, capabilities: { agent_team_messages_v1: {
        available: true, version: 1, helper: 'team', mention_sigil: '@@', read_always: true,
        send_requires_mention: true, recipient_kinds: ['server', 'human', 'all'],
        reference_kinds: ['recipient', 'skill'], max_sends_per_run: 4,
        max_attachments_per_send: 16, max_body_bytes: 49_152
      } } },
      drafts: { 'chat-a': prompt }, teamReferencesBySession: { 'chat-a': [reference] },
      uploadsBySession: {}, uploadPathsBySession: {}, error: null
    })

    await expect(useAppStore.getState().sendPromptForSession('chat-a')).resolves.toBe(false)

    expect(useAppStore.getState().error).toBe(
      'This AgentsServer does not support @@bulletin yet. Update the server and try again.'
    )
    expect(useAppStore.getState().drafts['chat-a']).toBe(prompt)
  })

  it('keeps an explicit send targeted at its pane when focus changes', async () => {
    const pendingSend = deferred<{ session: Session; queued: boolean }>()
    const send = vi.fn(() => pendingSend.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      chatPanes: { primary: 'chat-a', secondary: 'chat-b' }, focusedChatPane: 'primary', selectedSessionId: 'chat-a',
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: {},
      drafts: { 'chat-a': 'Message A', 'chat-b': 'Message B' },
      uploadsBySession: {}, uploadPathsBySession: {}, chatReferencesBySession: {}, turnAdmissionTokens: {}
    })

    const request = useAppStore.getState().sendPromptForSession('chat-a')
    useAppStore.setState({ focusedChatPane: 'secondary', selectedSessionId: 'chat-b' })
    pendingSend.resolve({ session: sessionFor('chat-a'), queued: false })

    await expect(request).resolves.toBe(true)
    expect(send).toHaveBeenCalledWith(expect.objectContaining({ sessionId: 'chat-a', prompt: 'Message A' }))
    expect(useAppStore.getState().drafts['chat-a']).toBe('')
    expect(useAppStore.getState().drafts['chat-b']).toBe('Message B')
  })

  it('sends and consumes a ready attachment with an empty prompt', async () => {
    const send = vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    const image: AgentFile = { id: 'image-1', filename: 'screen.png', content_type: 'image/png' }
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], snapshots: {},
      drafts: { 'chat-a': '' }, uploadsBySession: { 'chat-a': [image] }, uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(true)

    expect(send).toHaveBeenCalledWith(expect.objectContaining({
      sessionId: 'chat-a', prompt: '', fileIds: ['image-1']
    }))
    expect(useAppStore.getState().uploadsBySession['chat-a']).toEqual([])
  })

  it('does not send an empty composer or race a pending upload', async () => {
    const send = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    const pending: NativeFileRef = { path: '/tmp/large.png', name: 'large.png', type: 'image/png' }
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], snapshots: {}, drafts: { 'chat-a': '' },
      uploadsBySession: {}, uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(false)
    useAppStore.setState({ drafts: { 'chat-a': 'Send with file' }, uploadPathsBySession: { 'chat-a': [pending] } })
    await expect(useAppStore.getState().sendPrompt()).resolves.toBe(false)

    expect(send).not.toHaveBeenCalled()
    expect(useAppStore.getState().drafts['chat-a']).toBe('Send with file')
    expect(useAppStore.getState().uploadPathsBySession['chat-a']).toEqual([pending])
  })
})

describe('attachment upload projection', () => {
  it('merges a successful upload into the current snapshot before live events arrive', async () => {
    const file: AgentFile = { id: 'image-1', filename: 'screen.png', content_type: 'image/png' }
    const upload = vi.fn().mockResolvedValue([file])
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { upload } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 0, switchingProfileId: null,
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) },
      uploadsBySession: {}, uploadPathsBySession: {}
    })
    const ref: NativeFileRef = { path: '/tmp/screen.png', name: 'screen.png', type: 'image/png' }

    await useAppStore.getState().attachPaths([ref])

    expect(upload).toHaveBeenCalledWith('chat-a', ['/tmp/screen.png'])
    expect(useAppStore.getState().uploadsBySession['chat-a']).toEqual([file])
    expect(useAppStore.getState().snapshots['chat-a'].files).toEqual([file])
    expect(useAppStore.getState().snapshots['chat-a'].filesTotal).toBe(1)
  })
})

describe('Command-Enter steering', () => {
  it('promotes a queued turn when its ID is carried by the queue event', async () => {
    const runNow = vi.fn().mockResolvedValue(true)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        turns: { send: vi.fn().mockResolvedValue({
          session: sessionFor('chat-a'),
          queued: true,
          event: eventFor('chat-a', 2, { type: 'turn_queued', queued_id: 'event-queue-id', prompt: 'Steer now' })
        }) },
        queue: { runNow, list: vi.fn().mockResolvedValue([]) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) }, error: null
    })

    await expect(useAppStore.getState().sendPrompt('Steer now', true)).resolves.toBe(true)

    expect(runNow).toHaveBeenCalledWith('chat-a', 'event-queue-id')
    expect(useAppStore.getState().error).toBeNull()
  })

  it('resolves the exact newly queued turn when older servers omit the ID from the response', async () => {
    const existing: QueuedTurn = { queued_id: 'existing', session_id: 'chat-a', prompt: 'Earlier', file_ids: [], position: 1 }
    const created: QueuedTurn = { queued_id: 'resolved-new', session_id: 'chat-a', prompt: 'Steer this exact prompt', file_ids: [], position: 2 }
    const runNow = vi.fn().mockResolvedValue(true)
    const list = vi.fn().mockResolvedValueOnce([existing, created]).mockResolvedValueOnce([existing])
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        turns: { send: vi.fn().mockResolvedValue({ session: sessionFor('chat-a'), queued: true }) },
        queue: { runNow, list }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': { ...snapshot('chat-a', [eventFor('chat-a', 1)]), queuedTurns: [existing] } }, error: null
    })

    await expect(useAppStore.getState().sendPrompt('Steer this exact prompt', true)).resolves.toBe(true)

    expect(runNow).toHaveBeenCalledWith('chat-a', 'resolved-new')
    expect(list).toHaveBeenCalledTimes(2)
    expect(useAppStore.getState().error).toBeNull()
  })
})

describe('older timeline paging', () => {
  it('accepts a proven correction in an overlapping older page without resurrecting its cached user turn', async () => {
    const corrected = providerInterruption({ id: 'chat-a-2', session_id: 'chat-a', seq: 2 })
    const legacy = { ...corrected, type: 'turn_started', provider_origin: undefined, prompt: '[Request interrupted by user]' }
    const first = eventFor('chat-a', 1)
    const last = eventFor('chat-a', 3)
    const older = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'), events: [first, corrected], queued_turns: [], has_more: false
    } satisfies TimelinePage)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true, value: { timeline: { older } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      selectedSessionId: 'chat-a',
      snapshots: { 'chat-a': snapshot('chat-a', [legacy, last], true) }
    })

    await expect(useAppStore.getState().loadOlder()).resolves.toBe(1)

    expect(useAppStore.getState().snapshots['chat-a'].events).toEqual([first, corrected, last])
  })

  it('uses and advances the persisted semantic boundary instead of the oldest raw event', async () => {
    const older = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'),
      events: [eventFor('chat-a', 60)],
      has_more: true,
      next_semantic_before: 42
    } satisfies TimelinePage)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { older } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      snapshots: {
        'chat-a': {
          ...snapshot('chat-a', [eventFor('chat-a', 100)], true),
          nextTimelineBefore: 75,
          semanticPaging: true
        }
      }
    })

    await useAppStore.getState().loadOlder()

    expect(older).toHaveBeenCalledWith('chat-a', 75, 120)
    expect(useAppStore.getState().snapshots['chat-a'].nextTimelineBefore).toBe(42)
  })

  it('merges against the current snapshot so streamed events are not discarded', async () => {
    const session = sessionFor('chat-a')
    let resolvePage!: (page: TimelinePage) => void
    const page = new Promise<TimelinePage>(resolve => { resolvePage = resolve })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { older: vi.fn(() => page) } }
    })
    useAppStore.setState({ selectedSessionId: 'chat-a', snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 10)], true) } })
    const pending = useAppStore.getState().loadOlder()
    useAppStore.setState(state => ({ snapshots: {
      ...state.snapshots,
      'chat-a': { ...state.snapshots['chat-a'], events: [...state.snapshots['chat-a'].events, eventFor('chat-a', 11)] }
    } }))
    resolvePage({ session, events: [eventFor('chat-a', 1)], has_more: false })
    await pending
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([1, 10, 11])
  })

  it('loads only one bounded history page per user gesture', async () => {
    const current = [eventFor('chat-a', 100), eventFor('chat-a', 101)]
    const older = vi.fn()
      .mockResolvedValue({ session: sessionFor('chat-a'), events: [eventFor('chat-a', 90)], has_more: true })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { timeline: { older } } as unknown as AgentsDockAPI })
    useAppStore.setState({ selectedSessionId: 'chat-a', snapshots: { 'chat-a': { ...snapshot('chat-a', current, true), generation: 7 } } })
    let publications = 0
    const unsubscribe = useAppStore.subscribe(() => { publications += 1 })
    await useAppStore.getState().loadOlder()
    unsubscribe()
    expect(older).toHaveBeenCalledTimes(1)
    expect(older).toHaveBeenCalledWith('chat-a', 100, 480)
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([90, 100, 101])
    expect(useAppStore.getState().snapshots['chat-a'].generation).toBe(7)
    expect(publications).toBe(1)
  })

  it('allows initial-view autofill to request a smaller semantic page', async () => {
    const older = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'),
      events: [eventFor('chat-a', 90)],
      has_more: true,
      next_semantic_before: 90
    } satisfies TimelinePage)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { older } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 100)], true) }
    })

    await useAppStore.getState().loadOlder(23)

    expect(older).toHaveBeenCalledWith('chat-a', 100, 23)
  })

  it('keeps explicitly requested older history resident while the chat is selected', async () => {
    const current = Array.from({ length: 720 }, (_, index) => eventFor('chat-a', index + 481))
    const historical = Array.from({ length: 480 }, (_, index) => eventFor('chat-a', index + 1))
    const older = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'),
      events: historical,
      has_more: false
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { older } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      snapshots: { 'chat-a': snapshot('chat-a', current, true) }
    })

    await expect(useAppStore.getState().loadOlder()).resolves.toBe(480)

    const events = useAppStore.getState().snapshots['chat-a'].events
    expect(events).toHaveLength(1_200)
    expect(events[0]?.seq).toBe(1)
    expect(events.at(-1)?.seq).toBe(1_200)
    expect(older).toHaveBeenCalledWith('chat-a', 481, 480)
  })
})

describe('provider history refresh', () => {
  it('replaces a proven import repair while preserving a same-prefix manual message', async () => {
    const prompt = 'scheduled monitor '.repeat(800)
    const legacy = eventFor('chat-a', 2, { type: 'turn_started', backend: 'claude',
      imported: true, run_id: 'import_history', prompt })
    const corrected: Event = { ...legacy, prompt: '', provider_history_repair: 'source_proven_import' }
    const manual = eventFor('chat-a', 3, { type: 'turn_started', backend: 'claude', prompt: prompt + ' manual tail' })
    const importHistory = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'), events: [corrected], has_more: false
    } satisfies TimelinePage)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true, value: { sessions: { importHistory } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-a')], snapshots: { 'chat-a': snapshot('chat-a', [legacy, manual]) }
    })
    await useAppStore.getState().importHistory('chat-a')
    expect(useAppStore.getState().snapshots['chat-a'].events).toEqual([corrected, manual])
    expect(mergeEvents([corrected, manual], [legacy])).toEqual([corrected, manual])
  })

  it('accepts a proven same-ID correction without losing live history or remounting the timeline', async () => {
    const corrected = providerInterruption({ id: 'chat-a-2', session_id: 'chat-a', seq: 2 })
    const legacy = { ...corrected, type: 'turn_started', provider_origin: undefined, prompt: '[Request interrupted by user]' }
    const first = eventFor('chat-a', 1)
    const latest = eventFor('chat-a', 3)
    const importHistory = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'), events: [first, corrected], queued_turns: [], has_more: false
    } satisfies TimelinePage)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true, value: { sessions: { importHistory } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': { ...snapshot('chat-a', [first, legacy, latest]), generation: 7, timelineListGeneration: 3 } }
    })

    await useAppStore.getState().importHistory('chat-a')

    const refreshed = useAppStore.getState().snapshots['chat-a']
    expect(refreshed.events).toEqual([first, corrected, latest])
    expect(refreshed.generation).toBe(8)
    expect(refreshed.timelineListGeneration).toBe(3)
  })

  it('requests an incremental refresh instead of force-replaying the transcript', async () => {
    const importHistory = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'),
      events: [eventFor('chat-a', 2)],
      queued_turns: [],
      has_more: false
    } satisfies TimelinePage)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { importHistory } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) }
    })

    await useAppStore.getState().importHistory('chat-a')

    expect(importHistory).toHaveBeenCalledWith('chat-a', false)
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([1, 2])
  })
})

describe('authoritative tail detection', () => {
  it('accepts a verified hidden-companion-only tail but still repairs missing or unverified history', () => {
    const companions = [
      providerControlCompanion({ id: 'history', session_id: 'chat-a', seq: 1, type: 'history_imported' }),
      providerControlCompanion({ id: 'terminal', session_id: 'chat-a', seq: 2, result_text: 'Historical import bookkeeping' })
    ]
    const verified = { ...snapshot('chat-a', companions), historyVerified: true, eventsTotal: 2 }
    expect(snapshotNeedsAuthoritativeTail(verified)).toBe(false)
    expect(snapshotNeedsAuthoritativeTail({ ...verified, historyVerified: false })).toBe(true)
    expect(snapshotNeedsAuthoritativeTail({ ...verified, historyDiscontinuity: true })).toBe(true)
    expect(snapshotNeedsAuthoritativeTail({ ...verified, events: [] })).toBe(true)
    expect(snapshotNeedsAuthoritativeTail({
      ...verified, events: [...companions, eventFor('chat-a', 3, { type: 'raw_event' })]
    })).toBe(true)
  })

  it('accepts a control-only authoritative tail without requesting another history recovery', () => {
    const controlOnly = {
      ...snapshot('chat-a', [providerInterruption({ session_id: 'chat-a' })]),
      historyVerified: true,
      eventsTotal: 1
    }
    expect(snapshotNeedsAuthoritativeTail(controlOnly)).toBe(false)
  })

  it('uses event metadata instead of projecting the full timeline', () => {
    const visible = snapshot('chat-a', [
      eventFor('chat-a', 1, { type: 'tool_finished', text: undefined, output: 'x'.repeat(200_000) })
    ])
    expect(snapshotNeedsAuthoritativeTail(visible)).toBe(false)

    const hidden = snapshot('chat-a', [eventFor('chat-a', 1, { type: 'raw_event' })])
    hidden.session = { ...hidden.session, latest_agent_event_seq: 2 }
    expect(snapshotNeedsAuthoritativeTail(hidden)).toBe(true)
  })
})

describe('selected live timeline', () => {
  async function initializeLiveEventHandlers(): Promise<Map<string, (payload: any) => void>> {
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null,
          sessions: [],
          jobs: [],
          runtimeCatalog: null,
          folderOrder: [],
          collapsedFolders: [],
          archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: {
          on: vi.fn((channel: string, handler: (payload: any) => void) => {
            handlers.set(channel, handler)
            return () => {}
          })
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false,
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {}
    })
    await useAppStore.getState().initialize()
    useAppStore.setState({
      selectedSessionId: 'chat-a',
      chatPanes: { primary: 'chat-a', secondary: null },
      focusedChatPane: 'primary',
      sessions: [sessionFor('chat-a')],
      snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) }
    })
    return handlers
  }

  it('uses the subscribed server catalog after showing the cached model choices', async () => {
    const handlers = await initializeLiveEventHandlers()
    const id = 'chat-a'
    const catalog = { configured: true, available: true, base_url: 'https://provider.example/v1', credential_id: 'first', model: 'chat', models: [{ value: 'chat', label: 'Chat' }] }
    const chat: Session = { ...sessionFor(id), codex_provider: 'custom', codex_provider_catalog: catalog }
    const page = { ...snapshot(id, [eventFor(id, 1)]), session: chat, historyVerified: false }
    useAppStore.setState({ sessions: [chat], snapshots: { [id]: page } })
    const update = (source: string, next: typeof catalog) => handlers.get('server:timeline')?.({
      profileId: null, profileGeneration: 0, sessionId: id, source, mode: 'merge',
      snapshot: { ...page, historyVerified: source === 'server', session: { ...chat, codex_provider_catalog: next } }
    })

    const updated = { ...catalog, models: [{ value: 'added', label: 'Added' }] }
    update('server', updated)
    expect(useAppStore.getState().sessions[0].codex_provider_catalog).toEqual(updated)
    update('cache', catalog)
    expect(useAppStore.getState().sessions[0].codex_provider_catalog).toEqual(updated)
    update('server', { ...catalog, credential_id: 'other' })
    update('server', { ...catalog, base_url: 'https://other.example/v1' })
    expect(useAppStore.getState().sessions[0].codex_provider_catalog).toEqual(updated)
    update('server', { ...updated, models: [] })
    expect(useAppStore.getState().sessions[0].codex_provider_catalog?.models).toEqual([])
  })

  it('installs wheel tracking as a passive capture listener', async () => {
    const addEventListener = vi.spyOn(window, 'addEventListener')
    await initializeLiveEventHandlers()
    expect(addEventListener).toHaveBeenCalledWith(
      'wheel',
      expect.any(Function),
      { capture: true, passive: true }
    )
    addEventListener.mockRestore()
  })

  it.each([false, true])('keeps a live-accepted prompt consumed when its HTTP response fails (steer=%s)', async steer => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const pendingSend = deferred<never>()
      const send = vi.fn(() => pendingSend.promise)
      const runNow = vi.fn().mockResolvedValue(true)
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: { ...window.agentsDock, turns: { send }, queue: { runNow, list: vi.fn().mockResolvedValue([]) } }
      })
      useAppStore.setState({
        drafts: { 'chat-a': 'Already accepted' }, uploadsBySession: {}, uploadPathsBySession: {},
        chatReferencesBySession: {}, teamReferencesBySession: {},
        turnAdmissionTokens: {}, pendingTurnSubmissions: {}, error: null
      })
      const request = useAppStore.getState().sendPrompt(undefined, steer)
      handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0,
        event: eventFor('chat-a', 2, {
          type: steer ? 'turn_queued' : 'turn_started', prompt: 'Already accepted', file_ids: [],
          ...(steer ? { queued_id: 'accepted-queue', position: 1 } : {})
        })
      })
      pendingSend.reject(new Error('HTTP response connection closed'))

      await expect(request).resolves.toBe(true)
      expect(useAppStore.getState().drafts['chat-a']).toBe('')
      expect(useAppStore.getState().pendingTurnSubmissions['chat-a']).toBeUndefined()
      expect(useAppStore.getState().turnAdmissionTokens['chat-a']).toBeUndefined()
      expect(useAppStore.getState().error).toBeNull()
      expect(send).toHaveBeenCalledTimes(1)
      if (steer) expect(runNow).toHaveBeenCalledWith('chat-a', 'accepted-queue')
      else expect(runNow).not.toHaveBeenCalled()
    } finally {
      vi.useRealTimers()
    }
  })

  it('refreshes the open Canvas when a comment side chat changes or the chat stream reconnects', async () => {
    const handlers = await initializeLiveEventHandlers()
    const refreshed: string[] = []
    const listener: EventListener = event => refreshed.push((event as CustomEvent<{ sessionId: string }>).detail.sessionId)
    window.addEventListener('agentsdock:canvases-changed', listener)
    try {
      handlers.get('canvas-comments:changed')?.({ profileId: null, profileGeneration: 0, sessionId: 'chat-a' })
      handlers.get('canvas-comments:changed')?.({ profileId: 'another-profile', profileGeneration: 0, sessionId: 'chat-b' })
      expect(refreshed).toEqual(['chat-a'])
      // A notice sent while the chat's stream was down is not replayed: the reconnect refreshes too.
      // 'live' sent again by a background refresh does not.
      const sync = (state: string) => handlers.get('server:sync')?.({ profileId: null, profileGeneration: 0, sessionId: 'chat-a', state })
      sync('live')
      sync('live')
      expect(refreshed).toEqual(['chat-a', 'chat-a'])
      sync('reconnecting')
      sync('live')
      expect(refreshed).toEqual(['chat-a', 'chat-a', 'chat-a'])
    } finally {
      window.removeEventListener('agentsdock:canvases-changed', listener)
    }
  })

  it('sends the same text again with a new request id once the lost send is seen to have run', async () => {
    const handlers = await initializeLiveEventHandlers()
    const send = vi.fn()
      .mockRejectedValueOnce(new Error('The operation was aborted due to timeout'))
      .mockResolvedValue({ session: sessionFor('chat-a') })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { ...window.agentsDock, turns: { send } } })
    useAppStore.setState({
      selectedSessionId: 'chat-a', chatPanes: { primary: 'chat-a', secondary: null },
      sessions: [sessionFor('chat-a')], snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) },
      drafts: {}, uploadsBySession: {}, uploadPathsBySession: {}, turnAdmissionTokens: {}, pendingTurnSubmissions: {}
    })
    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'continue')).resolves.toBe(false)
    // The server ran it after all: its turn arrives on the stream.
    handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: eventFor('chat-a', 2, { type: 'turn_started', prompt: 'continue', file_ids: [] }) })
    await expect(useAppStore.getState().sendPromptForSession('chat-a', 'continue')).resolves.toBe(true)

    const ids = send.mock.calls.map(([input]) => input.clientRequestId)
    expect(ids[1]).not.toBe(ids[0])
  })

  it('updates an OpenCode provider binding and reset in the live session without a refresh', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const session: Session = { ...sessionFor('chat-a'), backend: 'opencode', latest_event_seq: 0 }
      useAppStore.setState({ sessions: [session], snapshots: { 'chat-a': { ...snapshot('chat-a', []), session } } })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0,
        event: eventFor('chat-a', 1, { type: 'provider_session', backend: 'opencode', provider_session_id: 'ses-native' }) })
      await vi.advanceTimersByTimeAsync(1_000)
      expect(useAppStore.getState().sessions[0]).toMatchObject({ opencode_session_id: 'ses-native', backend_locked: true })
      expect(useAppStore.getState().snapshots['chat-a'].session.opencode_session_id).toBe('ses-native')
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0,
        event: eventFor('chat-a', 2, { type: 'provider_session_reset', backend: 'opencode', previous_provider_session_id: 'ses-native' }) })
      await vi.advanceTimersByTimeAsync(1_000)
      expect(useAppStore.getState().sessions[0]).toMatchObject({ opencode_session_id: null, session_id: null, backend_locked: true })
    } finally { vi.useRealTimers() }
  })

  it('drops a history_rewound range from the live snapshot and restarts the list epoch', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const events = [1, 2, 3, 4, 5].map(seq => eventFor('chat-a', seq))
      useAppStore.setState({ snapshots: { 'chat-a': { ...snapshot('chat-a', events), generation: 4, timelineListGeneration: 1, eventsTotal: 5 } } })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0,
        event: eventFor('chat-a', 6, {
          type: 'history_rewound', text: undefined, from_seq: 3, through_seq: 5,
          to_run_id: 'run-3', removed_events: 3, provider_rewind: 'codex_rollback'
        }) })
      await vi.advanceTimersByTimeAsync(1_000)
      const next = useAppStore.getState().snapshots['chat-a']
      expect(next.events.map(event => event.seq)).toEqual([1, 2, 6])
      expect(next.generation).toBe(5)
      expect(next.timelineListGeneration).toBe(2)
      expect(next.eventsTotal).toBe(2)
    } finally { vi.useRealTimers() }
  })

  it('lets emergency alerts interrupt input without pulling an unrelated input batch', async () => {
    vi.useFakeTimers()
    const editor = document.createElement('textarea')
    document.body.append(editor)
    try {
      const handlers = await initializeLiveEventHandlers()
      useAppStore.setState(state => ({
        connected: true,
        sessions: [...state.sessions, sessionFor('chat-b')],
        snapshots: { ...state.snapshots, 'chat-b': snapshot('chat-b', [eventFor('chat-b', 1)]) }
      }))
      editor.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'a' }))
      handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0, event: eventFor('chat-a', 2)
      })
      handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0,
        event: eventFor('chat-b', 2, { type: 'emergency_alert_raised' })
      })

      await vi.advanceTimersByTimeAsync(0)
      expect(useAppStore.getState().snapshots['chat-b'].events.at(-1)?.seq).toBe(2)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(1)
      await vi.advanceTimersByTimeAsync(1_000)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(2)
    } finally {
      editor.remove()
      vi.useRealTimers()
    }
  })

  it('tracks live standalone job_ran in health.active_runs and clears both activeSessionIds and health on stopTurnForSession', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const stop = vi.fn().mockResolvedValue({ ok: true, stopped: true, pending: false })
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: { ...window.agentsDock, turns: { stop } }
      })
      useAppStore.setState({
        connected: true,
        activeSessionIds: new Set(),
        stoppingSessionIds: new Set(),
        health: { ok: true, active: [], active_sessions: [], active_runs: [] }
      })

      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 2, {
          type: 'job_ran',
          job_id: 'job-standalone-1',
          run_id: 'run-standalone-1',
          run_session_id: 'run-chat-1'
        })
      })
      await vi.advanceTimersByTimeAsync(0)

      expect(useAppStore.getState().activeSessionIds.has('run-chat-1')).toBe(true)
      expect(useAppStore.getState().health?.active).toContain('run-chat-1')
      expect(useAppStore.getState().health?.active_sessions).toContain('run-chat-1')
      expect(useAppStore.getState().health?.active_runs).toEqual([
        { session_id: 'run-chat-1', run_id: 'run-standalone-1' }
      ])

      await useAppStore.getState().stopTurnForSession('run-chat-1')

      expect(stop).toHaveBeenCalledWith('run-chat-1')
      expect(useAppStore.getState().activeSessionIds.has('run-chat-1')).toBe(false)
      expect(useAppStore.getState().health?.active).not.toContain('run-chat-1')
      expect(useAppStore.getState().health?.active_sessions).not.toContain('run-chat-1')
      expect(useAppStore.getState().health?.active_runs).toEqual([])
    } finally {
      vi.useRealTimers()
    }
  })

  it('coalesces duplicate ingress and publishes no state for an existing event', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      useAppStore.setState({
        connected: true,
        syncSessionId: 'chat-a',
        syncStatus: 'live',
        syncError: null,
        connectionError: null
      })
      const changed = vi.fn()
      const unsubscribe = useAppStore.subscribe(changed)
      const duplicate = eventFor('chat-a', 1)
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: duplicate })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: { ...duplicate } })
      await vi.advanceTimersByTimeAsync(40)
      expect(changed).not.toHaveBeenCalled()
      unsubscribe()
    } finally {
      vi.useRealTimers()
    }
  })

  it('does not replace streamed activity with cached health on a connection-only notice', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const idleHealth: Health = { ok: true, api_contract_version: 8, websocket_runtime: true, active: [] }
      useAppStore.setState({ connected: true, health: idleHealth, activeSessionIds: new Set() })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: {
        ...eventFor('chat-a', 2), type: 'turn_started', run_id: 'wake-run', purpose: 'chat_mailbox_wake', prompt: ''
      } })
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)
      handlers.get('server:connection')?.({ profileId: null, profileGeneration: 0, connected: true })
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)
      // An explicit fresh health result still has authority to settle a run
      // whose terminal was missed. Main fences older in-flight responses.
      handlers.get('server:connection')?.({ profileId: null, profileGeneration: 0, connected: true, health: idleHealth })
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(false)
    } finally {
      vi.useRealTimers()
    }
  })

  it('reconciles activeSessionIds and health from authoritative server:timeline and server:sessions updates without regressing newer live events', async () => {
    const handlers = await initializeLiveEventHandlers()
    const baseHealth: Health = {
      ok: true,
      api_contract_version: 8,
      websocket_runtime: true,
      active: ['chat-a'],
      active_sessions: ['chat-a'],
      active_runs: [{ session_id: 'chat-a', run_id: 'run-1' }]
    }
    const baseSession: Session = { ...sessionFor('chat-a'), latest_event_seq: 10 }
    useAppStore.setState({
      connected: true,
      health: baseHealth,
      sessions: [baseSession],
      activeSessionIds: new Set(['chat-a']),
      snapshots: {
        'chat-a': {
          session: baseSession,
          events: [eventFor('chat-a', 10, { type: 'turn_started', run_id: 'run-1' })],
          eventsTotal: 1,
          hasMoreEvents: false,
          queuedTurns: [],
          files: [],
          filesTotal: 0,
          generation: 1,
          cachedAt: 1
        }
      }
    })

    // 1. A cached snapshot must never clear live activity.
    handlers.get('server:timeline')?.({
      profileId: null,
      profileGeneration: 0,
      sessionId: 'chat-a',
      source: 'cache',
      mode: 'merge',
      snapshot: {
        session: { ...baseSession, running: false, latest_event_seq: 11 },
        events: [eventFor('chat-a', 11, { type: 'turn_finished', run_id: 'run-1' })],
        eventsTotal: 2,
        hasMoreEvents: false,
        queuedTurns: [],
        files: [],
        filesTotal: 0,
        generation: 1,
        cachedAt: 1
      }
    })
    expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)

    // 2. An authoritative server timeline snapshot without `session.running` (Python Hub)
    //    ending in `turn_finished` clears both activeSessionIds and health.active.
    handlers.get('server:timeline')?.({
      profileId: null,
      profileGeneration: 0,
      sessionId: 'chat-a',
      source: 'server',
      mode: 'merge',
      snapshot: {
        session: { ...baseSession, latest_event_seq: 11 },
        events: [eventFor('chat-a', 11, { type: 'turn_finished', run_id: 'run-1' })],
        eventsTotal: 2,
        hasMoreEvents: false,
        queuedTurns: [],
        files: [],
        filesTotal: 0,
        generation: 1,
        cachedAt: 1
      }
    })
    expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(false)
    expect(useAppStore.getState().health?.active).toEqual([])
    expect(useAppStore.getState().health?.active_runs).toEqual([])

    // 3. `server:sessions` with explicit `running: true` activates the session, and a stale
    //    `running: false` behind resident live events (seq 12 > summary seq 11) is ignored.
    handlers.get('server:sessions')?.({
      profileId: null,
      profileGeneration: 0,
      sessions: [{ ...baseSession, running: true, latest_event_seq: 12 }]
    })
    expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)
    const activeRef = useAppStore.getState().activeSessionIds
    // Reference-stable when unchanged.
    handlers.get('server:sessions')?.({
      profileId: null,
      profileGeneration: 0,
      sessions: [{ ...baseSession, running: true, latest_event_seq: 12 }]
    })
    expect(useAppStore.getState().activeSessionIds).toBe(activeRef)
    // Advance resident snapshot to seq 12 and send stale summary seq 11 with running: false.
    useAppStore.setState(state => ({
      snapshots: {
        ...state.snapshots,
        'chat-a': {
          ...state.snapshots['chat-a'],
          events: [...state.snapshots['chat-a'].events, eventFor('chat-a', 12, { type: 'turn_started', run_id: 'run-2' })]
        }
      }
    }))
    handlers.get('server:sessions')?.({
      profileId: null,
      profileGeneration: 0,
      sessions: [{ ...baseSession, running: false, latest_event_seq: 11 }]
    })
    expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)

    // 4. Fresh `server:sessions` summary at seq >= resident clears activeSessionIds and health.
    handlers.get('server:sessions')?.({
      profileId: null,
      profileGeneration: 0,
      sessions: [{ ...baseSession, running: false, latest_event_seq: 13 }]
    })
    expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(false)
    expect(useAppStore.getState().health?.active).toEqual([])
  })

  it.each(['turn_started', 'turn_finished'])('does not let pending %s activity override a newer explicit health result', async type => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const wasStart = type === 'turn_started'
      useAppStore.setState({ connected: true, health: { ok: true, active: wasStart ? [] : ['chat-a'] },
        activeSessionIds: new Set(wasStart ? [] : ['chat-a']) })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0,
        activeSession: wasStart, activeRunId: wasStart ? 'older-run' : null,
        event: { ...eventFor('chat-a', 2), type, run_id: 'older-run' }
      })
      // No timer advance: Health arrives while the lifecycle event is still
      // waiting for its normal transcript batch, possibly during typing.
      const freshHealth: Health = { ok: true, active: wasStart ? [] : ['chat-a'],
        active_runs: wasStart ? [] : [{ session_id: 'chat-a', run_id: 'newer-run' }] }
      handlers.get('server:connection')?.({ profileId: null, profileGeneration: 0, connected: true, health: freshHealth })
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(1)
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(!wasStart)
      expect(useAppStore.getState().health).toBe(freshHealth)
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it('does not let another profile health supersede pending activity', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      useAppStore.setState({ activeSessionIds: new Set() })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0,
        activeSession: true, activeRunId: 'current-run',
        event: { ...eventFor('chat-a', 2), type: 'turn_started', run_id: 'current-run' }
      })
      handlers.get('server:connection')?.({ profileId: 'other', profileGeneration: 1, connected: true, health: { ok: true, active: [] } })
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)
    } finally {
      vi.useRealTimers()
    }
  })

  it('keeps main-process run ownership for a delayed terminal and then accepts the current completion', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      useAppStore.setState({ activeSessionIds: new Set(['chat-a']), health: {
        ok: true, active: ['chat-a'], active_runs: [{ session_id: 'chat-a', run_id: 'previous-run' }]
      } })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0,
        activeSession: true, activeRunId: 'current-run',
        event: { ...eventFor('chat-a', 2), type: 'turn_started', run_id: 'current-run' }
      })
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().health?.active_runs).toEqual([{ session_id: 'chat-a', run_id: 'current-run' }])
      const publish = (seq: number, run: string, activeSession: boolean) => handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0, activeSession, activeRunId: activeSession ? 'current-run' : null,
        event: { ...eventFor('chat-a', seq), type: 'turn_finished', run_id: run }
      })
      publish(3, 'previous-run', true)
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(true)
      expect(useAppStore.getState().health?.active_runs).toEqual([{ session_id: 'chat-a', run_id: 'current-run' }])
      publish(4, 'current-run', false)
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds.has('chat-a')).toBe(false)
      expect(useAppStore.getState().health?.active_runs).toEqual([])
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(4)
    } finally {
      vi.useRealTimers()
    }
  })

  it.each([false, true])('keeps a proven live repair neutral and deduplicated when legacy arrives first: %s', async legacyFirst => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const activeSessionIds = new Set<string>()
      const session = useAppStore.getState().sessions[0]
      useAppStore.setState({ activeSessionIds })
      const corrected = providerInterruption({ id: 'chat-a-2', session_id: 'chat-a', seq: 2 })
      const legacy = { ...corrected, type: 'turn_started', provider_origin: undefined, prompt: '[Request interrupted by user]' }
      for (const incoming of legacyFirst ? [legacy, corrected] : [corrected, legacy]) {
        handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: incoming })
      }
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds).toBe(activeSessionIds)
      expect(useAppStore.getState().snapshots['chat-a'].events).toEqual([eventFor('chat-a', 1), corrected])
      expect(useAppStore.getState().sessions[0]).toBe(session)

      // A stale subsequent echo cannot restart the chat before the merge
      // preserves the already-proven correction in its resident snapshot.
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: legacy })
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().activeSessionIds).toBe(activeSessionIds)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)).toBe(corrected)
    } finally {
      vi.useRealTimers()
    }
  })

  it('batches imported interruption metadata as nonurgent history without changing the running session', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const activeSessionIds = new Set(['chat-a'])
      useAppStore.setState({ activeSessionIds })
      const control = providerInterruption({ session_id: 'chat-a', seq: 2 })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: control })
      await vi.advanceTimersByTimeAsync(39)
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(1)
      await vi.advanceTimersByTimeAsync(1)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)).toBe(control)
      expect(useAppStore.getState().activeSessionIds).toBe(activeSessionIds)
    } finally {
      vi.useRealTimers()
    }
  })

  it.each(['provider_interruption', 'history_imported', 'turn_finished'])('preserves queued turns and a queue request when %s control metadata retains queue fields', async type => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      const queuedTurns: QueuedTurn[] = [
        { queued_id: 'queued-1', session_id: 'chat-a', prompt: 'First', file_ids: [], position: 1, paused: false },
        { queued_id: 'queued-2', session_id: 'chat-a', prompt: 'Second', file_ids: [], position: 2, paused: true, pause_reason: 'stopped' }
      ]
      useAppStore.setState(state => ({
        connected: true,
        activeSessionIds: new Set(['chat-a']),
        snapshots: { ...state.snapshots, 'chat-a': { ...state.snapshots['chat-a'], queuedTurns } }
      }))
      const activeSessionIds = useAppStore.getState().activeSessionIds
      const request = useAppStore.getState().beginQueuedTurnsRequest('chat-a')
      const controlFields: Partial<Event> = {
        session_id: 'chat-a', seq: 2, queued_id: 'queued-1', queued_ids: ['queued-1', 'queued-2'],
        positions: [{ queued_id: 'queued-1', position: 2 }, { queued_id: 'queued-2', position: 1 }]
      }
      const control = type === 'provider_interruption'
        ? providerInterruption(controlFields)
        : providerControlCompanion({ ...controlFields, type })
      const stale: Event = type === 'provider_interruption'
        ? { ...control, type: 'turn_started', provider_origin: undefined }
        : { ...control, metadata_only: undefined, imported: type === 'history_imported' ? undefined : true }
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: control })
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: stale })
      await vi.advanceTimersByTimeAsync(40)
      handlers.get('server:event')?.({ profileId: null, profileGeneration: 0, event: stale })
      await vi.advanceTimersByTimeAsync(40)

      expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toBe(queuedTurns)
      expect(useAppStore.getState().activeSessionIds).toBe(activeSessionIds)
      expect(useAppStore.getState().applyQueuedTurnsResponse('chat-a', request, queuedTurns)).toBe(true)
    } finally {
      vi.useRealTimers()
    }
  })

  it('bounds each ingress flush at 512 events without losing the remainder', async () => {
    vi.useFakeTimers()
    try {
      const handlers = await initializeLiveEventHandlers()
      useAppStore.setState({ connected: true })
      const observedLengths: number[] = []
      const unsubscribe = useAppStore.subscribe(state => {
        observedLengths.push(state.snapshots['chat-a']?.events.length ?? 0)
      })
      for (let seq = 2; seq <= 601; seq += 1) {
        handlers.get('server:event')?.({
          profileId: null, profileGeneration: 0, event: eventFor('chat-a', seq)
        })
      }

      // Capacity is enforced during ingress, before timers get a chance to run.
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(513)
      expect(observedLengths).toEqual([513])
      await vi.advanceTimersByTimeAsync(39)
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(513)
      await vi.advanceTimersByTimeAsync(1)
      expect(useAppStore.getState().snapshots['chat-a'].events).toHaveLength(601)
      expect(observedLengths).toEqual([513, 601])
      unsubscribe()
    } finally {
      vi.useRealTimers()
    }
  })

  it('clears a pending live timer and batch when the profile generation changes', async () => {
    vi.useFakeTimers()
    const editor = document.createElement('textarea')
    document.body.append(editor)
    try {
      const handlers = await initializeLiveEventHandlers()
      editor.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'a' }))
      handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0, event: eventFor('chat-a', 2)
      })
      expect(vi.getTimerCount()).toBeGreaterThan(0)
      useAppStore.setState({ selectedSessionId: null, chatPanes: { primary: null, secondary: null } })
      handlers.get('server:profiles')?.({ activeProfileId: null, profiles: [], profileGeneration: 1 })
      expect(vi.getTimerCount()).toBe(0)
      await vi.advanceTimersByTimeAsync(1_000)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(1)
    } finally {
      editor.remove()
      vi.useRealTimers()
    }
  })

  it('defers noncritical live rendering until text input is quiet', async () => {
    vi.useFakeTimers()
    const editor = document.createElement('textarea')
    document.body.append(editor)
    try {
      const handlers = await initializeLiveEventHandlers()
      editor.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'a' }))
      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 2)
      })

      await vi.advanceTimersByTimeAsync(999)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(1)
      await vi.advanceTimersByTimeAsync(1)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(2)
    } finally {
      editor.remove()
      vi.useRealTimers()
    }
  })

  it('never flushes ordinary events through continuous input and resumes after quiet', async () => {
    vi.useFakeTimers()
    const editor = document.createElement('textarea')
    document.body.append(editor)
    try {
      const handlers = await initializeLiveEventHandlers()
      editor.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'a' }))
      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 2)
      })
      for (let elapsed = 100; elapsed <= 2_000; elapsed += 100) {
        await vi.advanceTimersByTimeAsync(100)
        editor.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'a' }))
      }
      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 3)
      })
      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 4, { type: 'turn_finished' })
      })
      await vi.advanceTimersByTimeAsync(999)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(1)
      await vi.advanceTimersByTimeAsync(1)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(4)
    } finally {
      editor.remove()
      vi.useRealTimers()
    }
  })

  it('does not publish equivalent connection and sync heartbeats to store subscribers', async () => {
    const handlers = await initializeLiveEventHandlers()
    const health: Health = {
      ok: true,
      api_contract_version: 8,
      websocket_runtime: true,
      active: ['chat-a']
    }
    useAppStore.setState({
      connected: true,
      health,
      activeSessionIds: new Set(['chat-a']),
      syncSessionId: 'chat-a',
      syncStatus: 'live',
      syncError: null,
      syncBySession: { 'chat-a': { status: 'live', error: null } },
      connectionError: null
    })
    const changed = vi.fn()
    const unsubscribe = useAppStore.subscribe(changed)
    try {
      handlers.get('server:sync')?.({
        profileId: null,
        profileGeneration: 0,
        sessionId: 'chat-a',
        state: 'live'
      })
      handlers.get('server:connection')?.({
        profileId: null,
        profileGeneration: 0,
        connected: true,
        health: { ...health, active: ['chat-a'] }
      })
      expect(changed).not.toHaveBeenCalled()
      expect(useAppStore.getState().health).toBe(health)
    } finally {
      unsubscribe()
    }
  })

  it('retains the stable prefix needed for incremental projection while coalescing stream events', async () => {
    vi.useFakeTimers()
    try {
      const handlers = new Map<string, (payload: any) => void>()
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: {
          bootstrap: vi.fn().mockResolvedValue({
            settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
            health: null,
            sessions: [],
            jobs: [],
            runtimeCatalog: null,
            folderOrder: [],
            collapsedFolders: [],
            archivedCollapsed: false
          }),
          native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
          events: {
            on: vi.fn((channel: string, handler: (payload: any) => void) => {
              handlers.set(channel, handler)
              return () => {}
            })
          }
        } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        initialized: false,
        activeProfileId: null,
        profileGeneration: 0,
        switchingProfileId: null,
        selectedSessionId: null,
        sessions: [],
        snapshots: {}
      })
      await useAppStore.getState().initialize()
      useAppStore.setState({
        selectedSessionId: 'chat-a',
        sessions: [sessionFor('chat-a')],
        snapshots: { 'chat-a': snapshot('chat-a', []) }
      })

      handlers.get('server:timeline')?.({
        profileId: null,
        profileGeneration: 0,
        sessionId: 'chat-a',
        snapshot: snapshot('chat-a', Array.from({ length: 1_200 }, (_, index) => eventFor('chat-a', index + 1))),
        source: 'server',
        mode: 'replace'
      })

      let events = useAppStore.getState().snapshots['chat-a'].events
      expect(events).toHaveLength(1_200)
      expect(events[0]?.seq).toBe(1)
      expect(events.at(-1)?.seq).toBe(1_200)

      for (let seq = 1_201; seq <= 1_210; seq += 1) {
        handlers.get('server:event')?.({
          profileId: null,
          profileGeneration: 0,
          event: eventFor('chat-a', seq)
        })
      }
      await vi.advanceTimersByTimeAsync(39)
      expect(useAppStore.getState().snapshots['chat-a'].events.at(-1)?.seq).toBe(1_200)
      await vi.advanceTimersByTimeAsync(1)

      events = useAppStore.getState().snapshots['chat-a'].events
      expect(events).toHaveLength(1_210)
      expect(events[0]?.seq).toBe(1)
      expect(events.at(-1)?.seq).toBe(1_210)
    } finally {
      vi.useRealTimers()
    }
  })

  it('retries a transient target-queue refresh when a cross-chat delivery becomes queued', async () => {
    vi.useFakeTimers()
    try {
      const handlers = new Map<string, (payload: any) => void>()
      const delivery: QueuedTurn = {
        queued_id: 'queued-cross-chat', session_id: 'chat-a',
        prompt: 'Agent-authored same-server handoff',
        display_prompt: 'Agent-authored same-server handoff',
        file_ids: [], position: 2, purpose: 'cross_chat_handoff_delivery'
      }
      const list = vi.fn()
        .mockRejectedValueOnce(new Error('temporary queue read failure'))
        .mockResolvedValue([delivery])
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: {
          bootstrap: vi.fn().mockResolvedValue({
            settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
            health: null, sessions: [], jobs: [], runtimeCatalog: null,
            folderOrder: [], collapsedFolders: [], archivedCollapsed: false
          }),
          native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
          queue: { list },
          events: {
            on: vi.fn((channel: string, handler: (payload: any) => void) => {
              handlers.set(channel, handler)
              return () => {}
            })
          }
        } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        initialized: false, activeProfileId: null, profileGeneration: 0,
        switchingProfileId: null, selectedSessionId: null, sessions: [], snapshots: {}
      })
      await useAppStore.getState().initialize()
      useAppStore.setState({
        selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], connected: true,
        chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary',
        snapshots: { 'chat-a': snapshot('chat-a', []) }
      })

      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 4, {
          type: 'cross_chat_handoff_queued', queued_id: delivery.queued_id,
          source_session_id: 'chat-b', target_session_id: 'chat-a'
        })
      })
      await vi.advanceTimersByTimeAsync(40)
      expect(list).toHaveBeenCalledTimes(1)
      await vi.advanceTimersByTimeAsync(150)

      expect(list).toHaveBeenCalledTimes(2)
      expect(list).toHaveBeenLastCalledWith('chat-a')
      expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual([delivery])

      list.mockReset()
      list.mockRejectedValue(new Error('persistent queue read failure'))
      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 5, {
          type: 'cross_chat_handoff_queued', queued_id: 'queued-cross-chat-2',
          source_session_id: 'chat-b', target_session_id: 'chat-a'
        })
      })
      await vi.advanceTimersByTimeAsync(40 + 150 + 600)
      expect(list).toHaveBeenCalledTimes(3)
      expect(useAppStore.getState().syncBySession['chat-a']).toEqual(expect.objectContaining({
        status: 'live', error: expect.stringMatching(/incoming delivery queue could not be refreshed/i)
      }))

      list.mockReset()
      list.mockResolvedValue([delivery])
      await vi.advanceTimersByTimeAsync(1_000)
      handlers.get('server:sync')?.({
        profileId: null, profileGeneration: 0, sessionId: 'chat-a', state: 'live'
      })
      await vi.advanceTimersByTimeAsync(0)
      expect(list).not.toHaveBeenCalled()
      expect(useAppStore.getState().syncBySession['chat-a']?.error).toMatch(/incoming delivery queue/i)

      await vi.advanceTimersByTimeAsync(4_000)
      handlers.get('server:sync')?.({
        profileId: null, profileGeneration: 0, sessionId: 'chat-a', state: 'live'
      })
      await vi.advanceTimersByTimeAsync(0)
      expect(list).toHaveBeenCalledOnce()
      expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual([delivery])
      expect(useAppStore.getState().syncBySession['chat-a']).toEqual({ status: 'live', error: null })
    } finally {
      vi.useRealTimers()
    }
  })

  it('preserves reconnecting sync state when queue HTTP recovery succeeds before a live stream signal', async () => {
    vi.useFakeTimers()
    try {
      const handlers = new Map<string, (payload: any) => void>()
      const delivery: QueuedTurn = {
        queued_id: 'queued-reconnect-recovery', session_id: 'chat-a', prompt: 'Incoming delivery',
        file_ids: [], position: 1, purpose: 'cross_chat_handoff_delivery'
      }
      const list = vi.fn()
        .mockRejectedValueOnce(new Error('queue unavailable 1'))
        .mockRejectedValueOnce(new Error('queue unavailable 2'))
        .mockRejectedValueOnce(new Error('queue unavailable 3'))
        .mockResolvedValue([delivery])
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: {
          bootstrap: vi.fn().mockResolvedValue({
            settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
            health: null, sessions: [], jobs: [], runtimeCatalog: null,
            folderOrder: [], collapsedFolders: [], archivedCollapsed: false
          }),
          native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
          queue: { list },
          events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
        } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        initialized: false, activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
        selectedSessionId: null, sessions: [], snapshots: {}, syncBySession: {}
      })
      await useAppStore.getState().initialize()
      useAppStore.setState({
        selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], connected: true,
        health: { ok: true, api_contract_version: 8, websocket_runtime: true },
        chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary',
        syncSessionId: 'chat-a', syncStatus: 'reconnecting', syncError: null,
        syncBySession: { 'chat-a': { status: 'reconnecting', error: null } },
        snapshots: { 'chat-a': snapshot('chat-a', []) }
      })

      handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0,
        event: eventFor('chat-a', 4, {
          type: 'cross_chat_handoff_queued', queued_id: delivery.queued_id,
          source_session_id: 'chat-b', target_session_id: 'chat-a'
        })
      })
      await vi.advanceTimersByTimeAsync(40 + 150 + 600)
      expect(list).toHaveBeenCalledTimes(3)
      expect(useAppStore.getState().syncBySession['chat-a']).toEqual(expect.objectContaining({
        status: 'reconnecting', error: expect.stringMatching(/incoming delivery queue/i)
      }))

      handlers.get('server:connection')?.({
        connected: false, profileId: null, profileGeneration: 0, error: 'Connection interrupted',
        health: { ok: true, api_contract_version: 8, websocket_runtime: true }
      })
      expect(useAppStore.getState().syncBySession['chat-a']?.status).toBe('offline')

      handlers.get('server:connection')?.({
        connected: true, profileId: null, profileGeneration: 0,
        health: { ok: true, api_contract_version: 8, websocket_runtime: true }
      })
      await vi.advanceTimersByTimeAsync(0)

      expect(list).toHaveBeenCalledTimes(4)
      expect(useAppStore.getState().syncBySession['chat-a']).toEqual({ status: 'syncing', error: null })
      expect(useAppStore.getState()).toEqual(expect.objectContaining({
        syncStatus: 'syncing', syncError: null
      }))
      expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toEqual([delivery])
    } finally {
      vi.useRealTimers()
    }
  })

  it('keeps missing WebSocket support authoritative over a pending queue warning and HTTP recovery', async () => {
    vi.useFakeTimers()
    try {
      const handlers = new Map<string, (payload: any) => void>()
      const delivery: QueuedTurn = {
        queued_id: 'queued-websocket-disabled', session_id: 'chat-a', prompt: 'Incoming delivery',
        file_ids: [], position: 1, purpose: 'cross_chat_handoff_delivery'
      }
      const list = vi.fn()
        .mockRejectedValueOnce(new Error('queue unavailable 1'))
        .mockRejectedValueOnce(new Error('queue unavailable 2'))
        .mockRejectedValueOnce(new Error('queue unavailable 3'))
        .mockResolvedValue([delivery])
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: {
          bootstrap: vi.fn().mockResolvedValue({
            settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
            health: null, sessions: [], jobs: [], runtimeCatalog: null,
            folderOrder: [], collapsedFolders: [], archivedCollapsed: false
          }),
          native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
          queue: { list },
          events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
        } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        initialized: false, activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
        selectedSessionId: null, sessions: [], snapshots: {}, syncBySession: {}
      })
      await useAppStore.getState().initialize()
      useAppStore.setState({
        selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')], connected: true,
        health: { ok: true, api_contract_version: 8, websocket_runtime: true },
        chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary',
        syncSessionId: 'chat-a', syncStatus: 'live', syncError: null,
        syncBySession: { 'chat-a': { status: 'live', error: null } },
        snapshots: { 'chat-a': snapshot('chat-a', []) }
      })

      handlers.get('server:event')?.({
        profileId: null, profileGeneration: 0,
        event: eventFor('chat-a', 4, {
          type: 'cross_chat_handoff_queued', queued_id: delivery.queued_id,
          source_session_id: 'chat-b', target_session_id: 'chat-a'
        })
      })
      await vi.advanceTimersByTimeAsync(40 + 150 + 600)
      expect(useAppStore.getState().syncBySession['chat-a']?.error).toMatch(/incoming delivery queue/i)

      handlers.get('server:connection')?.({
        connected: false, profileId: null, profileGeneration: 0, error: 'Connection interrupted',
        health: { ok: true, api_contract_version: 8, websocket_runtime: true }
      })
      handlers.get('server:connection')?.({
        connected: true, profileId: null, profileGeneration: 0,
        health: { ok: true, api_contract_version: 8, websocket_runtime: false }
      })

      expect(useAppStore.getState().syncBySession['chat-a']).toEqual(expect.objectContaining({
        status: 'error', error: expect.stringMatching(/missing WebSocket support/i)
      }))
      expect(useAppStore.getState()).toEqual(expect.objectContaining({
        syncStatus: 'error', syncError: expect.stringMatching(/missing WebSocket support/i)
      }))

      await vi.advanceTimersByTimeAsync(0)
      expect(list).toHaveBeenCalledTimes(4)
      expect(useAppStore.getState().syncBySession['chat-a']).toEqual(expect.objectContaining({
        status: 'error', error: expect.stringMatching(/missing WebSocket support/i)
      }))

      handlers.get('server:sync')?.({
        profileId: null, profileGeneration: 0, sessionId: 'chat-a', state: 'live'
      })
      expect(useAppStore.getState().syncBySession['chat-a']).toEqual(expect.objectContaining({
        status: 'error', error: expect.stringMatching(/missing WebSocket support/i)
      }))
      expect(useAppStore.getState().syncStatus).toBe('error')
    } finally {
      vi.useRealTimers()
    }
  })

  it('rejects a stale cross-chat queue refresh after a newer live queue event arrives', async () => {
    vi.useFakeTimers()
    try {
      const handlers = new Map<string, (payload: any) => void>()
      let resolveList!: (turns: QueuedTurn[]) => void
      const list = vi.fn(() => new Promise<QueuedTurn[]>(resolve => { resolveList = resolve }))
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: {
          bootstrap: vi.fn().mockResolvedValue({
            settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
            health: null, sessions: [], jobs: [], runtimeCatalog: null,
            folderOrder: [], collapsedFolders: [], archivedCollapsed: false
          }),
          native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
          queue: { list },
          events: {
            on: vi.fn((channel: string, handler: (payload: any) => void) => {
              handlers.set(channel, handler)
              return () => {}
            })
          }
        } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        initialized: false, activeProfileId: null, profileGeneration: 0,
        switchingProfileId: null, selectedSessionId: null, sessions: [], snapshots: {}
      })
      await useAppStore.getState().initialize()
      useAppStore.setState({
        selectedSessionId: 'chat-a', sessions: [sessionFor('chat-a')],
        snapshots: { 'chat-a': snapshot('chat-a', []) }
      })

      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 4, {
          type: 'cross_chat_handoff_queued', queued_id: 'queued-cross-chat',
          source_session_id: 'chat-b', target_session_id: 'chat-a'
        })
      })
      await vi.advanceTimersByTimeAsync(40)
      expect(list).toHaveBeenCalledWith('chat-a')

      handlers.get('server:event')?.({
        profileId: null,
        profileGeneration: 0,
        event: eventFor('chat-a', 5, {
          type: 'turn_queued', queued_id: 'queued-newer', prompt: 'Newer live queue state', position: 1
        })
      })
      resolveList([{
        queued_id: 'queued-stale', session_id: 'chat-a', prompt: 'Stale refresh', file_ids: [], position: 1
      }])
      await Promise.resolve()
      await vi.advanceTimersByTimeAsync(40)

      expect(useAppStore.getState().snapshots['chat-a'].queuedTurns).toMatchObject([{
        queued_id: 'queued-newer', prompt: 'Newer live queue state'
      }])
    } finally {
      vi.useRealTimers()
    }
  })

  it('appends a synchronous send response without sliding the active history window', async () => {
    const send = vi.fn().mockResolvedValue({
      session: sessionFor('chat-a'),
      queued: false,
      event: eventFor('chat-a', 1_201)
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { turns: { send } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      selectedSessionId: 'chat-a',
      sessions: [sessionFor('chat-a')],
      snapshots: {
        'chat-a': snapshot(
          'chat-a',
          Array.from({ length: 1_200 }, (_, index) => eventFor('chat-a', index + 1))
        )
      },
      drafts: {},
      uploadsBySession: {},
      uploadPathsBySession: {}
    })

    await expect(useAppStore.getState().sendPrompt('Continue')).resolves.toBe(true)

    const events = useAppStore.getState().snapshots['chat-a'].events
    expect(events).toHaveLength(1_201)
    expect(events[0]?.seq).toBe(1)
    expect(events.at(-1)?.seq).toBe(1_201)
  })
})

describe('chat selection', () => {
  it.each(['open', 'cached'])('hydrates custom model choices from %s but never across endpoint revisions', async source => {
    const id = `retained-${source}`
    const summary = { configured: true, available: true, base_url: 'https://provider.example/v1', credential_id: 'original', model: 'chat' }
    const detail = { ...summary, models: [{ value: 'review', label: 'Review' }], model_efforts: { review: [{ value: 'low', label: 'Low' }] } }
    const chat: Session = { ...sessionFor(id), title: 'Current', codex_provider: 'custom', codex_provider_catalog: summary }
    const page = { ...snapshot(id, [eventFor(id, 1)]), session: { ...chat, title: 'Old', codex_provider_catalog: detail } }
    const profile = profileFor(`custom-${source}`)
    const bootstrap = profileBootstrap(profile, [profile], 1, chat)
    const refresh = deferred<ProfileBootstrapPayload>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(bootstrap),
        servers: { refresh: vi.fn().mockReturnValue(refresh.promise) },
        timeline: {
          cached: vi.fn().mockResolvedValue(source === 'cached' ? page : null), open: vi.fn().mockResolvedValue(page),
          subscribe: vi.fn().mockResolvedValue(undefined), unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: { getScoped: vi.fn().mockResolvedValue(null), get: vi.fn().mockResolvedValue(null) },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
      chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      loadingSessionIds: new Set(), loadingSessionId: null, sessions: [], snapshots: {}
    })
    await useAppStore.getState().initialize()
    const loaded = useAppStore.getState().sessions
    expect(loaded[0]).toEqual({ ...chat, codex_provider_catalog: detail })
    refresh.resolve({ ...bootstrap, sessions: [{ ...chat, title: 'New' }] })
    await vi.waitFor(() => expect(useAppStore.getState().sessions[0].title).toBe('New'))
    expect(useAppStore.getState().sessions[0].codex_provider_catalog).toEqual(detail)
    expect(useAppStore.getState().snapshots[id].session.codex_provider_catalog).toEqual(detail)
    expect(reconcileSessions(loaded, [chat])).toBe(loaded)
    const changed = { ...chat, codex_provider_catalog: { ...summary, credential_id: 'replacement' } }
    expect(reconcileSessions(loaded, [changed])[0]).toEqual(changed)
    const emptied = { ...chat, codex_provider_catalog: { ...summary, models: [] } }
    expect(reconcileSessions(loaded, [emptied])[0]).toEqual(emptied)
  })

  it.each(['disk', 'prefetch'])('updates %s model choices from a fresh chat without overwriting a later refresh', async source => {
    const id = `models-${source}`
    const endpoint = { configured: true, available: true, base_url: 'https://provider.example/v1', credential_id: 'first', model: 'chat' }
    const chat: Session = { ...sessionFor(id), title: 'Current', codex_provider: 'custom', codex_provider_catalog: endpoint }
    const cached = { ...endpoint, models: [{ value: 'chat', label: 'Chat' }] }
    const updated = { ...cached, models: [...cached.models, { value: 'added', label: 'Added' }] }
    const page = {
      ...snapshot(id, [eventFor(id, 1)]),
      session: { ...chat, title: 'Old', codex_provider_catalog: { ...cached, available: false, model: 'old' } }
    }
    const fresh = { ...page, historyVerified: true, session: { ...page.session, codex_provider_catalog: updated } }
    const pending = deferred<SessionSnapshot>()
    const open = vi.fn().mockResolvedValueOnce(fresh).mockReturnValueOnce(pending.promise)
    const cleared = { ...endpoint, models: [] }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        timeline: { cached: vi.fn().mockResolvedValue(page), open, subscribe: vi.fn().mockResolvedValue(undefined) },
        sessions: { list: vi.fn().mockResolvedValue([{ ...chat, codex_provider_catalog: cleared }]) },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      sessions: [chat], snapshots: {}
    })
    if (source === 'prefetch') await useAppStore.getState().prefetchSession(id)
    await useAppStore.getState().selectSession(id)
    expect(useAppStore.getState().sessions[0].codex_provider_catalog).toEqual(cached)
    expect(open).not.toHaveBeenCalled()
    await useAppStore.getState().reloadSession(id)
    expect(useAppStore.getState().sessions[0]).toEqual({ ...chat, codex_provider_catalog: updated })

    const delayed = useAppStore.getState().reloadSession(id)
    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(2))
    await useAppStore.getState().refreshSessions(chat)
    pending.resolve(fresh)
    await delayed
    expect(useAppStore.getState().sessions[0].codex_provider_catalog).toEqual(cleared)
  })

  it('loads split panes independently when their requests resolve out of order', async () => {
    const cacheA = deferred<SessionSnapshot | null>()
    const cacheB = deferred<SessionSnapshot | null>()
    const cached = vi.fn((sessionId: string) => sessionId === 'chat-a' ? cacheA.promise : cacheB.promise)
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { cached, subscribe, open: vi.fn(), unsubscribe: vi.fn().mockResolvedValue(undefined) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      loadingSessionIds: new Set(), loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: {}
    })

    const primary = useAppStore.getState().selectSessionInPane('chat-a', 'primary')
    const secondary = useAppStore.getState().selectSessionInPane('chat-b', 'secondary')
    cacheB.resolve(snapshot('chat-b', [eventFor('chat-b', 20)]))
    await secondary
    cacheA.resolve(snapshot('chat-a', [eventFor('chat-a', 10)]))
    await primary
    await settleMicrotasks()

    expect(useAppStore.getState().chatPanes).toEqual({ primary: 'chat-a', secondary: 'chat-b' })
    expect(useAppStore.getState().selectedSessionId).toBe('chat-b')
    expect(useAppStore.getState().snapshots['chat-a'].events[0].seq).toBe(10)
    expect(useAppStore.getState().snapshots['chat-b'].events[0].seq).toBe(20)
    expect(subscribe).toHaveBeenCalledWith('chat-a', 10)
    expect(subscribe).toHaveBeenCalledWith('chat-b', 20)
  })

  it('unsubscribes only the chat removed when replacing a split pane', async () => {
    const unsubscribe = vi.fn().mockResolvedValue(undefined)
    const subscribe = vi.fn().mockResolvedValue(undefined)
    const snapshots = {
      'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]),
      'chat-b': snapshot('chat-b', [eventFor('chat-b', 2)]),
      'chat-c': snapshot('chat-c', [eventFor('chat-c', 3)])
    }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { unsubscribe, subscribe } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      chatPanes: { primary: 'chat-a', secondary: 'chat-b' }, focusedChatPane: 'secondary', selectedSessionId: 'chat-b',
      loadingSessionIds: new Set(), loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b'), sessionFor('chat-c')], snapshots
    })

    await useAppStore.getState().selectSessionInPane('chat-c', 'secondary')
    await settleMicrotasks()

    expect(useAppStore.getState().chatPanes).toEqual({ primary: 'chat-a', secondary: 'chat-c' })
    expect(unsubscribe).toHaveBeenCalledTimes(1)
    expect(unsubscribe).toHaveBeenCalledWith('chat-b')
    expect(unsubscribe).not.toHaveBeenCalledWith('chat-a')
    expect(subscribe).toHaveBeenCalledWith('chat-c', 3)
  })

  it('focuses already-live split chats without restarting either stream', async () => {
    const subscribe = vi.fn().mockResolvedValue(undefined)
    const unsubscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { subscribe, unsubscribe } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      loadingSessionIds: new Set(), loadingSessionId: null, syncBySession: {},
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')],
      snapshots: {
        'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]),
        'chat-b': snapshot('chat-b', [eventFor('chat-b', 2)])
      }
    })
    await useAppStore.getState().selectSessionInPane('chat-a', 'primary')
    await useAppStore.getState().selectSessionInPane('chat-b', 'secondary')
    await settleMicrotasks()
    subscribe.mockClear()
    unsubscribe.mockClear()

    await useAppStore.getState().selectSession('chat-a')
    await useAppStore.getState().selectSession('chat-b')
    await settleMicrotasks()

    expect(subscribe).not.toHaveBeenCalled()
    expect(unsubscribe).not.toHaveBeenCalled()
    expect(useAppStore.getState().chatPanes).toEqual({ primary: 'chat-a', secondary: 'chat-b' })
    expect(useAppStore.getState().selectedSessionId).toBe('chat-b')
  })

  it('opens a chat in primary when no primary pane exists', async () => {
    analytics.trackEvent.mockClear()
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { subscribe } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      loadingSessionIds: new Set(), loadingSessionId: null,
      sessions: [sessionFor('chat-a')], snapshots: { 'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]) }
    })

    await useAppStore.getState().openSessionInSplit('chat-a')

    expect(useAppStore.getState().chatPanes).toEqual({ primary: 'chat-a', secondary: null })
    expect(useAppStore.getState().focusedChatPane).toBe('primary')
    expect(analytics.trackEvent).not.toHaveBeenCalledWith('split_view_opened')
  })

  it('records only the transition from one pane to two distinct chats', async () => {
    const subscribe = vi.fn().mockResolvedValue(undefined)
    const unsubscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { subscribe, unsubscribe } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary', selectedSessionId: 'chat-a',
      loadingSessionIds: new Set(), loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b'), sessionFor('chat-c')],
      snapshots: {
        'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]),
        'chat-b': snapshot('chat-b', [eventFor('chat-b', 2)]),
        'chat-c': snapshot('chat-c', [eventFor('chat-c', 3)])
      }
    })
    analytics.trackEvent.mockClear()

    await useAppStore.getState().openSessionInSplit('chat-b')
    expect(useAppStore.getState().chatPanes).toEqual({ primary: 'chat-a', secondary: 'chat-b' })
    expect(analytics.trackEvent.mock.calls.filter(([name]) => name === 'split_view_opened')).toHaveLength(1)

    await useAppStore.getState().openSessionInSplit('chat-c')
    expect(useAppStore.getState().chatPanes).toEqual({ primary: 'chat-a', secondary: 'chat-c' })
    expect(analytics.trackEvent.mock.calls.filter(([name]) => name === 'split_view_opened')).toHaveLength(1)
  })

  it('subscribes a prefetched fallback that becomes visible after deleting the sole pane', async () => {
    const fallbackId = 'prefetched-fallback-c'
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        sessions: { remove: vi.fn().mockResolvedValue(undefined) },
        timeline: { subscribe, unsubscribe: vi.fn().mockResolvedValue(undefined) },
        preferences: { setScoped: vi.fn().mockResolvedValue(undefined), set: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      profiles: [profileFor('local')],
      chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary', selectedSessionId: 'chat-a',
      loadingSessionIds: new Set(), loadingSessionId: null, syncBySession: {},
      sessions: [sessionFor('chat-a'), sessionFor(fallbackId)],
      snapshots: {
        'chat-a': snapshot('chat-a', [eventFor('chat-a', 1)]),
        [fallbackId]: snapshot(fallbackId, [eventFor(fallbackId, 8)])
      }
    })

    await expect(useAppStore.getState().deleteSession('chat-a')).resolves.toBe(true)
    await settleMicrotasks()

    expect(useAppStore.getState().chatPanes).toEqual({ primary: fallbackId, secondary: null })
    expect(subscribe).toHaveBeenCalledWith(fallbackId, 8)
  })

  it('reconciles locally without error when deleting a chat already gone on the server (404 Not Found)', async () => {
    const remove = vi.fn().mockRejectedValue(new Error('Not Found'))
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        sessions: { remove },
        timeline: { open: vi.fn(), subscribe, unsubscribe: vi.fn().mockResolvedValue(undefined) },
        preferences: { setScoped: vi.fn().mockResolvedValue(undefined), set: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      profiles: [profileFor('local')],
      chatPanes: { primary: 'ghost-chat', secondary: null }, focusedChatPane: 'primary', selectedSessionId: 'ghost-chat',
      loadingSessionIds: new Set(), loadingSessionId: null, syncBySession: {}, error: null,
      sessions: [sessionFor('ghost-chat'), sessionFor('live-chat')],
      snapshots: {
        'ghost-chat': snapshot('ghost-chat', [eventFor('ghost-chat', 1)]),
        'live-chat': snapshot('live-chat', [eventFor('live-chat', 3)])
      }
    })

    await expect(useAppStore.getState().deleteSession('ghost-chat')).resolves.toBe(true)
    await settleMicrotasks()

    expect(remove).toHaveBeenCalledWith('ghost-chat')
    expect(useAppStore.getState().sessions.map(s => s.id)).toEqual(['live-chat'])
    expect(useAppStore.getState().error).toBeNull()
    expect(useAppStore.getState().selectedSessionId).toBe('live-chat')
  })

  it('keeps only a bounded tail when a deeply paged chat moves to the background', async () => {
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { subscribe } } as unknown as AgentsDockAPI
    })
    const deep = snapshot('chat-a', Array.from({ length: 2_000 }, (_, index) => eventFor('chat-a', index + 1)))
    const target = snapshot('chat-b', [eventFor('chat-b', 1)])
    useAppStore.setState({
      chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary', selectedSessionId: 'chat-a',
      loadingSessionIds: new Set(), loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: { 'chat-a': deep, 'chat-b': target }
    })

    await useAppStore.getState().selectSession('chat-b')
    await Promise.resolve()

    const background = useAppStore.getState().snapshots['chat-a']
    expect(background.events).toHaveLength(1_440)
    expect(background.events[0]?.seq).toBe(561)
    expect(background.events.at(-1)?.seq).toBe(2_000)
    expect(background.hasMoreEvents).toBe(true)
    expect(subscribe).toHaveBeenCalledWith('chat-b', 1)
  })

  it('does not copy a snapshot that already fits the background window', () => {
    const current = snapshot('chat-a', [eventFor('chat-a', 1)])
    expect(compactSnapshotEvents(current)).toBe(current)
  })

  it('preserves trace_counts when mergeEvents reconciles a duplicate event without trace_counts', () => {
    const counts = { from_seq: 1, through_seq: 10, tool_count: 42, summary_count: 9 }
    const existing = [eventFor('chat-a', 10, { type: 'tool_finished', trace_counts: counts })]
    const replay = [eventFor('chat-a', 10, { type: 'tool_finished', output: 'done' })]
    const merged = mergeEvents(existing, replay)
    expect(merged[0]?.trace_counts).toEqual(counts)
    expect(merged[0]?.output).toBe('done')
  })

  it('replaces an oversized newest semantic unit with an authoritative-reload sentinel', () => {
    const older = Array.from({ length: 3 }, (_, index) => eventFor('chat-a', index + 1, {
      run_id: 'older-run'
    }))
    const newest = Array.from({ length: 8 }, (_, index) => eventFor('chat-a', index + 4, {
      run_id: 'newest-run'
    }))
    const current = {
      ...snapshot('chat-a', [...older, ...newest], true),
      nextTimelineBefore: 1,
      semanticPaging: true
    }

    const compacted = compactSnapshotEvents(current, 4)

    expect(compacted.events).toEqual([])
    expect(compacted.historyVerified).toBe(false)
    expect(compacted.eventsTotal).toBe(11)
    expect(compacted.nextTimelineBefore).toBeNull()
    expect(compacted.hasMoreEvents).toBe(true)
    expect(snapshotNeedsAuthoritativeTail(compacted)).toBe(true)
  })

  it('bypasses a false-empty memory cache and fetches an authoritative tail', async () => {
    const stale = falseEmptySnapshot('chat-a', 42)
    const fresh = { ...snapshot('chat-a', [eventFor('chat-a', 40)]), historyVerified: true }
    const open = vi.fn().mockResolvedValue(fresh)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { cached: vi.fn().mockResolvedValue(stale), open, subscribe: vi.fn() } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-b', loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: { 'chat-a': stale }, error: null
    })

    await useAppStore.getState().selectSession('chat-a')

    expect(open).toHaveBeenCalledWith('chat-a', true)
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([40])
    expect(useAppStore.getState().loadingSessionId).toBeNull()
  })

  it('bypasses a false-empty disk cache instead of painting conversation start', async () => {
    const stale = falseEmptySnapshot('chat-a', 42)
    const fresh = { ...snapshot('chat-a', [eventFor('chat-a', 41)]), historyVerified: true }
    const open = vi.fn().mockResolvedValue(fresh)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { cached: vi.fn().mockResolvedValue(stale), open, subscribe: vi.fn() } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ selectedSessionId: null, loadingSessionId: null, sessions: [sessionFor('chat-a')], snapshots: {}, error: null })

    await useAppStore.getState().selectSession('chat-a')

    expect(open).toHaveBeenCalledWith('chat-a', true)
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([41])
  })

  it('accepts a server-verified empty chat without refetching it', async () => {
    const empty = { ...falseEmptySnapshot('chat-a', 42), historyVerified: true, eventsTotal: 0 }
    const subscribe = vi.fn().mockResolvedValue(undefined)
    const open = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { cached: vi.fn(), open, subscribe } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-b', loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: { 'chat-a': empty }, error: null
    })

    await useAppStore.getState().selectSession('chat-a')
    await Promise.resolve()

    expect(open).not.toHaveBeenCalled()
    expect(subscribe).toHaveBeenCalledWith('chat-a', 0)
  })

  it('repairs a verified cache whose known event total contradicts its empty rows', async () => {
    const stale = { ...falseEmptySnapshot('chat-a', 42), historyVerified: true, eventsTotal: 42 }
    const fresh = { ...snapshot('chat-a', [eventFor('chat-a', 42)]), historyVerified: true, eventsTotal: 42 }
    const open = vi.fn().mockResolvedValue(fresh)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { cached: vi.fn().mockResolvedValue(stale), open, subscribe: vi.fn() } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-b', loadingSessionId: null,
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: { 'chat-a': stale }, error: null
    })

    await useAppStore.getState().selectSession('chat-a')

    expect(open).toHaveBeenCalledWith('chat-a', true)
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([42])
  })

  it('activates an in-memory chat without waiting for the stream subscription', async () => {
    const subscribe = vi.fn(() => new Promise<void>(() => undefined))
    const open = vi.fn()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { timeline: { subscribe, open } } as unknown as AgentsDockAPI })
    const cached = snapshot('chat-a', [eventFor('chat-a', 7)])
    useAppStore.setState({ selectedSessionId: 'chat-b', loadingSessionId: 'chat-a', sessions: [sessionFor('chat-a'), sessionFor('chat-b')], snapshots: { 'chat-a': cached } })
    await useAppStore.getState().selectSession('chat-a')
    await Promise.resolve()
    expect(subscribe).toHaveBeenCalledWith('chat-a', 7)
    expect(open).not.toHaveBeenCalled()
    expect(useAppStore.getState().snapshots['chat-a']).toBe(cached)
    expect(useAppStore.getState().loadingSessionId).toBeNull()
  })

  it('paints a disk-cached chat before starting a server subscription', async () => {
    const diskSnapshot = snapshot('chat-a', [eventFor('chat-a', 9)])
    const cached = vi.fn().mockResolvedValue(diskSnapshot)
    const subscribe = vi.fn().mockResolvedValue(undefined)
    const open = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { timeline: { cached, subscribe, open } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ selectedSessionId: null, loadingSessionId: null, sessions: [sessionFor('chat-a')], snapshots: {}, error: null })

    await useAppStore.getState().selectSession('chat-a')
    await Promise.resolve()

    expect(cached).toHaveBeenCalledWith('chat-a')
    expect(open).not.toHaveBeenCalled()
    expect(subscribe).toHaveBeenCalledWith('chat-a', 9)
    expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([9])
    expect(useAppStore.getState().loadingSessionId).toBeNull()
  })

  it('keeps one slow cold open alive instead of multiplying full-history requests', async () => {
    vi.useFakeTimers()
    try {
      const slowOpen = deferred<SessionSnapshot>()
      const open = vi.fn(() => slowOpen.promise)
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: { timeline: { cached: vi.fn().mockResolvedValue(null), open, subscribe: vi.fn() } } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
        loadingSessionIds: new Set(), loadingSessionId: null, sessions: [sessionFor('chat-a')], snapshots: {}, error: null
      })

      const pending = useAppStore.getState().selectSession('chat-a')
      await vi.advanceTimersByTimeAsync(8_000)
      expect(open).toHaveBeenCalledTimes(1)
      expect(useAppStore.getState().loadingSessionId).toBe('chat-a')

      slowOpen.resolve(snapshot('chat-a', [eventFor('chat-a', 12)]))
      await pending

      expect(open).toHaveBeenCalledTimes(1)
      expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([12])
      expect(useAppStore.getState().loadingSessionId).toBeNull()
      expect(useAppStore.getState().error).toBeNull()
    } finally {
      vi.useRealTimers()
    }
  })

  it('ignores an obsolete completion across an A to B to A switch', async () => {
    const resolvers: Array<(value: SessionSnapshot) => void> = []
    const open = vi.fn(() => new Promise<SessionSnapshot>(resolve => resolvers.push(resolve)))
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { timeline: { open, subscribe: vi.fn() } } as unknown as AgentsDockAPI })
    useAppStore.setState({ selectedSessionId: null, loadingSessionId: null, sessions: [sessionFor('a'), sessionFor('b')], snapshots: {} })
    const firstA = useAppStore.getState().selectSession('a')
    const b = useAppStore.getState().selectSession('b')
    const secondA = useAppStore.getState().selectSession('a')
    resolvers[2](snapshot('a', [eventFor('a', 30)]))
    await secondA
    resolvers[0](snapshot('a', [eventFor('a', 10)]))
    resolvers[1](snapshot('b', [eventFor('b', 20)]))
    await Promise.all([firstA, b])
    expect(useAppStore.getState().selectedSessionId).toBe('a')
    expect(useAppStore.getState().snapshots.a.events.map(item => item.seq)).toEqual([30])
    expect(useAppStore.getState().snapshots.b).toBeUndefined()
  })
})

describe('read state', () => {
  it.each(['history_imported', 'turn_finished'])('does not acknowledge a control-only %s companion as agent output', async type => {
    const session: Session = {
      ...sessionFor('chat-a'), latest_agent_event_seq: 10, last_read_agent_event_seq: 10
    }
    const markRead = vi.fn().mockResolvedValue(session)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true, value: { sessions: { markRead } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [session],
      snapshots: {
        'chat-a': {
          ...snapshot('chat-a', [providerControlCompanion({
            type, session_id: 'chat-a', seq: 11, result_text: 'Imported bookkeeping', error: 'Historical bookkeeping'
          })]),
          session
        }
      }
    })

    await useAppStore.getState().markRead('chat-a')

    expect(markRead).not.toHaveBeenCalled()
    expect(useAppStore.getState().sessions[0]).toBe(session)
  })

  it('does not acknowledge imported interruption metadata as a new agent message', async () => {
    const session: Session = {
      ...sessionFor('chat-a'), latest_agent_event_seq: 10, last_read_agent_event_seq: 10
    }
    const markRead = vi.fn().mockResolvedValue(session)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true, value: { sessions: { markRead } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profileGeneration: 1, switchingProfileId: null,
      sessions: [session],
      snapshots: {
        'chat-a': {
          ...snapshot('chat-a', [providerInterruption({ session_id: 'chat-a', seq: 11, error: 'historical interruption' })]),
          session
        }
      }
    })

    await useAppStore.getState().markRead('chat-a')

    expect(markRead).not.toHaveBeenCalled()
    expect(useAppStore.getState().sessions[0]).toBe(session)
  })

  it('clears a manual unread marker when the open chat is read', async () => {
    const unread: Session = {
      ...sessionFor('chat-a'), latest_agent_event_seq: 12, last_read_agent_event_seq: 11, manual_unread: true
    }
    const updated: Session = { ...unread, last_read_agent_event_seq: 12, manual_unread: false }
    const markRead = vi.fn().mockResolvedValue(updated)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { markRead } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [unread],
      snapshots: { 'chat-a': { ...snapshot('chat-a', [eventFor('chat-a', 12)]), session: unread } }
    })

    await useAppStore.getState().markRead('chat-a')

    expect(markRead).toHaveBeenCalledWith('chat-a', 12)
    expect(useAppStore.getState().sessions[0].manual_unread).toBe(false)
    expect(useAppStore.getState().snapshots['chat-a'].session.manual_unread).toBe(false)
  })

  it('does not let a concurrent markRead response revert a pending pin toggle', async () => {
    const session: Session = { ...sessionFor('chat-a'), pinned: false, latest_agent_event_seq: 12, last_read_agent_event_seq: 11 }
    let resolvePinUpdate!: (value: Session) => void
    const update = vi.fn().mockImplementation(() => new Promise<Session>(resolve => { resolvePinUpdate = resolve }))
    // Simulates the server's markRead response reflecting a snapshot taken just
    // before the pin PATCH committed server-side (still pinned: false).
    const staleAfterRead: Session = { ...session, pinned: false, last_read_agent_event_seq: 12 }
    const markRead = vi.fn().mockResolvedValue(staleAfterRead)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { update, markRead } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      selectedSessionId: 'chat-a', sessions: [session],
      snapshots: { 'chat-a': { ...snapshot('chat-a', [eventFor('chat-a', 12)]), session } }
    })

    const pinCall = useAppStore.getState().updateSession('chat-a', { pinned: true })
    expect(useAppStore.getState().sessions[0].pinned).toBe(true)

    await useAppStore.getState().markRead('chat-a')
    expect(useAppStore.getState().sessions[0].pinned).toBe(true)
    expect(useAppStore.getState().snapshots['chat-a'].session.pinned).toBe(true)

    resolvePinUpdate({ ...staleAfterRead, pinned: true })
    await pinCall
    expect(useAppStore.getState().sessions[0].pinned).toBe(true)
  })

  it('forces an explicit read acknowledgement even when the session list is stale', async () => {
    const stale: Session = {
      ...sessionFor('chat-a'), latest_agent_event_seq: 10, last_read_agent_event_seq: 10
    }
    const updated: Session = {
      ...stale, latest_agent_event_seq: 14, last_read_agent_event_seq: 14, manual_unread: false
    }
    const markRead = vi.fn().mockResolvedValue(updated)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { markRead } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [stale],
      snapshots: {
        'chat-a': {
          ...snapshot('chat-a', [eventFor('chat-a', 14)]),
          session: stale
        }
      }
    })

    await useAppStore.getState().markRead('chat-a', true)

    expect(markRead).toHaveBeenCalledWith('chat-a', 14)
  })

  it('acknowledges a newer loaded live agent event than the polled session summary', async () => {
    const stale: Session = {
      ...sessionFor('chat-a'), latest_agent_event_seq: 10, last_read_agent_event_seq: 10
    }
    const updated: Session = {
      ...stale, latest_agent_event_seq: 15, last_read_agent_event_seq: 15
    }
    const markRead = vi.fn().mockResolvedValue(updated)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { markRead } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      sessions: [stale],
      snapshots: {
        'chat-a': {
          ...snapshot('chat-a', [eventFor('chat-a', 15)]),
          session: stale
        }
      }
    })

    await useAppStore.getState().markRead('chat-a')

    expect(markRead).toHaveBeenCalledWith('chat-a', 15)
  })

  it('ignores an older read receipt that resolves after a newer acknowledgement', async () => {
    const first = deferred<Session>()
    const second = deferred<Session>()
    const markRead = vi.fn()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { markRead } } as unknown as AgentsDockAPI
    })
    const at100 = { ...sessionFor('chat-a'), latest_agent_event_seq: 100, last_read_agent_event_seq: 99 }
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 1, switchingProfileId: null,
      sessions: [at100], snapshots: {}
    })

    const older = useAppStore.getState().markRead('chat-a', true)
    await vi.waitFor(() => expect(markRead).toHaveBeenCalledTimes(1))
    useAppStore.setState({ sessions: [{ ...at100, latest_agent_event_seq: 105 }] })
    const newer = useAppStore.getState().markRead('chat-a', true)
    first.resolve({ ...at100, last_read_agent_event_seq: 100 })
    await older
    await vi.waitFor(() => expect(markRead).toHaveBeenCalledTimes(2))
    second.resolve({ ...at100, latest_agent_event_seq: 105, last_read_agent_event_seq: 105 })
    await newer

    expect(useAppStore.getState().sessions[0].last_read_agent_event_seq).toBe(105)
  })

  it('uses one mutation lease across read and explicit unread receipts', async () => {
    const read = deferred<Session>()
    const unread = deferred<Session>()
    const initial = { ...sessionFor('chat-a'), latest_agent_event_seq: 12, last_read_agent_event_seq: 11 }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        sessions: {
          markRead: vi.fn(() => read.promise),
          markUnread: vi.fn(() => unread.promise)
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 1, switchingProfileId: null,
      sessions: [initial], snapshots: {}
    })

    const olderRead = useAppStore.getState().markRead('chat-a', true)
    await vi.waitFor(() => expect(window.agentsDock.sessions.markRead).toHaveBeenCalledOnce())
    const newerUnread = useAppStore.getState().markUnread('chat-a')
    read.resolve({ ...initial, last_read_agent_event_seq: 12, manual_unread: false })
    await olderRead
    await vi.waitFor(() => expect(window.agentsDock.sessions.markUnread).toHaveBeenCalledOnce())
    unread.resolve({ ...initial, manual_unread: true })
    await newerUnread

    expect(useAppStore.getState().sessions[0].manual_unread).toBe(true)
  })

  it('applies only read-owned fields when a live session update arrives before the receipt', async () => {
    const receipt = deferred<Session>()
    const initial = { ...sessionFor('chat-a'), title: 'Before', latest_event_seq: 12, last_read_agent_event_seq: 11 }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { markRead: vi.fn(() => receipt.promise) } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 1, switchingProfileId: null,
      sessions: [initial],
      snapshots: { 'chat-a': { ...snapshot('chat-a', []), session: initial } }
    })

    const pending = useAppStore.getState().markRead('chat-a', true)
    const live = { ...initial, title: 'Live title', latest_event_seq: 18, latest_agent_event_seq: 18 }
    useAppStore.setState({
      sessions: [live],
      snapshots: { 'chat-a': { ...snapshot('chat-a', []), session: live } }
    })
    receipt.resolve({ ...initial, title: 'Stale title', last_read_agent_event_seq: 12, manual_unread: false })
    await pending

    expect(useAppStore.getState().sessions[0]).toMatchObject({
      title: 'Live title', latest_event_seq: 18, latest_agent_event_seq: 18,
      last_read_agent_event_seq: 12, manual_unread: false
    })
    expect(useAppStore.getState().snapshots['chat-a'].session.title).toBe('Live title')
  })
})

describe('event merging', () => {
  it.each(['history_imported', 'turn_finished'])('retains an exact %s companion repair over stale duplicates in either direction', type => {
    const corrected = providerControlCompanion({ type })
    const stale = { ...corrected, imported: type === 'history_imported' ? undefined : true, metadata_only: undefined }
    expect(mergeEvents([stale], [corrected])).toEqual([corrected])
    const repaired = [corrected]
    expect(mergeEvents(repaired, [stale])).toBe(repaired)
    expect(mergeEvents([stale], [corrected, { ...stale, result_text: 'Stale import bookkeeping' }])).toEqual(repaired)
  })

  it('preserves proven interruption repairs in both history merge directions', () => {
    const corrected = providerInterruption({ id: 'stable-imported-event' })
    const legacy = { ...corrected, type: 'turn_started', provider_origin: undefined, prompt: '[Request interrupted by user]' }
    expect(mergeEvents([legacy], [corrected])).toEqual([corrected])
    const repaired = [corrected]
    expect(mergeEvents(repaired, [legacy])).toBe(repaired)
  })

  it('preserves a proven correction before a differing legacy duplicate in one incoming batch', () => {
    const corrected = providerInterruption({ id: 'stable-imported-event' })
    const legacy = { ...corrected, type: 'turn_started', provider_origin: undefined, prompt: '[Request interrupted by user]' }
    const staleDuplicate = { ...legacy, run_id: 'legacy-imported-run' }

    expect(mergeEvents([legacy], [corrected, staleDuplicate])).toEqual([corrected])

    const repaired = [corrected]
    expect(mergeEvents(repaired, [{ ...corrected }, legacy, staleDuplicate])).toBe(repaired)
  })

  it('retains normal merge precedence for malformed repairs and native lookalikes', () => {
    const malformed = providerInterruption({ provider_origin: null })
    const legacy = { ...malformed, type: 'turn_started', provider_origin: undefined }
    expect(mergeEvents([malformed], [legacy])).toEqual([legacy])
    const native = { ...legacy, imported: false, prompt: '[Request interrupted by user]' }
    const corrected = providerInterruption()
    expect(mergeEvents([corrected], [native])).toEqual([native])
    const otherChat = { ...legacy, session_id: 'chat-2' }
    expect(mergeEvents([corrected], [otherChat])).toEqual([otherChat])
  })

  it('bounds deferred live events while remembering that an authoritative repair is still required', () => {
    const events = Array.from({ length: 2_500 }, (_, index) => eventFor('chat-a', index + 1))

    const bounded = boundedDeferredTimelineEvents([], events)

    expect(bounded.events).toHaveLength(2_400)
    expect(bounded.events[0].seq).toBe(101)
    expect(bounded.events.at(-1)?.seq).toBe(2_500)
    expect(bounded.overflowed).toBe(true)
  })

  it('retains the existing array and objects for equivalent server events', () => {
    const existing = [eventFor('chat-a', 1), eventFor('chat-a', 2)]
    const merged = mergeEvents(existing, existing.map(item => ({ ...item })))
    expect(merged).toBe(existing)
    expect(merged[0]).toBe(existing[0])
  })

  it('uses append and prepend fast paths while preserving order', () => {
    const middle = [eventFor('chat-a', 10)]
    expect(mergeEvents(middle, [eventFor('chat-a', 11)]).map(item => item.seq)).toEqual([10, 11])
    expect(mergeEvents(middle, [eventFor('chat-a', 9)]).map(item => item.seq)).toEqual([9, 10])
  })

  it('does not rescan accumulated event ids on each live append', () => {
    let historicalIdReads = 0
    const history = Array.from({ length: 512 }, (_, index) => {
      const value = eventFor('chat-a', index + 1)
      const id = value.id
      Object.defineProperty(value, 'id', {
        configurable: true,
        enumerable: true,
        get: () => {
          historicalIdReads += 1
          return id
        }
      })
      return value
    })

    const firstAppend = mergeEvents(history, [eventFor('chat-a', 513)])
    expect(historicalIdReads).toBe(512)
    historicalIdReads = 0

    const secondAppend = mergeEvents(firstAppend, [eventFor('chat-a', 514)])

    expect(secondAppend).toHaveLength(514)
    expect(historicalIdReads).toBe(0)
  })

  it('replaces and moves one stable synthetic event instead of appending a duplicate', () => {
    const previous = eventFor('chat-a', 10, { id: 'stable-subagent', type: 'subagent_state', text: 'old' })
    const replacement = eventFor('chat-a', 20, { id: 'stable-subagent', type: 'subagent_state', text: 'new' })

    const merged = mergeEvents([previous], [replacement])

    expect(merged).toEqual([replacement])
  })

  it('advances the projection generation only for a boundary-preserving prefix correction', () => {
    const first = eventFor('chat-a', 1)
    const middle = eventFor('chat-a', 2)
    const last = eventFor('chat-a', 3)
    const previous = {
      ...snapshot('chat-a', [first, middle, last]),
      generation: 7,
      timelineListGeneration: 3
    }

    const appended = mergeSnapshots(previous, snapshot('chat-a', [eventFor('chat-a', 4)]))
    expect(appended.generation).toBe(7)
    expect(appended.timelineListGeneration).toBe(3)

    const prepended = mergeSnapshots(previous, snapshot('chat-a', [eventFor('chat-a', 0)]))
    expect(prepended.generation).toBe(7)

    const correctedMiddle = { ...middle, text: 'corrected' }
    const corrected = mergeSnapshots(previous, snapshot('chat-a', [first, correctedMiddle, last]))
    expect(corrected.generation).toBe(8)
    expect(corrected.timelineListGeneration).toBe(3)

    const correctedAndAppended = mergeSnapshots(previous, snapshot('chat-a', [
      first,
      correctedMiddle,
      last,
      eventFor('chat-a', 4),
    ]))
    expect(correctedAndAppended.generation).toBe(8)
  })

  it('prunes the retained range a delta tombstone names, including rows and files outside the delta', () => {
    const previous = {
      ...snapshot('chat-a', [1, 2, 3, 4, 5].map(seq => eventFor('chat-a', seq))),
      files: [
        { id: 'file-4', session_id: 'chat-a', filename: 'two.png', seq: 4 },
        { id: 'file-1', session_id: 'chat-a', filename: 'one.png', seq: 1 }
      ],
      filesTotal: 2,
      generation: 3,
      timelineListGeneration: 1
    }

    const merged = mergeSnapshots(previous, snapshot('chat-a', [
      eventFor('chat-a', 6, { type: 'history_rewound', from_seq: 3, through_seq: 5 }),
      eventFor('chat-a', 7)
    ]))

    expect(merged.events.map(event => event.seq)).toEqual([1, 2, 6, 7])
    expect(merged.files.map(file => file.id)).toEqual(['file-1'])
    expect(merged.filesTotal).toBe(1)
    // Removing interior turns invalidates the projection cache and the list's measured coordinates.
    expect(merged.generation).toBe(4)
    expect(merged.timelineListGeneration).toBe(2)
  })

  it('prunes the retained prefix a replacement keeps from a tombstone in the window, and older rows from a retained tombstone', () => {
    const tombstone = eventFor('chat-a', 6, { type: 'history_rewound', from_seq: 3, through_seq: 5 })
    // An older page arriving below the tail is checked against the tombstones already retained.
    const retained = snapshot('chat-a', [eventFor('chat-a', 2), tombstone, eventFor('chat-a', 7)])
    expect(mergeSnapshots(retained, snapshot('chat-a', [eventFor('chat-a', 1), eventFor('chat-a', 4)])).events.map(event => event.seq)).toEqual([1, 2, 6, 7])
    // A replacement window that starts after the rewound range prunes the prefix it retains.
    const paged = snapshot('chat-a', [1, 2, 3, 4, 5, 8].map(seq => eventFor('chat-a', seq)))
    const replaced = replaceSnapshot(paged, snapshot('chat-a', [tombstone, eventFor('chat-a', 7), eventFor('chat-a', 8)]))
    expect(replaced.events.map(event => event.seq)).toEqual([1, 2, 6, 7, 8])
  })

  it('keeps a compacted renderer cursor ahead of a stale main-process merge cursor', () => {
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 100), eventFor('chat-a', 110)], true),
      nextTimelineBefore: 100,
      historyVerified: true
    }
    const delta = {
      ...snapshot('chat-a', [eventFor('chat-a', 120)], true),
      nextTimelineBefore: 20,
      historyVerified: true
    }

    expect(mergeSnapshots(previous, delta).nextTimelineBefore).toBe(100)
  })

  it('does not advance a retained history boundary from an unrelated newer delta cursor', () => {
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 100), eventFor('chat-a', 110)], true),
      nextTimelineBefore: 100,
      historyVerified: true
    }
    const delta = {
      ...snapshot('chat-a', [eventFor('chat-a', 600)], true),
      nextTimelineBefore: 500,
      historyVerified: true
    }

    expect(mergeSnapshots(previous, delta).nextTimelineBefore).toBe(100)
  })

  it('allows the cursor to advance older when the incoming page retains older history', () => {
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 100)], true),
      nextTimelineBefore: 100,
      historyVerified: true
    }
    const older = {
      ...snapshot('chat-a', [eventFor('chat-a', 50)], true),
      nextTimelineBefore: 50,
      historyVerified: true
    }

    expect(mergeSnapshots(previous, older).nextTimelineBefore).toBe(50)
  })

  it('retains paged history before a proven-overlapping authoritative replacement tail', () => {
    const overlap = eventFor('chat-a', 100)
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 1), eventFor('chat-a', 50), overlap], true),
      nextTimelineBefore: 1,
      eventsTotal: 150,
      generation: 4,
      timelineListGeneration: 6
    }
    const replacement = {
      ...snapshot('chat-a', [{ ...overlap }, eventFor('chat-a', 150)], true),
      nextTimelineBefore: 100,
      eventsTotal: 150,
      historyVerified: true
    }

    const replaced = replaceSnapshot(previous, replacement)

    expect(replaced.events.map(item => item.seq)).toEqual([1, 50, 100, 150])
    expect(replaced.nextTimelineBefore).toBe(1)
    expect(replaced.generation).toBe(5)
    expect(replaced.timelineListGeneration).toBe(6)
  })

  it('preserves a proven complete older edge when an overlapping tail reports more history', () => {
    const overlap = eventFor('chat-a', 100)
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 1), overlap], false),
      hasMoreEvents: false,
      nextTimelineBefore: null,
      historyVerified: true
    }
    const replacement = {
      ...snapshot('chat-a', [{ ...overlap }, eventFor('chat-a', 150)], true),
      hasMoreEvents: true,
      nextTimelineBefore: 100,
      historyVerified: true
    }

    const replaced = replaceSnapshot(previous, replacement)

    expect(replaced.events.map(item => item.seq)).toEqual([1, 100, 150])
    expect(replaced.hasMoreEvents).toBe(false)
    expect(replaced.nextTimelineBefore).toBeNull()
  })

  it('refuses a disjoint replacement without fabricating adjacency or silently dropping loaded history', () => {
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 1), eventFor('chat-a', 50)], true),
      nextTimelineBefore: 1,
      generation: 4,
      timelineListGeneration: 2
    }
    const replacement = {
      ...snapshot('chat-a', [eventFor('chat-a', 500), eventFor('chat-a', 550)], true),
      nextTimelineBefore: 500,
      historyVerified: true
    }

    expect(timelineReplacementIsDiscontinuous(previous, replacement)).toBe(true)
    const refused = replaceSnapshot(previous, replacement)
    expect(refused.events).toBe(previous.events)
    expect(refused.events.map(item => item.seq)).toEqual([1, 50])
    expect(refused.historyDiscontinuity).toBe(true)
    expect(refused.generation).toBe(4)
    expect(refused.timelineListGeneration).toBe(2)

    const authoritative = replaceSnapshot(refused, replacement, true)
    expect(authoritative.events.map(item => item.seq)).toEqual([500, 550])
    expect(authoritative.historyDiscontinuity).toBe(false)
    expect(authoritative.generation).toBe(5)
    expect(authoritative.timelineListGeneration).toBe(3)
  })

  it('does not let an unrelated merge clear a pending history discontinuity', () => {
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 1), eventFor('chat-a', 50)], true),
      nextTimelineBefore: 1,
      historyDiscontinuity: true
    }
    const unrelated = {
      ...snapshot('chat-a', [eventFor('chat-a', 600)], true),
      nextTimelineBefore: 500,
      historyVerified: true
    }

    const merged = mergeSnapshots(previous, unrelated)

    expect(merged.events).toBe(previous.events)
    expect(merged.nextTimelineBefore).toBe(1)
    expect(merged.historyDiscontinuity).toBe(true)
  })

  it('keeps the proven window and repairs after repeated failures without a reconnect or reselect', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    const previous = {
      ...snapshot('chat-a', [eventFor('chat-a', 1), eventFor('chat-a', 50)], true),
      nextTimelineBefore: 1,
      generation: 4
    }
    const replacement = {
      ...snapshot('chat-a', [eventFor('chat-a', 500), eventFor('chat-a', 550)], true),
      nextTimelineBefore: 500,
      historyVerified: true
    }
    const open = vi.fn()
      .mockRejectedValueOnce(new Error('temporary authoritative refetch failure'))
      .mockRejectedValueOnce(new Error('temporary authoritative refetch failure'))
      .mockRejectedValueOnce(new Error('temporary authoritative refetch failure'))
      .mockRejectedValueOnce(new Error('temporary authoritative refetch failure'))
      .mockRejectedValueOnce(new Error('temporary authoritative refetch failure'))
      .mockResolvedValueOnce(replacement)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://local.test', hasAccessToken: false, serverSetupComplete: true },
          health: { ok: true }, sessions: [], jobs: [], runtimeCatalog: null,
          selectedSessionId: null, folderOrder: [], collapsedFolders: [], archivedCollapsed: false,
          activeProfileId: 'local', profiles: [profileFor('local')], profileGeneration: 1
        }),
        timeline: {
          cached: vi.fn().mockResolvedValue(replacement),
          open,
          subscribe: vi.fn().mockResolvedValue(undefined),
          unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: {
          getScoped: vi.fn().mockResolvedValue(null), get: vi.fn().mockResolvedValue(null),
          setScoped: vi.fn().mockResolvedValue(undefined), set: vi.fn().mockResolvedValue(undefined)
        },
        servers: { refresh: vi.fn() },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: {
          on: vi.fn((channel: string, handler: (payload: any) => void) => {
            handlers.set(channel, handler)
            return () => undefined
          })
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, activeProfileId: null, profileGeneration: 0, switchingProfileId: null,
      chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      sessions: [], snapshots: {}, loadingSessionIds: new Set(), loadingSessionId: null
    })
    await useAppStore.getState().initialize()
    useAppStore.setState({
      sessions: [sessionFor('chat-primary'), sessionFor('chat-a')],
      selectedSessionId: 'chat-primary',
      focusedChatPane: 'primary',
      chatPanes: { primary: 'chat-primary', secondary: 'chat-a' },
      snapshots: { 'chat-a': previous }
    })
    vi.useFakeTimers()
    try {

      handlers.get('server:timeline')?.({
        profileId: 'local', profileGeneration: 1, sessionId: 'chat-a',
        snapshot: replacement, source: 'server', mode: 'replace'
      })

      expect(useAppStore.getState().snapshots['chat-a'].events).toBe(previous.events)
      expect(useAppStore.getState().snapshots['chat-a'].historyDiscontinuity).toBe(true)
      await vi.advanceTimersByTimeAsync(0)
      expect(open).toHaveBeenCalledTimes(1)
      handlers.get('server:event')?.({
        profileId: 'local', profileGeneration: 1,
        event: eventFor('chat-a', 551)
      })
      await vi.advanceTimersByTimeAsync(40)
      expect(useAppStore.getState().snapshots['chat-a'].events).toBe(previous.events)
      await vi.advanceTimersByTimeAsync(8_000)
      expect(open).toHaveBeenCalledTimes(6)
      expect(open).toHaveBeenLastCalledWith('chat-a', true)
      expect(useAppStore.getState().snapshots['chat-a'].events.map(item => item.seq)).toEqual([500, 550, 551])
      expect(useAppStore.getState().snapshots['chat-a'].historyDiscontinuity).toBe(false)
      expect(useAppStore.getState().focusedChatPane).toBe('primary')
      expect(useAppStore.getState().selectedSessionId).toBe('chat-primary')
    } finally {
      vi.useRealTimers()
    }
  })
})

describe('timeline memory cache', () => {
  it('does not invalidate a timeline for an equivalent background session refresh', () => {
    const existing = snapshot('selected', [eventFor('selected', 1)])
    const current = { selected: existing }

    const refreshed = syncSnapshotSessions(current, [{ ...existing.session }])

    expect(refreshed).toBe(current)
    expect(refreshed.selected).toBe(existing)
  })

  it('updates cached timeline metadata when the session actually changes', () => {
    const existing = snapshot('selected', [eventFor('selected', 1)])

    const refreshed = syncSnapshotSessions({ selected: existing }, [{
      ...existing.session,
      title: 'Renamed chat'
    }])

    expect(refreshed.selected).not.toBe(existing)
    expect(refreshed.selected.session.title).toBe('Renamed chat')
  })

  it('keeps the selected chat while evicting least-recently-used prefetched chats', () => {
    let snapshots: Record<string, SessionSnapshot> = {}
    snapshots = cacheSnapshot(snapshots, 'selected', snapshot('selected', []), 'selected')
    for (let index = 0; index < 24; index += 1) {
      const id = `hover-${index}`
      snapshots = cacheSnapshot(snapshots, id, snapshot(id, []), 'selected')
    }
    expect(Object.keys(snapshots).length).toBeLessThanOrEqual(14)
    expect(snapshots.selected).toBeDefined()
    expect(snapshots['hover-23']).toBeDefined()
    expect(snapshots['hover-0']).toBeUndefined()
  })

  it('keeps both visible chats resident and untrimmed', () => {
    const primary = snapshot('primary', Array.from({ length: 1_600 }, (_, index) => eventFor('primary', index + 1)))
    const secondary = snapshot('secondary', Array.from({ length: 1_700 }, (_, index) => eventFor('secondary', index + 1)))
    let snapshots: Record<string, SessionSnapshot> = {}
    snapshots = cacheSnapshot(snapshots, 'primary', primary, ['primary', 'secondary'])
    snapshots = cacheSnapshot(snapshots, 'secondary', secondary, ['primary', 'secondary'])
    for (let index = 0; index < 20; index += 1) {
      snapshots = cacheSnapshot(snapshots, `hover-${index}`, snapshot(`hover-${index}`, []), ['primary', 'secondary'])
    }
    expect(snapshots.primary.events).toHaveLength(1_600)
    expect(snapshots.secondary.events).toHaveLength(1_700)
  })
})

describe('untouched startup chat cleanup', () => {
  const profile: PublicServerProfile = {
    ...profileFor('cleanup-profile'),
    serverIdentity: 'cleanup-server'
  }

  beforeEach(() => {
    useAppStore.setState({
      initialized: false,
      profiles: [],
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      sessions: [],
      jobs: [],
      selectedSessionId: null,
      chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary',
      snapshots: {},
      loadingSessionIds: new Set(),
      syncBySession: {},
      error: null
    })
  })

  afterEach(() => vi.restoreAllMocks())

  it('removes only a marked, fully untouched direct-create placeholder', async () => {
    const placeholder = untouchedStartupChat('untouched')
    const harness = installStartupCleanupHarness(profile, [placeholder])

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(harness.remove).toHaveBeenCalledOnce()
    expect(harness.remove).toHaveBeenCalledWith(placeholder.id)
    expect(harness.setScoped).toHaveBeenCalledWith(
      expect.objectContaining({
        profileId: profile.id,
        profileGeneration: 7,
        serverIdentity: profile.serverIdentity
      }),
      `directChatPlaceholder:v1:${placeholder.id}`,
      false
    )
    expect(useAppStore.getState().sessions).toEqual([])
  })

  it('preserves placeholders that have meaningful local or remote state', async () => {
    const sessions = [
      untouchedStartupChat('drafted'),
      untouchedStartupChat('referenced'),
      untouchedStartupChat('history'),
      untouchedStartupChat('queued'),
      untouchedStartupChat('filed'),
      untouchedStartupChat('terminal')
    ]
    const harness = installStartupCleanupHarness(profile, sessions, {
      preferenceValue(key, fallback) {
        if (key === 'draft:drafted') return 'Unsent work'
        if (key === 'draft-chat-references:referenced') return [{ sessionId: 'another-chat' }]
        return fallback
      },
      timelineIndex(sessionId) {
        return Promise.resolve({
          session_id: sessionId,
          landmarks: [],
          latest_seq: sessionId === 'history' ? 2 : 1,
          event_count: sessionId === 'history' ? 2 : 1
        })
      },
      queuedTurns(sessionId) {
        return Promise.resolve(sessionId === 'queued'
          ? [{ queued_id: 'queued-turn', session_id: sessionId, prompt: 'Keep this', file_ids: [], position: 1 }]
          : [])
      },
      fileTotal: sessionId => sessionId === 'filed' ? 1 : 0,
      terminalExists: sessionId => sessionId === 'terminal'
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(harness.remove).not.toHaveBeenCalled()
    expect(useAppStore.getState().sessions.map(session => session.id)).toEqual(sessions.map(session => session.id))
  })

  it('preserves a stale marker and a chat that changes during the authoritative re-read', async () => {
    const staleBootstrap = untouchedStartupChat('stale-marker')
    const staleLive = { ...staleBootstrap, cwd: '/work/moved' }
    const staleHarness = installStartupCleanupHarness(profile, [staleBootstrap], {
      sessionsList: () => Promise.resolve([staleLive])
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(staleHarness.remove).not.toHaveBeenCalled()

    useAppStore.setState({
      initialized: false,
      profiles: [],
      activeProfileId: null,
      profileGeneration: 0,
      sessions: [],
      selectedSessionId: null,
      chatPanes: { primary: null, secondary: null },
      snapshots: {}
    })
    const rereadBootstrap = untouchedStartupChat('changed-on-reread')
    let listCount = 0
    const rereadHarness = installStartupCleanupHarness(profile, [rereadBootstrap], {
      sessionsList: () => Promise.resolve(listCount++ === 0
        ? [rereadBootstrap]
        : [{ ...rereadBootstrap, backend_locked: true, session_id: 'provider-session' }])
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(rereadHarness.sessionsList).toHaveBeenCalledTimes(2)
    expect(rereadHarness.remove).not.toHaveBeenCalled()
  })

  it('does not delete when the renderer profile scope changes during cleanup', async () => {
    const placeholder = untouchedStartupChat('profile-transition')
    const indexResult = deferred<{
      session_id: string
      landmarks: []
      latest_seq: number
      event_count: number
    }>()
    const harness = installStartupCleanupHarness(profile, [placeholder], {
      timelineIndex: () => indexResult.promise
    })
    useAppStore.setState({
      initialized: false,
      profiles: [profile],
      activeProfileId: profile.id,
      profileGeneration: 7,
      switchingProfileId: null,
      sessions: [],
      selectedSessionId: null,
      chatPanes: { primary: null, secondary: null },
      snapshots: {}
    })

    const initialize = useAppStore.getState().initialize()
    await vi.waitFor(() => expect(harness.timelineIndex).toHaveBeenCalledWith(placeholder.id))
    useAppStore.setState({
      profiles: [{ ...profile, id: 'other-profile', serverIdentity: 'other-server' }],
      activeProfileId: 'other-profile',
      profileGeneration: 8
    })
    indexResult.resolve({
      session_id: placeholder.id,
      landmarks: [],
      latest_seq: 1,
      event_count: 1
    })
    await initialize

    expect(harness.remove).not.toHaveBeenCalled()
  })

  it('fails safe when cleanup evidence cannot be loaded', async () => {
    const placeholder = untouchedStartupChat('cleanup-error')
    const harness = installStartupCleanupHarness(profile, [placeholder], {
      sessionsList: () => Promise.reject(new Error('sessions unavailable'))
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(harness.remove).not.toHaveBeenCalled()
    expect(useAppStore.getState().sessions).toEqual([placeholder])
    expect(harness.log).toHaveBeenCalledWith(
      'bootstrap',
      'untouched new chat cleanup unavailable',
      expect.objectContaining({ error: 'sessions unavailable' })
    )
  })
})

describe('bootstrap', () => {
  it('keeps the inspector open or closed as one app setting when a server bootstraps', async () => {
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: [], collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn(() => () => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, activeProfileId: null, profileGeneration: 0,
      switchingProfileId: null, selectedSessionId: null, sessions: [], snapshots: {}
    })
    useAppStore.getState().setInspectorVisible(true)

    await useAppStore.getState().initialize()

    expect(useAppStore.getState().inspectorVisible).toBe(true)
    expect(localStorage.getItem('agentsdock:inspector-visible')).toBe('true')
  })

  it('loads when the browser blocks storage, as the shared-chat page may', async () => {
    const storage = Object.getOwnPropertyDescriptor(window, 'localStorage')!
    Object.defineProperty(window, 'localStorage', { configurable: true, get: () => { throw new DOMException('blocked', 'SecurityError') } })
    vi.resetModules()
    try {
      const { useAppStore: fresh } = await import('./app-store')
      expect(fresh.getState().inspectorVisible).toBe(false)
    } finally {
      Object.defineProperty(window, 'localStorage', storage)
    }
  })

  it('preserves a matching live connection published while cached bootstrap is pending', async () => {
    const profile = profileFor('profile-live')
    const pendingBootstrap = deferred<ProfileBootstrapPayload>()
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn(() => pendingBootstrap.promise),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: {
          on: vi.fn((channel: string, handler: (payload: any) => void) => {
            handlers.set(channel, handler)
            return () => undefined
          })
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      switchingProfileId: null, connected: false, health: null, activeSessionIds: new Set(),
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, syncBySession: {}
    })

    const initializing = useAppStore.getState().initialize()
    const health: Health = {
      ok: true,
      api_contract_version: 8,
      websocket_runtime: true,
      server_identity: 'server-live',
      server_instance_id: 'instance-live',
      active: ['chat-running']
    }
    handlers.get('server:connection')?.({
      connected: true,
      connectionState: 'online',
      profileId: profile.id,
      profileGeneration: 7,
      health
    })
    // A later heartbeat without a Health body retains the authenticated
    // snapshot just as the normal connection reducer does.
    handlers.get('server:connection')?.({
      connected: true,
      connectionState: 'online',
      profileId: profile.id,
      profileGeneration: 7
    })
    // A different profile's concurrent event must not cross the bootstrap
    // scope boundary even if it arrives later.
    handlers.get('server:connection')?.({
      connected: true,
      connectionState: 'online',
      profileId: 'profile-other',
      profileGeneration: 9,
      health: { ...health, active: ['wrong-chat'] }
    })
    pendingBootstrap.resolve(profileBootstrap(profile, [profile], 7))

    await initializing

    expect(useAppStore.getState()).toMatchObject({
      initialized: true,
      activeProfileId: profile.id,
      profileGeneration: 7,
      connected: true,
      health
    })
    expect([...useAppStore.getState().activeSessionIds]).toEqual(['chat-running'])
  })

  it('restores and hydrates both persisted split chats without changing focus', async () => {
    const chatA = sessionFor('chat-a')
    const chatB = sessionFor('chat-b')
    const cached = vi.fn(async (sessionId: string) => snapshot(sessionId, [eventFor(sessionId, sessionId === 'chat-a' ? 10 : 20)]))
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: { ok: true }, sessions: [chatA, chatB], jobs: [], runtimeCatalog: null,
          selectedSessionId: chatB.id, folderOrder: [], collapsedFolders: [], archivedCollapsed: false,
          activeProfileId: 'local', profiles: [profileFor('local')], profileGeneration: 1
        }),
        timeline: { cached, subscribe, open: vi.fn(), unsubscribe: vi.fn().mockResolvedValue(undefined) },
        preferences: {
          getScoped: vi.fn().mockResolvedValue({ primary: chatA.id, secondary: chatB.id, focusedPane: 'secondary' }),
          get: vi.fn().mockResolvedValue(null), setScoped: vi.fn().mockResolvedValue(undefined), set: vi.fn().mockResolvedValue(undefined)
        },
        servers: { refresh: vi.fn().mockResolvedValue({
          ...profileBootstrap(profileFor('local'), [profileFor('local')], 1, chatA),
          sessions: [chatA, chatB],
          selectedSessionId: chatB.id
        }) },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      snapshots: {}, loadingSessionIds: new Set(), syncBySession: {}
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(useAppStore.getState().chatPanes).toEqual({ primary: chatA.id, secondary: chatB.id })
    expect(useAppStore.getState().focusedChatPane).toBe('secondary')
    expect(useAppStore.getState().selectedSessionId).toBe(chatB.id)
    expect(useAppStore.getState().snapshots[chatA.id]).toBeDefined()
    expect(useAppStore.getState().snapshots[chatB.id]).toBeDefined()
    expect(subscribe).toHaveBeenCalledWith(chatA.id, 10)
    expect(subscribe).toHaveBeenCalledWith(chatB.id, 20)
  })

  it('restores an explicitly visible archived chat instead of replacing it with the active fallback', async () => {
    const archived = { ...sessionFor('archived-chat'), archived: true }
    const active = sessionFor('active-chat')
    const subscribe = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [archived, active], jobs: [], runtimeCatalog: null,
          selectedSessionId: active.id, folderOrder: [], collapsedFolders: [], archivedCollapsed: false,
          activeProfileId: 'local', profiles: [profileFor('local')], profileGeneration: 1
        }),
        timeline: {
          cached: vi.fn(async (sessionId: string) => snapshot(sessionId, [eventFor(sessionId, 4)])),
          subscribe, open: vi.fn(), unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: {
          getScoped: vi.fn().mockResolvedValue({ primary: archived.id, secondary: null, focusedPane: 'primary' }),
          get: vi.fn().mockResolvedValue(null), setScoped: vi.fn().mockResolvedValue(undefined), set: vi.fn().mockResolvedValue(undefined)
        },
        servers: { refresh: vi.fn().mockResolvedValue({
          ...profileBootstrap(profileFor('local'), [profileFor('local')], 1, active), sessions: [archived, active]
        }) },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], chatPanes: { primary: null, secondary: null }, focusedChatPane: 'primary', selectedSessionId: null,
      snapshots: {}, loadingSessionIds: new Set(), syncBySession: {}
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()

    expect(useAppStore.getState().chatPanes).toEqual({ primary: archived.id, secondary: null })
    expect(useAppStore.getState().selectedSessionId).toBe(archived.id)
    expect(useAppStore.getState().snapshots[archived.id]).toBeDefined()
    expect(subscribe).toHaveBeenCalledWith(archived.id, 4)
  })

  it('coalesces concurrent React StrictMode initialization calls', async () => {
    let resolveBootstrap!: (payload: BootstrapPayload) => void
    const bootstrap = vi.fn(() => new Promise<BootstrapPayload>(resolve => { resolveBootstrap = resolve }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap,
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, sessions: [], selectedSessionId: null })
    const first = useAppStore.getState().initialize()
    const second = useAppStore.getState().initialize()
    expect(bootstrap).toHaveBeenCalledTimes(1)
    resolveBootstrap({
      settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
      health: null,
      sessions: [],
      jobs: [],
      runtimeCatalog: null,
      folderOrder: [],
      collapsedFolders: [],
      archivedCollapsed: false
    })
    await Promise.all([first, second])
    expect(useAppStore.getState().initialized).toBe(true)
  })

  it('reports missing WebSocket support instead of retrying forever', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null,
          sessions: [],
          jobs: [],
          runtimeCatalog: null,
          folderOrder: [],
          collapsedFolders: [],
          archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: {
          on: vi.fn((channel: string, handler: (payload: any) => void) => {
            handlers.set(channel, handler)
            return () => {}
          })
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, selectedSessionId: null, connected: false, syncStatus: 'idle', syncError: null })

    await useAppStore.getState().initialize()
    useAppStore.setState({
      chatPanes: { primary: 'chat-a', secondary: 'chat-b' },
      focusedChatPane: 'primary',
      selectedSessionId: 'chat-a',
      sessions: [sessionFor('chat-a'), sessionFor('chat-b')],
      syncStatus: 'reconnecting',
      syncBySession: {
        'chat-a': { status: 'reconnecting', error: null },
        'chat-b': { status: 'live', error: null }
      }
    })
    handlers.get('server:connection')?.({
      connected: true,
      profileId: useAppStore.getState().activeProfileId,
      profileGeneration: useAppStore.getState().profileGeneration,
      health: { ok: true, api_contract_version: 8, websocket_runtime: false }
    })

    expect(useAppStore.getState().syncStatus).toBe('error')
    expect(useAppStore.getState().syncError).toContain('missing WebSocket support')
    expect(useAppStore.getState().syncBySession['chat-a']).toEqual(expect.objectContaining({ status: 'error' }))
    expect(useAppStore.getState().syncBySession['chat-b']).toEqual(expect.objectContaining({ status: 'error' }))
    expect(useAppStore.getState().syncBySession['chat-b'].error).toContain('missing WebSocket support')
  })

  it('invalidates stale route grants and refreshes visible chats on reconnect', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    const staleRoute: AgentCrossChatRoute = {
      route_id: 'route-stale', revision: `rev_${'a'.repeat(32)}`, alias: 'Stale',
      target_session_id: 'chat-old', actions: ['instruction'],
      created_at: '2026-09-05T00:00:00Z', updated_at: '2026-09-05T00:00:00Z',
      target: { title: 'Stale', folder: null, backend: 'codex', available: true, unavailable_reason: null }
    }
    const freshRoute: AgentCrossChatRoute = {
      ...staleRoute, route_id: 'route-fresh', revision: `rev_${'b'.repeat(32)}`,
      alias: 'Fresh', target_session_id: 'chat-fresh', target: { ...staleRoute.target, title: 'Fresh' }
    }
    let resolveRoutes!: (snapshot: { routes: AgentCrossChatRoute[]; max_routes: number }) => void
    const list = vi.fn(() => new Promise<{ routes: AgentCrossChatRoute[]; max_routes: number }>(resolve => {
      resolveRoutes = resolve
    }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: [], collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        agentRoutes: { list },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      snapshots: {}, connected: false, agentRoutesBySession: {}
    })
    await useAppStore.getState().initialize()
    const health = { ...durableRouteHealth(), server_identity: 'server-a', server_instance_id: 'instance-new' }
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 7,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      sessions: [sessionFor('chat-a')], selectedSessionId: 'chat-a',
      chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary',
      health: { ...health, server_instance_id: 'instance-old' }, connected: false,
      agentRoutesBySession: { 'chat-a': { routes: [staleRoute], max_routes: 16 } }
    })

    handlers.get('server:connection')?.({
      connected: true, profileId: 'profile-a', profileGeneration: 7, health
    })

    expect(useAppStore.getState().agentRoutesBySession).toEqual({})
    expect(list).toHaveBeenCalledWith(
      { profileId: 'profile-a', profileGeneration: 7, serverIdentity: 'server-a' },
      'chat-a'
    )
    resolveRoutes({ routes: [freshRoute], max_routes: 16 })
    await vi.waitFor(() => expect(useAppStore.getState().agentRoutesBySession['chat-a']?.routes).toEqual([freshRoute]))
  })

  it('refreshes agentRoutesBySession when agent_handoff_route_* live events arrive', async () => {
    const handlers = new Map<string, (payload: any) => void>()
    const list = vi.fn().mockResolvedValue({ routes: [], max_routes: 16 })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null, sessions: [], jobs: [], runtimeCatalog: null,
          folderOrder: [], collapsedFolders: [], archivedCollapsed: false
        }),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        agentRoutes: { list },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      snapshots: {}, connected: false, agentRoutesBySession: {}
    })
    await useAppStore.getState().initialize()
    useAppStore.setState({
      activeProfileId: 'profile-a', profileGeneration: 7,
      profiles: [{ id: 'profile-a', name: 'Server', serverIdentity: 'server-a' } as PublicServerProfile],
      sessions: [sessionFor('chat-a')], selectedSessionId: 'chat-a',
      chatPanes: { primary: 'chat-a', secondary: null }, focusedChatPane: 'primary',
      health: { ...durableRouteHealth(), server_identity: 'server-a' }, connected: true,
      agentRoutesBySession: {}
    })

    for (const [index, type] of (['agent_handoff_route_created', 'agent_handoff_route_updated', 'agent_handoff_route_deleted'] as const).entries()) {
      list.mockClear()
      handlers.get('server:event')?.({
        profileId: 'profile-a',
        profileGeneration: 7,
        event: { id: `route-evt-${index}`, seq: index + 1, session_id: 'chat-a', ts: '2026-12-09T00:00:00Z', type }
      })
      await vi.waitFor(() => expect(list).toHaveBeenCalledWith(
        { profileId: 'profile-a', profileGeneration: 7, serverIdentity: 'server-a' },
        'chat-a'
      ))
    }
  })
})

describe('live reasoning summary store integration', () => {
  it('fences transient summaries by profile and revision, reconciles completion, and clears on reconnect', async () => {
    const profile = profileFor('profile-reasoning')
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profile, [profile], 3)),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined), notify: vi.fn() },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {} })
    await useAppStore.getState().initialize()
    const initial = snapshot('chat-1', [event('turn_started', { run_id: 'run' })])
    useAppStore.setState({ snapshots: { 'chat-1': initial }, selectedSessionId: 'chat-1',
      chatPanes: { primary: 'chat-1', secondary: null }, sessions: [initial.session] })
    const context = { profileId: profile.id, profileGeneration: 3, sessionId: 'chat-1' }
    const stream = { type: 'reasoning_summary_stream', session_id: 'chat-1', instance_id: 'server-one', revision: 2,
      items: [{ run_id: 'run', item_id: 'thought', backend: 'codex', phase: 'summary', text: 'First section',
        ts: '2026-09-20T04:00:00Z', after_seq: 1 }] }
    const deliver = handlers.get('server:reasoning-stream')!
    deliver({ ...context, snapshot: stream })
    expect(useAppStore.getState().snapshots['chat-1'].reasoningStream).toEqual(stream)
    expect(useAppStore.getState().snapshots['chat-1'].events).toBe(initial.events)
    for (const payload of [
      { ...context, profileGeneration: 2, snapshot: { ...stream, revision: 9, items: [] } },
      { ...context, profileId: 'other-server', snapshot: { ...stream, revision: 9, items: [] } },
      { ...context, snapshot: { ...stream, revision: 1, items: [] } },
      { ...context, snapshot: { ...stream, session_id: 'wrong-chat', revision: 9, items: [] } }
    ]) deliver(payload)
    expect(useAppStore.getState().snapshots['chat-1'].reasoningStream).toEqual(stream)
    handlers.get('server:event')!({ ...context, event: event('reasoning_summary', {
      id: 'completed-thought', seq: 2, run_id: 'run', item_id: 'thought', text: 'Authoritative final section'
    }) })
    deliver({ ...context, snapshot: { ...stream, revision: 3, items: [] } })
    expect(useAppStore.getState().snapshots['chat-1'].events.at(-1)?.text).toBe('Authoritative final section')
    expect(useAppStore.getState().snapshots['chat-1'].reasoningStream?.items).toEqual([])
    deliver({ ...context, snapshot: { ...stream, revision: 4 } })
    handlers.get('server:sync')!({ ...context, state: 'reconnecting' })
    expect(useAppStore.getState().snapshots['chat-1'].reasoningStream).toBeUndefined()
    deliver({ ...context, snapshot: { ...stream, instance_id: 'server-two', revision: 0 } })
    expect(useAppStore.getState().snapshots['chat-1'].reasoningStream?.instance_id).toBe('server-two')
    useAppStore.setState({ selectedSessionId: null, chatPanes: { primary: null, secondary: null } })
    handlers.get('server:sync')!({ ...context, state: 'idle' })
    expect(useAppStore.getState().snapshots['chat-1'].reasoningStream).toBeUndefined()
  })
})

describe('job run chats', () => {
  afterEach(() => vi.restoreAllMocks())

  it('leaves job run chats out of the dock badge, while one that needs the user still notifies', async () => {
    const profile = { ...profileFor('profile-badge'), serverIdentity: 'server-badge' }
    const handlers = new Map<string, (payload: any) => void>()
    const setBadge = vi.fn().mockResolvedValue(undefined)
    const notify = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profile, [profile], 3)),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge, notify },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    const focus = vi.spyOn(document, 'hasFocus').mockReturnValue(false)
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, collapsedFolders: new Set(), archivedCollapsed: false
    })
    await useAppStore.getState().initialize()
    const ordinary = { ...sessionFor('ordinary-chat'), manual_unread: true }
    const run = { ...sessionFor('nightly-run'), title: 'Nightly sweep', latest_agent_event_seq: 4, scheduled_job_run: { job_id: 'job-1', session_id: ordinary.id } }
    useAppStore.setState({ sessions: [ordinary, run], selectedSessionId: ordinary.id, chatPanes: { primary: ordinary.id, secondary: null } })

    handlers.get('server:sessions')?.({ profileId: profile.id, profileGeneration: 3, sessions: [ordinary, run] })
    expect(setBadge).toHaveBeenLastCalledWith(1)
    handlers.get('server:sessions')?.({ profileId: profile.id, profileGeneration: 3, sessions: [ordinary, { ...run, codex_needs_user_action: true }] })
    expect(notify).toHaveBeenCalledWith(expect.objectContaining({ title: 'Nightly sweep', body: 'The agent is waiting for you', sessionId: run.id }))
    focus.mockRestore()
  })

  it('opens the first chat other than a job run chat when none is selected', async () => {
    const parent = sessionFor('parent-chat')
    const run = { ...sessionFor('nightly-run'), scheduled_job_run: { job_id: 'job-1', session_id: parent.id } }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null,
          sessions: [run, parent],
          jobs: [],
          runtimeCatalog: null,
          selectedSessionId: null,
          folderOrder: [],
          collapsedFolders: [],
          archivedCollapsed: false
        } satisfies BootstrapPayload),
        timeline: {
          cached: vi.fn(async (sessionId: string) => ({ ...snapshot(sessionId, []), session: sessionFor(sessionId), historyVerified: true })),
          subscribe: vi.fn().mockResolvedValue(undefined),
          open: vi.fn(),
          unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: { get: vi.fn().mockResolvedValue(null), set: vi.fn().mockResolvedValue(undefined) },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, collapsedFolders: new Set(), archivedCollapsed: false
    })

    await useAppStore.getState().initialize()

    expect(useAppStore.getState().selectedSessionId).toBe(parent.id)
  })

  it('keeps Archived collapsed for an emergency in an archived job run chat, which Archived does not list', async () => {
    const parent = sessionFor('parent-chat')
    const run = {
      ...sessionFor('nightly-run'), archived: true, scheduled_job_run: { job_id: 'job-1', session_id: parent.id },
      emergency_alert: { id: 'alert-1', status: 'active', severity: 'critical', message: 'Disk full', raised_at: '2026-10-29T12:00:00Z' }
    } satisfies Session
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null,
          sessions: [parent, run],
          jobs: [],
          runtimeCatalog: null,
          selectedSessionId: parent.id,
          folderOrder: [],
          collapsedFolders: [],
          archivedCollapsed: true
        } satisfies BootstrapPayload),
        timeline: {
          cached: vi.fn(async (sessionId: string) => ({ ...snapshot(sessionId, []), session: sessionFor(sessionId), historyVerified: true })),
          subscribe: vi.fn().mockResolvedValue(undefined),
          open: vi.fn(),
          unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: { get: vi.fn().mockResolvedValue(null), set: vi.fn().mockResolvedValue(undefined) },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, collapsedFolders: new Set(), archivedCollapsed: true
    })

    await useAppStore.getState().initialize()

    expect(useAppStore.getState().archivedCollapsed).toBe(true)
  })
})

describe('emergency alert store integration', () => {
  afterEach(() => vi.restoreAllMocks())

  it('expands the collapsed folders an alerted chat is within, and no others, at startup and when sessions arrive', async () => {
    const profile = { ...profileFor('profile-emergency'), serverIdentity: 'server-emergency' }
    const alerted = emergencySessionFor('paper', { folder: 'Work/Papers/2026' })
    const collapsed = ['Work', 'Work/Papers', 'Workshop', 'Lab']
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({ ...profileBootstrap(profile, [profile], 3, alerted), collapsedFolders: collapsed }),
        timeline: {
          cached: vi.fn(async (sessionId: string) => ({ ...snapshot(sessionId, []), session: sessionFor(sessionId), historyVerified: true })),
          subscribe: vi.fn().mockResolvedValue(undefined),
          open: vi.fn(),
          unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: { get: vi.fn().mockResolvedValue(null), set: vi.fn().mockResolvedValue(undefined) },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined), notify: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, collapsedFolders: new Set(), archivedCollapsed: false
    })

    await useAppStore.getState().initialize()
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Workshop', 'Lab'])

    useAppStore.setState({ collapsedFolders: new Set(collapsed) })
    handlers.get('server:sessions')?.({ profileId: profile.id, profileGeneration: 3, sessions: [alerted] })
    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Workshop', 'Lab'])
  })

  it('sends one reason-bearing emergency notification and suppresses the generic message duplicate', async () => {
    const profile = { ...profileFor('profile-emergency'), serverIdentity: 'server-emergency' }
    const handlers = new Map<string, (payload: any) => void>()
    const notify = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profile, [profile], 3)),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined), notify },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    const focus = vi.spyOn(document, 'hasFocus').mockReturnValue(false)
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, collapsedFolders: new Set(), archivedCollapsed: false
    })
    await useAppStore.getState().initialize()
    const previous = { ...sessionFor('deployment-watch'), title: 'Deployment watch', latest_agent_event_seq: 4 }
    const emergency = emergencySessionFor('deployment-watch', {
      title: 'Deployment watch', latest_agent_event_seq: 5
    })
    useAppStore.setState({ sessions: [previous] })

    const payload = { profileId: profile.id, profileGeneration: 3, sessions: [emergency] }
    handlers.get('server:sessions')?.(payload)
    handlers.get('server:sessions')?.(payload)

    expect(notify).toHaveBeenCalledOnce()
    expect(notify).toHaveBeenCalledWith({
      title: 'EMERGENCY · Deployment watch',
      body: 'Immediate attention is required for deployment-watch.',
      profileId: profile.id,
      serverIdentity: 'server-emergency',
      sessionId: 'deployment-watch',
      emergencyAlertId: emergency.emergency_alert?.id
    })
    focus.mockRestore()
  })

  it('expands the exact collapsed folder and archived section when a server session event raises emergencies', async () => {
    const profile = profileFor('profile-emergency-layout')
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profile, [profile], 4)),
        native: {
          log: vi.fn().mockResolvedValue(undefined),
          setBadge: vi.fn().mockResolvedValue(undefined),
          notify: vi.fn().mockResolvedValue(undefined)
        },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}
    })
    await useAppStore.getState().initialize()
    const operations = { ...sessionFor('operations-chat'), folder: 'Operations' }
    const archived = { ...sessionFor('archived-chat'), archived: true }
    useAppStore.setState({
      sessions: [operations, archived],
      selectedSessionId: operations.id,
      chatPanes: { primary: operations.id, secondary: null },
      collapsedFolders: new Set(['Operations', 'Research']),
      archivedCollapsed: true
    })

    handlers.get('server:sessions')?.({
      profileId: profile.id,
      profileGeneration: 4,
      sessions: [
        emergencySessionFor(operations.id, { folder: 'Operations' }),
        emergencySessionFor(archived.id, { archived: true })
      ]
    })

    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Research'])
    expect(useAppStore.getState().archivedCollapsed).toBe(false)
  })

  it('keeps the collapsedFolders reference when a session event removes nothing from it', async () => {
    const profile = profileFor('profile-collapsed-stable')
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profile, [profile], 4)),
        native: {
          log: vi.fn().mockResolvedValue(undefined),
          setBadge: vi.fn().mockResolvedValue(undefined),
          notify: vi.fn().mockResolvedValue(undefined)
        },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}
    })
    await useAppStore.getState().initialize()
    const collapsedFolders = new Set(['Research'])
    useAppStore.setState({ sessions: [sessionFor('quiet-chat')], collapsedFolders })

    const payload = { profileId: profile.id, profileGeneration: 4, sessions: [{ ...sessionFor('quiet-chat'), title: 'Renamed' }] }
    handlers.get('server:sessions')?.(payload)
    handlers.get('server:sessions')?.(payload)

    expect(useAppStore.getState().sessions[0]?.title).toBe('Renamed')
    expect(useAppStore.getState().collapsedFolders).toBe(collapsedFolders)
  })

  it('expands emergency sections while restoring the bootstrap cache', async () => {
    const operations = emergencySessionFor('bootstrap-operations', { folder: 'Operations' })
    const archived = emergencySessionFor('bootstrap-archived', { archived: true })
    const sessions = new Map([operations, archived].map(session => [session.id, session]))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue({
          settings: { serverUrl: 'http://example.test', hasAccessToken: false, serverSetupComplete: true },
          health: null,
          sessions: [operations, archived],
          jobs: [],
          runtimeCatalog: null,
          selectedSessionId: operations.id,
          folderOrder: ['Operations', 'Research'],
          collapsedFolders: ['Operations', 'Research'],
          archivedCollapsed: true
        } satisfies BootstrapPayload),
        timeline: {
          cached: vi.fn(async (sessionId: string) => ({
            ...snapshot(sessionId, []),
            session: sessions.get(sessionId) ?? sessionFor(sessionId),
            historyVerified: true
          })),
          subscribe: vi.fn().mockResolvedValue(undefined),
          open: vi.fn(),
          unsubscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: {
          get: vi.fn().mockResolvedValue(null),
          set: vi.fn().mockResolvedValue(undefined)
        },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn().mockReturnValue(() => {}) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      sessions: [], selectedSessionId: null, chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', snapshots: {}, collapsedFolders: new Set(), archivedCollapsed: false
    })

    await useAppStore.getState().initialize()

    expect([...useAppStore.getState().collapsedFolders]).toEqual(['Research'])
    expect(useAppStore.getState().archivedCollapsed).toBe(false)
  })

  it('reconciles acknowledgement success into both the session list and cached snapshot', async () => {
    const active = emergencySessionFor('ack-success')
    const acknowledged: Session = {
      ...active,
      emergency_alert: { ...active.emergency_alert!, status: 'acknowledged', acknowledged_at: '2026-08-25T12:05:00Z' },
      unacknowledged_emergency_count: 0
    }
    const acknowledgeEmergency = vi.fn().mockResolvedValue(acknowledged)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { acknowledgeEmergency } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profiles: [profileFor('local')], profileGeneration: 7, switchingProfileId: null,
      sessions: [active], snapshots: { [active.id]: { ...snapshot(active.id, []), session: active } }, error: null
    })

    await expect(useAppStore.getState().acknowledgeEmergency(active.id, active.emergency_alert!.id)).resolves.toBe(true)

    expect(acknowledgeEmergency).toHaveBeenCalledWith(active.id, active.emergency_alert!.id)
    expect(useAppStore.getState().sessions[0]).toMatchObject({
      id: active.id,
      emergency_alert: { id: active.emergency_alert!.id, status: 'acknowledged' },
      unacknowledged_emergency_count: 0
    })
    expect(useAppStore.getState().snapshots[active.id].session).toBe(useAppStore.getState().sessions[0])
  })

  it('leaves the active alert intact when acknowledgement fails', async () => {
    const active = emergencySessionFor('ack-failure')
    const acknowledgeEmergency = vi.fn().mockRejectedValue(new Error('Acknowledgement was rejected'))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { sessions: { acknowledgeEmergency } } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: 'local', profiles: [profileFor('local')], profileGeneration: 8, switchingProfileId: null,
      sessions: [active], snapshots: { [active.id]: { ...snapshot(active.id, []), session: active } }, error: null
    })

    await expect(useAppStore.getState().acknowledgeEmergency(active.id, active.emergency_alert!.id)).resolves.toBe(false)

    expect(acknowledgeEmergency).toHaveBeenCalledWith(active.id, active.emergency_alert!.id)
    expect(useAppStore.getState().sessions[0].emergency_alert).toEqual(active.emergency_alert)
    expect(useAppStore.getState().snapshots[active.id].session.emergency_alert).toEqual(active.emergency_alert)
    expect(useAppStore.getState().error).toBe('Acknowledgement was rejected')
  })
})

describe('server profile switching', () => {
  afterEach(() => cancelPendingSteering())

  it('keeps a Force Send lease when flushing or switching fails before profile adoption', async () => {
    const profileA = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const profileB = { ...profileFor('profile-b'), serverIdentity: 'server-b' }
    const scope: SteeringScope = {
      profileId: profileA.id,
      profileGeneration: 1,
      serverIdentity: profileA.serverIdentity,
      sessionId: 'chat-a'
    }
    const switchProfile = vi.fn().mockRejectedValue(new Error('Profile B is offline'))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        queue: {
          runNow: vi.fn(() => new Promise(() => undefined)),
          list: vi.fn().mockResolvedValue([])
        },
        servers: { switch: switchProfile },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA, profileB],
      activeProfileId: profileA.id,
      profileGeneration: 1,
      switchingProfileId: null,
      selectedSessionId: scope.sessionId,
      sessions: [sessionFor(scope.sessionId)],
      error: null
    })
    const pendingSteer = steerQueuedTurn(scope, 'queued-a')
    const flushFailure = new Error('Draft flush failed')
    const failFlush = (event: globalThis.Event) => {
      const detail = (event as CustomEvent<{ waitUntil(promise: Promise<unknown>): void }>).detail
      detail.waitUntil(Promise.reject(flushFailure))
    }
    window.addEventListener('agentsdock:flush-draft', failFlush)

    try {
      await expect(useAppStore.getState().switchServer(profileB.id)).rejects.toBe(flushFailure)
      expect(switchProfile).not.toHaveBeenCalled()
      expect(isSteeringPending(scope)).toBe(true)

      window.removeEventListener('agentsdock:flush-draft', failFlush)
      await expect(useAppStore.getState().switchServer(profileB.id)).rejects.toThrow('offline')
      expect(isSteeringPending(scope)).toBe(true)
    } finally {
      window.removeEventListener('agentsdock:flush-draft', failFlush)
      cancelPendingSteering()
      await expect(pendingSteer).rejects.toThrow('active server changed')
    }
  })

  it('switches and verifies a notification profile before selecting a reused session ID', async () => {
    const profileA = profileFor('profile-a')
    const profileB = profileFor('profile-b')
    const handlers = new Map<string, (payload: any) => void>()
    const switchProfile = vi.fn().mockResolvedValue(profileBootstrap(profileB, [profileA, profileB], 2, { ...sessionFor('same'), title: 'B chat' }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profileA, [profileA, profileB], 1, { ...sessionFor('same'), title: 'A chat' })),
        servers: { switch: switchProfile },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, selectedSessionId: null })
    await useAppStore.getState().initialize()
    const originalSelectSession = useAppStore.getState().selectSession
    const selectSession = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({ selectSession })

    handlers.get('native:notification')?.({ profileId: profileB.id, serverIdentity: null, sessionId: 'same' })

    await vi.waitFor(() => expect(selectSession).toHaveBeenCalledWith('same'))
    expect(switchProfile).toHaveBeenCalledWith(profileB.id)
    expect(switchProfile.mock.invocationCallOrder[0]).toBeLessThan(selectSession.mock.invocationCallOrder[0])
    useAppStore.setState({ selectSession: originalSelectSession })
  })

  it('reports success from the public notification route action only after selecting the exact chat', async () => {
    const profile = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const chat = sessionFor('notified')
    const originalSelectSession = useAppStore.getState().selectSession
    const selectSession = vi.fn(async (sessionId: string) => {
      useAppStore.setState({ selectedSessionId: sessionId })
    })
    useAppStore.setState({
      profiles: [profile],
      activeProfileId: profile.id,
      switchingProfileId: null,
      sessions: [chat],
      selectedSessionId: null,
      selectSession,
      error: null
    })

    try {
      await expect(useAppStore.getState().openNotificationRoute({
        profileId: profile.id,
        serverIdentity: profile.serverIdentity ?? null,
        sessionId: chat.id
      })).resolves.toBe(true)

      expect(selectSession).toHaveBeenCalledOnce()
      expect(selectSession).toHaveBeenCalledWith(chat.id)
      expect(useAppStore.getState().selectedSessionId).toBe(chat.id)
    } finally {
      useAppStore.setState({ selectSession: originalSelectSession })
    }
  })

  it('opens the terminal tab a shell notification names, and nothing once that tab is closed', async () => {
    const profile = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const terminal = { id: 'term_1', kind: 'terminal' as const, name: null, folder: 'General', cwd: '/work', url: null, page_title: null, created_at: '', updated_at: '' }
    useAppStore.setState({ profiles: [profile], activeProfileId: profile.id, switchingProfileId: null, surfaces: [terminal], selectedSurfaceId: null, error: null })
    const route = { profileId: profile.id, serverIdentity: 'server-a', sessionId: terminal.id, surface: true }

    await expect(useAppStore.getState().openNotificationRoute(route)).resolves.toBe(true)
    expect(useAppStore.getState().selectedSurfaceId).toBe(terminal.id)

    useAppStore.setState({ surfaces: [], selectedSurfaceId: null })
    await expect(useAppStore.getState().openNotificationRoute(route)).resolves.toBe(false)
    expect(useAppStore.getState().selectedSurfaceId).toBeNull()
  })

  it('reports failure from the public notification route action when the saved identity changed', async () => {
    const profile = { ...profileFor('profile-a'), serverIdentity: 'new-identity' }
    const chat = sessionFor('notified')
    const originalSelectSession = useAppStore.getState().selectSession
    const selectSession = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({
      profiles: [profile],
      activeProfileId: profile.id,
      switchingProfileId: null,
      sessions: [chat],
      selectedSessionId: null,
      selectSession,
      error: null
    })

    try {
      await expect(useAppStore.getState().openNotificationRoute({
        profileId: profile.id,
        serverIdentity: 'old-identity',
        sessionId: chat.id
      })).resolves.toBe(false)

      expect(selectSession).not.toHaveBeenCalled()
      expect(useAppStore.getState().error).toContain('identity')
    } finally {
      useAppStore.setState({ selectSession: originalSelectSession })
    }
  })

  it('waits for canonical identity adoption before routing a notification', async () => {
    const fallback = profileFor('profile-b')
    const canonical = { ...fallback, serverIdentity: 'server-b' }
    const other = { ...sessionFor('other'), title: 'Other chat' }
    const notified = { ...sessionFor('notified'), title: 'Notified chat' }
    const refresh = deferred<ProfileBootstrapPayload>()
    const handlers = new Map<string, (payload: any) => void>()
    const cached = profileBootstrap(fallback, [fallback], 4)
    const canonicalPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(canonical, [canonical], 4),
      sessions: [other, notified],
      selectedSessionId: other.id
    }
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(cached),
        servers: { refresh: vi.fn().mockReturnValue(refresh.promise) },
        preferences: {
          get: vi.fn().mockResolvedValue(''),
          set: vi.fn().mockResolvedValue(undefined),
          getScoped: vi.fn().mockResolvedValue(''),
          setScoped: vi.fn().mockResolvedValue(undefined)
        },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false,
      profiles: [],
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      error: null
    })
    await useAppStore.getState().initialize()
    const originalSelectSession = useAppStore.getState().selectSession
    const selectSession = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({ selectSession })

    handlers.get('server:profiles')?.({ activeProfileId: fallback.id, profiles: [canonical], profileGeneration: 4 })
    handlers.get('native:notification')?.({ profileId: fallback.id, serverIdentity: 'server-b', sessionId: notified.id })
    await settleMicrotasks()

    expect(useAppStore.getState().switchingProfileId).toBe(fallback.id)
    expect(selectSession).not.toHaveBeenCalled()

    refresh.resolve(canonicalPayload)
    await vi.waitFor(() => expect(selectSession).toHaveBeenCalledWith(notified.id))
    expect(useAppStore.getState().activeProfileId).toBe(fallback.id)
    expect(useAppStore.getState().profiles[0]?.serverIdentity).toBe('server-b')
    useAppStore.setState({ selectSession: originalSelectSession })
  })

  it('actively refreshes an unsolicited canonical identity adoption and unlocks cached chat selection', async () => {
    const fallback = profileFor('profile-a')
    const canonical = { ...fallback, serverIdentity: 'server-a' }
    const chatA = { ...sessionFor('chat-a'), title: 'Alpha chat' }
    const chatB = { ...sessionFor('chat-b'), title: 'Beta chat' }
    const fallbackPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(fallback, [fallback], 4),
      sessions: [chatA, chatB],
      selectedSessionId: chatA.id
    }
    const canonicalPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(canonical, [canonical], 4),
      sessions: [chatA, chatB],
      selectedSessionId: chatA.id
    }
    const adoptionRefresh = deferred<ProfileBootstrapPayload>()
    const handlers = new Map<string, (payload: any) => void>()
    const refresh = vi.fn()
      .mockResolvedValueOnce(fallbackPayload)
      .mockReturnValueOnce(adoptionRefresh.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(fallbackPayload),
        servers: { refresh },
        timeline: {
          cached: vi.fn((sessionId: string) => Promise.resolve(snapshot(sessionId, [eventFor(sessionId, 1)]))),
          subscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: {
          get: vi.fn().mockImplementation((_key: string, fallbackValue: unknown) => Promise.resolve(fallbackValue)),
          set: vi.fn().mockResolvedValue(undefined),
          getScoped: vi.fn().mockImplementation((_scope: unknown, _key: string, fallbackValue: unknown) => Promise.resolve(fallbackValue)),
          setScoped: vi.fn().mockResolvedValue(undefined)
        },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false,
      profiles: [],
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {},
      error: null
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()
    expect(refresh).toHaveBeenCalledTimes(1)

    handlers.get('server:profiles')?.({ activeProfileId: fallback.id, profiles: [canonical], profileGeneration: 4 })
    expect(useAppStore.getState().switchingProfileId).toBe(fallback.id)
    await settleMicrotasks()
    expect(refresh).toHaveBeenCalledTimes(2)
    expect(refresh).toHaveBeenLastCalledWith(fallback.id, 4)

    await useAppStore.getState().selectSession(chatB.id)
    expect(useAppStore.getState().selectedSessionId).toBe(chatA.id)

    adoptionRefresh.resolve(canonicalPayload)
    await vi.waitFor(() => expect(useAppStore.getState().switchingProfileId).toBeNull())
    expect(useAppStore.getState().profiles[0]?.serverIdentity).toBe('server-a')

    await useAppStore.getState().selectSession(chatB.id)
    expect(useAppStore.getState().selectedSessionId).toBe(chatB.id)
    await useAppStore.getState().selectSession(chatA.id)
    expect(useAppStore.getState().selectedSessionId).toBe(chatA.id)
  })

  it('bounds a stalled adoption refresh and releases the inert workspace through a canonical fail-safe', async () => {
    vi.useFakeTimers()
    try {
      const fallback = profileFor('profile-a')
      const canonical = { ...fallback, serverIdentity: 'server-a' }
      const chatA = sessionFor('chat-a')
      const chatB = sessionFor('chat-b')
      const fallbackPayload: ProfileBootstrapPayload = {
        ...profileBootstrap(fallback, [fallback], 5),
        sessions: [chatA, chatB],
        selectedSessionId: chatA.id
      }
      const bootstrap = vi.fn()
        .mockResolvedValueOnce(fallbackPayload)
        .mockRejectedValueOnce(new Error('cache bootstrap unavailable'))
      const refresh = vi.fn()
        .mockResolvedValueOnce(fallbackPayload)
        .mockReturnValueOnce(new Promise<ProfileBootstrapPayload>(() => undefined))
      const handlers = new Map<string, (payload: any) => void>()
      Object.defineProperty(window, 'agentsDock', {
        configurable: true,
        value: {
          bootstrap,
          servers: { refresh },
          timeline: {
            cached: vi.fn((sessionId: string) => Promise.resolve(snapshot(sessionId, [eventFor(sessionId, 1)]))),
            subscribe: vi.fn().mockResolvedValue(undefined)
          },
          preferences: {
            get: vi.fn().mockImplementation((_key: string, fallbackValue: unknown) => Promise.resolve(fallbackValue)),
            set: vi.fn().mockResolvedValue(undefined),
            getScoped: vi.fn().mockImplementation((_scope: unknown, _key: string, fallbackValue: unknown) => Promise.resolve(fallbackValue)),
            setScoped: vi.fn().mockResolvedValue(undefined)
          },
          native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
          events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
        } as unknown as AgentsDockAPI
      })
      useAppStore.setState({
        initialized: false,
        profiles: [],
        activeProfileId: null,
        profileGeneration: 0,
        switchingProfileId: null,
        selectedSessionId: null,
        sessions: [],
        snapshots: {},
        drafts: {},
        error: null
      })

      await useAppStore.getState().initialize()
      await settleMicrotasks()
      handlers.get('server:profiles')?.({ activeProfileId: fallback.id, profiles: [canonical], profileGeneration: 5 })
      await settleMicrotasks()
      expect(refresh).toHaveBeenCalledTimes(2)
      expect(useAppStore.getState().switchingProfileId).toBe(fallback.id)

      await vi.advanceTimersByTimeAsync(45_000)
      await settleMicrotasks()

      expect(useAppStore.getState().switchingProfileId).toBeNull()
      expect(useAppStore.getState().profiles[0]?.serverIdentity).toBe('server-a')
      expect(useAppStore.getState().error).toContain('workspace could not be reloaded')
      await useAppStore.getState().selectSession(chatB.id)
      expect(useAppStore.getState().selectedSessionId).toBe(chatB.id)
    } finally {
      vi.useRealTimers()
    }
  })

  it('rejects a notification whose saved server identity changed', async () => {
    const profileA = { ...profileFor('profile-a'), serverIdentity: 'new-identity' }
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profileA, [profileA], 1, sessionFor('same'))),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({ initialized: false, selectedSessionId: null, error: null })
    await useAppStore.getState().initialize()
    const originalSelectSession = useAppStore.getState().selectSession
    const selectSession = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({ selectSession })

    handlers.get('native:notification')?.({ profileId: profileA.id, serverIdentity: 'old-identity', sessionId: 'same' })

    await vi.waitFor(() => expect(useAppStore.getState().error).toContain('identity'))
    expect(selectSession).not.toHaveBeenCalled()
    useAppStore.setState({ selectSession: originalSelectSession })
  })

  it('initializes profile state and rejects shaped events from stale profile generations', async () => {
    const profileA = profileFor('profile-a')
    const profileB = profileFor('profile-b')
    const handlers = new Map<string, (payload: any) => void>()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(profileBootstrap(profileB, [profileA, profileB], 7)),
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: {
          on: vi.fn((channel: string, handler: (payload: any) => void) => {
            handlers.set(channel, handler)
            return () => {}
          })
        }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false,
      profiles: [],
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {},
      forwardedPorts: [],
      forwardedPortsRevision: 0
    })

    await useAppStore.getState().initialize()
    expect(useAppStore.getState().activeProfileId).toBe(profileB.id)
    expect(useAppStore.getState().profileGeneration).toBe(7)
    expect(useAppStore.getState().profiles.map(profile => profile.id)).toEqual([profileA.id, profileB.id])

    const forwardedPort = {
      sessionId: 'owner-chat', remotePort: 7007, localPort: 49152,
      localUrl: 'http://127.0.0.1:49152', state: 'open' as const, error: null
    }
    handlers.get('ports:changed')?.({
      profileId: profileA.id,
      profileGeneration: 7,
      ports: [forwardedPort]
    })
    expect(useAppStore.getState().forwardedPorts).toEqual([])
    handlers.get('ports:changed')?.({
      profileId: profileB.id,
      profileGeneration: 7,
      ports: [forwardedPort]
    })
    expect(useAppStore.getState().forwardedPorts).toEqual([forwardedPort])

    const replacementPort = { ...forwardedPort, remotePort: 8080, localPort: 49153, localUrl: 'http://127.0.0.1:49153' }
    useAppStore.setState({ switchingProfileId: profileB.id })
    handlers.get('ports:changed')?.({
      profileId: profileB.id,
      profileGeneration: 7,
      ports: [replacementPort]
    })
    expect(useAppStore.getState().forwardedPorts).toEqual([replacementPort])

    useAppStore.setState({ switchingProfileId: profileA.id })
    handlers.get('ports:changed')?.({
      profileId: profileB.id,
      profileGeneration: 7,
      ports: []
    })
    expect(useAppStore.getState().forwardedPorts).toEqual([replacementPort])
    useAppStore.setState({ switchingProfileId: null })

    const current = snapshot('same-id', [eventFor('same-id', 7)])
    useAppStore.setState({ selectedSessionId: 'same-id', sessions: [sessionFor('same-id')], snapshots: { 'same-id': current } })
    handlers.get('server:timeline')?.({
      profileId: profileA.id,
      profileGeneration: 6,
      sessionId: 'same-id',
      snapshot: snapshot('same-id', [eventFor('same-id', 60)]),
      source: 'server',
      mode: 'replace'
    })
    expect(useAppStore.getState().snapshots['same-id']).toBe(current)

    handlers.get('server:profiles')?.({ activeProfileId: profileB.id, profiles: [profileA, profileB], profileGeneration: 8 })
    expect(useAppStore.getState().forwardedPorts).toEqual([])
    handlers.get('server:timeline')?.({
      profileId: profileB.id,
      profileGeneration: 7,
      sessionId: 'same-id',
      snapshot: snapshot('same-id', [eventFor('same-id', 70)]),
      source: 'server',
      mode: 'replace'
    })
    expect(useAppStore.getState().profileGeneration).toBe(8)
    expect(useAppStore.getState().snapshots['same-id']).toBe(current)
  })

  it('waits for synchronous draft flush registrations and atomically replaces profile-scoped state', async () => {
    const profileA = profileFor('profile-a')
    const profileB = profileFor('profile-b')
    let finishDraftPersistence!: () => void
    const draftPersistence = new Promise<void>(resolve => { finishDraftPersistence = resolve })
    let finishTimelinePersistence!: () => void
    const timelinePersistence = new Promise<void>(resolve => { finishTimelinePersistence = resolve })
    const flushListener = (event: globalThis.Event) => {
      const detail = (event as CustomEvent<{ waitUntil(promise: Promise<unknown>): void }>).detail
      detail.waitUntil(draftPersistence)
    }
    const timelineListener = (event: globalThis.Event) => {
      const detail = (event as CustomEvent<{ waitUntil(promise: Promise<unknown>): void }>).detail
      detail.waitUntil(timelinePersistence)
    }
    window.addEventListener('agentsdock:flush-draft', flushListener)
    window.addEventListener('agentsdock:capture-timeline', timelineListener)

    const targetSnapshot = { ...snapshot('shared-chat', [eventFor('shared-chat', 20)]), session: { ...sessionFor('shared-chat'), title: 'Profile B chat' } }
    const switchProfile = vi.fn().mockResolvedValue(profileBootstrap(profileB, [profileA, profileB], 2, targetSnapshot.session))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { switch: switchProfile },
        timeline: { cached: vi.fn().mockResolvedValue(targetSnapshot), subscribe: vi.fn().mockResolvedValue(undefined) },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA, profileB],
      activeProfileId: profileA.id,
      profileGeneration: 1,
      switchingProfileId: null,
      selectedSessionId: 'shared-chat',
      sessions: [{ ...sessionFor('shared-chat'), title: 'Profile A chat' }],
      snapshots: { 'shared-chat': snapshot('shared-chat', [eventFor('shared-chat', 10)]) },
      drafts: { 'shared-chat': 'A-only draft' },
      uploadsBySession: { 'shared-chat': [{ id: 'a-file', filename: 'a.txt', content_type: 'text/plain' }] },
      uploadPathsBySession: { 'shared-chat': [{ path: '/tmp/a.txt', name: 'a.txt' }] }
    })

    try {
      const switching = useAppStore.getState().switchServer(profileB.id)
      await Promise.resolve()
      expect(switchProfile).not.toHaveBeenCalled()
      expect(useAppStore.getState().switchingProfileId).toBe(profileB.id)

      finishDraftPersistence()
      await Promise.resolve()
      expect(switchProfile).not.toHaveBeenCalled()
      finishTimelinePersistence()
      await switching

      const state = useAppStore.getState()
      expect(switchProfile).toHaveBeenCalledWith(profileB.id)
      expect(state.activeProfileId).toBe(profileB.id)
      expect(state.profileGeneration).toBe(2)
      expect(state.switchingProfileId).toBeNull()
      expect(state.sessions[0]?.title).toBe('Profile B chat')
      expect(state.snapshots['shared-chat'].events.map(item => item.seq)).toEqual([20])
      expect(state.drafts).toEqual({})
      expect(state.uploadsBySession).toEqual({})
      expect(state.uploadPathsBySession).toEqual({})
    } finally {
      window.removeEventListener('agentsdock:flush-draft', flushListener)
      window.removeEventListener('agentsdock:capture-timeline', timelineListener)
    }
  })

  it('lets the newest A to B to A intent win even when switch results resolve out of order', async () => {
    const profileA = profileFor('profile-a')
    const profileB = profileFor('profile-b')
    const resolvers = new Map<string, (payload: ProfileBootstrapPayload) => void>()
    const switchProfile = vi.fn((profileId: string) => new Promise<ProfileBootstrapPayload>(resolve => { resolvers.set(profileId, resolve) }))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { switch: switchProfile },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA, profileB],
      activeProfileId: profileA.id,
      profileGeneration: 1,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {},
      drafts: {},
      uploadsBySession: {},
      uploadPathsBySession: {}
    })

    const toB = useAppStore.getState().switchServer(profileB.id)
    await settleMicrotasks()
    const backToA = useAppStore.getState().switchServer(profileA.id)
    await settleMicrotasks()
    expect(switchProfile.mock.calls.map(([profileId]) => profileId)).toEqual([profileB.id, profileA.id])

    resolvers.get(profileA.id)?.(profileBootstrap(profileA, [profileA, profileB], 3))
    await backToA
    resolvers.get(profileB.id)?.(profileBootstrap(profileB, [profileA, profileB], 2))
    await toB

    expect(useAppStore.getState().activeProfileId).toBe(profileA.id)
    expect(useAppStore.getState().profileGeneration).toBe(3)
    expect(useAppStore.getState().switchingProfileId).toBeNull()
  })

  it('does not let an old profile timeline completion overwrite the same session ID after switching', async () => {
    const profileA = profileFor('profile-a')
    const profileB = profileFor('profile-b')
    let resolveProfileA!: (value: SessionSnapshot | null) => void
    const profileACache = new Promise<SessionSnapshot | null>(resolve => { resolveProfileA = resolve })
    const profileBSnapshot = { ...snapshot('same-id', [eventFor('same-id', 200)]), session: { ...sessionFor('same-id'), title: 'B same ID' } }
    const cached = vi.fn()
      .mockImplementationOnce(() => profileACache)
      .mockResolvedValueOnce(profileBSnapshot)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { switch: vi.fn().mockResolvedValue(profileBootstrap(profileB, [profileA, profileB], 11, profileBSnapshot.session)) },
        timeline: { cached, subscribe: vi.fn().mockResolvedValue(undefined) },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA, profileB],
      activeProfileId: profileA.id,
      profileGeneration: 10,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [sessionFor('same-id')],
      snapshots: {},
      drafts: { 'same-id': 'A draft' },
      uploadsBySession: {},
      uploadPathsBySession: {}
    })

    const oldSelection = useAppStore.getState().selectSession('same-id')
    await settleMicrotasks()
    await useAppStore.getState().switchServer(profileB.id)
    resolveProfileA(snapshot('same-id', [eventFor('same-id', 100)]))
    await oldSelection

    const state = useAppStore.getState()
    expect(cached).toHaveBeenCalledTimes(2)
    expect(state.activeProfileId).toBe(profileB.id)
    expect(state.snapshots['same-id'].session.title).toBe('B same ID')
    expect(state.snapshots['same-id'].events.map(item => item.seq)).toEqual([200])
    expect(state.drafts).toEqual({})
  })

  it('atomically adopts a canonical workspace without overwriting its preserved draft', async () => {
    const profileA = profileFor('profile-a')
    const fallbackB = profileFor('profile-b')
    const canonicalB = { ...fallbackB, serverIdentity: 'server-b' }
    const chat = { ...sessionFor('shared-chat'), title: 'Canonical chat' }
    const refreshB = deferred<ProfileBootstrapPayload>()
    const handlers = new Map<string, (payload: any) => void>()
    const bootstrapA = profileBootstrap(profileA, [profileA, fallbackB], 1)
    const fallbackPayload = profileBootstrap(fallbackB, [profileA, fallbackB], 2, chat)
    const canonicalPayload = profileBootstrap(canonicalB, [profileA, canonicalB], 2, chat)
    const getScoped = vi.fn().mockResolvedValue('canonical draft')
    const setScoped = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(bootstrapA),
        servers: {
          switch: vi.fn().mockResolvedValue(fallbackPayload),
          refresh: vi.fn((profileId: string) => profileId === profileA.id ? Promise.resolve(bootstrapA) : refreshB.promise)
        },
        timeline: {
          cached: vi.fn().mockResolvedValue(snapshot(chat.id, [])),
          subscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: {
          get: vi.fn().mockResolvedValue(''),
          set: vi.fn().mockResolvedValue(undefined),
          getScoped,
          setScoped
        },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false,
      profiles: [],
      activeProfileId: null,
      profileGeneration: 0,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {},
      drafts: {},
      error: null
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()
    await useAppStore.getState().switchServer(fallbackB.id)
    useAppStore.setState({ drafts: { [chat.id]: 'fallback draft typed during connection' } })

    handlers.get('server:profiles')?.({ activeProfileId: fallbackB.id, profiles: [profileA, canonicalB], profileGeneration: 2 })
    expect(useAppStore.getState().switchingProfileId).toBe(fallbackB.id)
    expect(await useAppStore.getState().switchServer(profileA.id)).toBe(false)
    expect(setScoped).not.toHaveBeenCalled()

    refreshB.resolve(canonicalPayload)
    await vi.waitFor(() => expect(useAppStore.getState().profiles.find(profile => profile.id === fallbackB.id)?.serverIdentity).toBe('server-b'))

    expect(useAppStore.getState().switchingProfileId).toBeNull()
    expect(useAppStore.getState().drafts[chat.id]).toBe('canonical draft')
    expect(getScoped).toHaveBeenCalledWith({ profileId: fallbackB.id, profileGeneration: 2, serverIdentity: 'server-b' }, `draft:${chat.id}`, null)
    expect(setScoped).toHaveBeenCalledWith(
      { profileId: fallbackB.id, profileGeneration: 2, serverIdentity: 'server-b' },
      'chatPaneLayout',
      { primary: chat.id, secondary: null, focusedPane: 'primary' }
    )
  })

  it('preserves a split layout and both composers while adopting a canonical server identity', async () => {
    const fallback = profileFor('profile-split')
    const canonical = { ...fallback, serverIdentity: 'server-split' }
    const chatA = sessionFor('chat-a')
    const chatB = sessionFor('chat-b')
    const fallbackPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(fallback, [fallback], 9),
      sessions: [chatA, chatB],
      selectedSessionId: chatB.id
    }
    const canonicalPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(canonical, [canonical], 9),
      sessions: [chatA, chatB],
      selectedSessionId: chatB.id
    }
    const adoption = deferred<ProfileBootstrapPayload>()
    const handlers = new Map<string, (payload: any) => void>()
    const fallbackLayout = { primary: chatA.id, secondary: chatB.id, focusedPane: 'secondary' as const }
    const setScoped = vi.fn().mockResolvedValue(undefined)
    const getScoped = vi.fn().mockImplementation((scope: { serverIdentity: string | null }, key: string, fallbackValue: unknown) => {
      if (scope.serverIdentity == null && key === 'chatPaneLayout') return Promise.resolve(fallbackLayout)
      return Promise.resolve(fallbackValue)
    })
    const refresh = vi.fn()
      .mockResolvedValueOnce(fallbackPayload)
      .mockReturnValueOnce(adoption.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        bootstrap: vi.fn().mockResolvedValue(fallbackPayload),
        servers: { refresh },
        timeline: {
          cached: vi.fn(async (sessionId: string) => snapshot(sessionId, [eventFor(sessionId, 1)])),
          subscribe: vi.fn().mockResolvedValue(undefined)
        },
        preferences: {
          get: vi.fn().mockImplementation((_key: string, fallbackValue: unknown) => Promise.resolve(fallbackValue)),
          set: vi.fn().mockResolvedValue(undefined),
          getScoped,
          setScoped
        },
        native: { log: vi.fn().mockResolvedValue(undefined), setBadge: vi.fn().mockResolvedValue(undefined) },
        events: { on: vi.fn((channel: string, handler: (payload: any) => void) => { handlers.set(channel, handler); return () => {} }) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: false, profiles: [], activeProfileId: null, profileGeneration: 0,
      switchingProfileId: null, sessions: [], chatPanes: { primary: null, secondary: null },
      focusedChatPane: 'primary', selectedSessionId: null, snapshots: {}, drafts: {}, chatReferencesBySession: {}
    })

    await useAppStore.getState().initialize()
    await settleMicrotasks()
    const referenceA: ChatReference = {
      session_id: chatB.id, action: 'instruction', display_title_snapshot: 'B', source_text_start: 0, source_text_end: 2
    }
    const referenceB: ChatReference = {
      session_id: chatA.id, action: 'instruction', display_title_snapshot: 'A', source_text_start: 0, source_text_end: 2
    }
    useAppStore.setState({
      drafts: { [chatA.id]: '@B finish A', [chatB.id]: '@A finish B' },
      chatReferencesBySession: { [chatA.id]: [referenceA], [chatB.id]: [referenceB] }
    })

    handlers.get('server:profiles')?.({
      activeProfileId: fallback.id,
      profiles: [canonical],
      profileGeneration: 9
    })
    adoption.resolve(canonicalPayload)
    await vi.waitFor(() => expect(useAppStore.getState().switchingProfileId).toBeNull())

    const state = useAppStore.getState()
    expect(state.chatPanes).toEqual({ primary: chatA.id, secondary: chatB.id })
    expect(state.focusedChatPane).toBe('secondary')
    expect(state.selectedSessionId).toBe(chatB.id)
    expect(state.drafts).toEqual({ [chatA.id]: '@B finish A', [chatB.id]: '@A finish B' })
    expect(state.chatReferencesBySession).toEqual({ [chatA.id]: [referenceA], [chatB.id]: [referenceB] })
    const canonicalScope = { profileId: fallback.id, profileGeneration: 9, serverIdentity: 'server-split' }
    expect(setScoped).toHaveBeenCalledWith(canonicalScope, 'chatPaneLayout', fallbackLayout)
    expect(setScoped).toHaveBeenCalledWith(canonicalScope, `draft:${chatA.id}`, '@B finish A')
    expect(setScoped).toHaveBeenCalledWith(canonicalScope, `draft:${chatB.id}`, '@A finish B')
    expect(setScoped).toHaveBeenCalledWith(canonicalScope, `draft-chat-references:${chatA.id}`, [referenceA])
    expect(setScoped).toHaveBeenCalledWith(canonicalScope, `draft-chat-references:${chatB.id}`, [referenceB])
  })

  it('sends managed restart with the exact canonical workspace scope and adopts only the returned generation', async () => {
    const profileA = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const currentChat = { ...sessionFor('chat-a'), title: 'Before restart' }
    const restartedChat = { ...currentChat, title: 'After restart' }
    const restartedPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(profileA, [profileA], 2, restartedChat),
      health: { ok: true, server_identity: 'server-a', server_instance_id: 'boot-new' }
    }
    const response = deferred<ProfileBootstrapPayload>()
    const restart = vi.fn(() => response.promise)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { restart, refresh: vi.fn().mockResolvedValue(restartedPayload) },
        timeline: { cached: vi.fn().mockResolvedValue(snapshot(currentChat.id, [])), subscribe: vi.fn().mockResolvedValue(undefined) },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA],
      activeProfileId: profileA.id,
      profileGeneration: 1,
      switchingProfileId: null,
      selectedSessionId: currentChat.id,
      sessions: [currentChat],
      snapshots: { [currentChat.id]: snapshot(currentChat.id, [eventFor(currentChat.id, 1)]) },
      drafts: { [currentChat.id]: 'preserve until confirmed' },
      error: null
    })

    const pending = useAppStore.getState().restartServer('boot-old')
    await settleMicrotasks()

    expect(restart).toHaveBeenCalledWith({
      profileId: profileA.id,
      profileGeneration: 1,
      serverIdentity: 'server-a'
    }, 'boot-old')
    expect(useAppStore.getState().switchingProfileId).toBe(profileA.id)
    expect(useAppStore.getState().sessions[0]?.title).toBe('Before restart')
    expect(useAppStore.getState().drafts[currentChat.id]).toBe('preserve until confirmed')

    response.resolve(restartedPayload)
    await expect(pending).resolves.toBe(true)
    expect(useAppStore.getState()).toEqual(expect.objectContaining({
      activeProfileId: profileA.id,
      profileGeneration: 2,
      switchingProfileId: null
    }))
    expect(useAppStore.getState().sessions[0]?.title).toBe('After restart')
  })

  it('forwards an explicitly confirmed force restart without changing its blocker revision', async () => {
    const profileA = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const restartedPayload: ProfileBootstrapPayload = {
      ...profileBootstrap(profileA, [profileA], 2),
      health: { ok: true, server_identity: 'server-a', server_instance_id: 'boot-new' }
    }
    const restart = vi.fn().mockResolvedValue(restartedPayload)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { restart, refresh: vi.fn().mockResolvedValue(restartedPayload) },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA],
      activeProfileId: profileA.id,
      profileGeneration: 1,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {},
      drafts: {},
      error: null
    })
    const confirmation = {
      force: true as const,
      forceConfirmed: true as const,
      expectedBlockerRevision: 'a'.repeat(64),
      expectedUpdateScheduleId: '1'.repeat(32)
    }

    await expect(useAppStore.getState().restartServer('boot-old', confirmation)).resolves.toBe(true)

    expect(restart).toHaveBeenCalledWith({
      profileId: profileA.id,
      profileGeneration: 1,
      serverIdentity: 'server-a'
    }, 'boot-old', confirmation)
  })

  it('keeps the current workspace intact when restart cannot be confirmed', async () => {
    const profileA = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const currentChat = sessionFor('chat-a')
    const restart = vi.fn().mockRejectedValue(new Error('The restart request was not confirmed.'))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { restart },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    const currentSnapshot = snapshot(currentChat.id, [eventFor(currentChat.id, 1)])
    useAppStore.setState({
      initialized: true,
      profiles: [profileA],
      activeProfileId: profileA.id,
      profileGeneration: 4,
      switchingProfileId: null,
      selectedSessionId: currentChat.id,
      sessions: [currentChat],
      snapshots: { [currentChat.id]: currentSnapshot },
      drafts: { [currentChat.id]: 'still here' },
      error: null
    })

    await expect(useAppStore.getState().restartServer('boot-old')).rejects.toThrow('not confirmed')

    const state = useAppStore.getState()
    expect(state.profileGeneration).toBe(4)
    expect(state.switchingProfileId).toBeNull()
    expect(state.snapshots[currentChat.id]).toBe(currentSnapshot)
    expect(state.drafts[currentChat.id]).toBe('still here')
    expect(state.error).toContain('not confirmed')
  })

  it('ignores a late restart bootstrap after a newer profile-switch intent wins', async () => {
    const profileA = { ...profileFor('profile-a'), serverIdentity: 'server-a' }
    const profileB = { ...profileFor('profile-b'), serverIdentity: 'server-b' }
    const restartResponse = deferred<ProfileBootstrapPayload>()
    const restart = vi.fn(() => restartResponse.promise)
    const switchProfile = vi.fn().mockResolvedValue(profileBootstrap(profileB, [profileA, profileB], 3))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { restart, switch: switchProfile },
        native: { setBadge: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      initialized: true,
      profiles: [profileA, profileB],
      activeProfileId: profileA.id,
      profileGeneration: 1,
      switchingProfileId: null,
      selectedSessionId: null,
      sessions: [],
      snapshots: {},
      drafts: {},
      error: null
    })

    const restarting = useAppStore.getState().restartServer('boot-old')
    await settleMicrotasks()
    const switching = useAppStore.getState().switchServer(profileB.id)
    await expect(switching).resolves.toBe(true)
    restartResponse.resolve(profileBootstrap(profileA, [profileA, profileB], 2))
    await expect(restarting).resolves.toBe(false)

    expect(useAppStore.getState()).toEqual(expect.objectContaining({
      activeProfileId: profileB.id,
      profileGeneration: 3,
      switchingProfileId: null
    }))
  })
})

interface StartupCleanupHarnessOverrides {
  sessionsList?: () => Promise<Session[]>
  preferenceValue?: (key: string, fallback: unknown) => unknown
  timelineIndex?: (sessionId: string) => Promise<{
    session_id: string
    landmarks: []
    latest_seq: number
    event_count: number
  }>
  queuedTurns?: (sessionId: string) => Promise<QueuedTurn[]>
  fileTotal?: (sessionId: string) => number
  terminalExists?: (sessionId: string) => boolean
}

function untouchedStartupChat(id: string, patch: Partial<Session> = {}): Session {
  return {
    id,
    title: 'New chat',
    folder: 'General',
    cwd: '/work/project',
    backend: 'codex',
    backend_locked: false,
    model: 'gpt-5.6',
    effort: 'medium',
    created_at: '2026-09-08T12:00:00Z',
    latest_event_seq: 1,
    latest_event_type: 'session_created',
    latest_agent_event_seq: 0,
    ...patch
  }
}

function startupCleanupMarker(session: Session): { version: 1; fingerprint: string } {
  return {
    version: 1,
    fingerprint: JSON.stringify({
      createdAt: session.created_at ?? null,
      title: session.title,
      folder: session.folder?.trim() || 'General',
      cwd: session.cwd?.trim() || '',
      backend: session.backend,
      model: session.model?.trim() || null,
      effort: session.effort?.trim() || null,
      systemPrompt: session.system_prompt ?? null,
      providerJobsAccess: session.provider_jobs_access ?? null
    })
  }
}

function startupCleanupBootstrap(
  profile: PublicServerProfile,
  sessions: Session[]
): BootstrapPayload {
  return {
    settings: {
      serverUrl: profile.serverUrl,
      hasAccessToken: profile.hasAccessToken,
      serverSetupComplete: profile.serverSetupComplete
    },
    health: null,
    sessions,
    jobs: [],
    runtimeCatalog: null,
    selectedSessionId: sessions[0]?.id ?? null,
    folderOrder: [],
    collapsedFolders: [],
    archivedCollapsed: false,
    activeProfileId: profile.id,
    profiles: [profile],
    profileGeneration: 7
  }
}

function installStartupCleanupHarness(
  profile: PublicServerProfile,
  bootstrapSessions: Session[],
  overrides: StartupCleanupHarnessOverrides = {}
) {
  let currentSessions = bootstrapSessions
  const bootstrapPayload = startupCleanupBootstrap(profile, bootstrapSessions)
  const sessionsList = vi.fn(async () => {
    const sessions = overrides.sessionsList
      ? await overrides.sessionsList()
      : currentSessions
    currentSessions = sessions
    return sessions
  })
  const remove = vi.fn(async (sessionId: string) => {
    currentSessions = currentSessions.filter(session => session.id !== sessionId)
    return true
  })
  const getScoped = vi.fn(async (_scope: unknown, key: string, fallback: unknown) => {
    if (key.startsWith('directChatPlaceholder:v1:')) {
      const sessionId = key.slice('directChatPlaceholder:v1:'.length)
      const session = bootstrapSessions.find(candidate => candidate.id === sessionId)
      return session ? startupCleanupMarker(session) : fallback
    }
    return overrides.preferenceValue ? overrides.preferenceValue(key, fallback) : fallback
  })
  const setScoped = vi.fn().mockResolvedValue(undefined)
  const timelineIndex = vi.fn((sessionId: string) => overrides.timelineIndex
    ? overrides.timelineIndex(sessionId)
    : Promise.resolve({ session_id: sessionId, landmarks: [] as [], latest_seq: 1, event_count: 1 }))
  const queuedTurns = vi.fn((sessionId: string) => overrides.queuedTurns
    ? overrides.queuedTurns(sessionId)
    : Promise.resolve([] as QueuedTurn[]))
  const filesList = vi.fn(async (sessionId: string) => ({
    files: [],
    total: overrides.fileTotal?.(sessionId) ?? 0,
    offset: 0,
    limit: 1,
    has_more: false
  }))
  const terminalWindows = vi.fn(async (_profileId: string, _profileGeneration: number, sessionId: string) => ({
    session_id: sessionId,
    name: '',
    exists: overrides.terminalExists?.(sessionId) ?? false,
    windows: []
  }))
  const jobsList = vi.fn().mockResolvedValue([])
  const portsList = vi.fn().mockResolvedValue([])
  const log = vi.fn().mockResolvedValue(undefined)
  const cachedSnapshot = (sessionId: string): SessionSnapshot => ({
    session: currentSessions.find(session => session.id === sessionId) ?? sessionFor(sessionId),
    events: [eventFor(sessionId, 1, { type: 'session_created' })],
    queuedTurns: [],
    files: [],
    hasMoreEvents: false,
    filesTotal: 0,
    cachedAt: 0,
    historyVerified: true
  })

  Object.defineProperty(window, 'agentsDock', {
    configurable: true,
    value: {
      bootstrap: vi.fn().mockResolvedValue(bootstrapPayload),
      sessions: { list: sessionsList, remove },
      jobs: { list: jobsList },
      ports: { list: portsList },
      preferences: {
        getScoped,
        setScoped,
        get: vi.fn(async (_key: string, fallback: unknown) => fallback),
        set: vi.fn().mockResolvedValue(undefined)
      },
      timeline: {
        index: timelineIndex,
        cached: vi.fn(async (sessionId: string) => cachedSnapshot(sessionId)),
        open: vi.fn(async (sessionId: string) => cachedSnapshot(sessionId)),
        subscribe: vi.fn().mockResolvedValue(undefined),
        unsubscribe: vi.fn().mockResolvedValue(undefined)
      },
      queue: { list: queuedTurns },
      files: { list: filesList },
      terminal: { windows: terminalWindows },
      servers: {
        refresh: vi.fn(async () => startupCleanupBootstrap(profile, currentSessions))
      },
      native: {
        analyticsDisabled: true,
        log,
        setBadge: vi.fn().mockResolvedValue(undefined)
      },
      events: { on: vi.fn().mockReturnValue(() => {}) }
    } as unknown as AgentsDockAPI
  })

  return { remove, setScoped, sessionsList, timelineIndex, log }
}

function sessionFor(id: string): Session { return { id, title: id, backend: 'codex' } }
function emergencySessionFor(id: string, patch: Partial<Session> = {}): Session {
  return {
    ...sessionFor(id),
    ...patch,
    emergency_alert: {
      id: `emergency-${id}`,
      status: 'active',
      severity: 'critical',
      message: `Immediate attention is required for ${id}.`,
      raised_at: '2026-08-25T12:00:00Z'
    },
    unacknowledged_emergency_count: 1
  }
}
function eventFor(sessionId: string, seq: number, patch: Partial<Event> = {}): Event { return { id: `${sessionId}-${seq}`, session_id: sessionId, seq, type: 'assistant_text', ts: '2026-07-09T10:00:00Z', text: String(seq), ...patch } }
function snapshot(id: string, events: Event[], hasMoreEvents = false): SessionSnapshot {
  return { session: sessionFor(id), events, queuedTurns: [], files: [], hasMoreEvents, filesTotal: 0, cachedAt: 0 }
}
function falseEmptySnapshot(id: string, latestAgentSequence: number): SessionSnapshot {
  return {
    ...snapshot(id, []),
    session: { ...sessionFor(id), latest_agent_event_seq: latestAgentSequence },
    historyVerified: false
  }
}

function profileFor(id: string): PublicServerProfile {
  return {
    id,
    name: id,
    serverUrl: `http://${id}.test`,
    hasAccessToken: false,
    serverSetupComplete: true,
    connectionState: 'offline',
    cachedUnreadCount: 0
  }
}

function profileBootstrap(
  active: PublicServerProfile,
  profiles: PublicServerProfile[],
  profileGeneration: number,
  activeSession?: Session
): ProfileBootstrapPayload {
  return {
    settings: { serverUrl: active.serverUrl, hasAccessToken: active.hasAccessToken, serverSetupComplete: active.serverSetupComplete },
    health: null,
    sessions: activeSession ? [activeSession] : [],
    jobs: [],
    runtimeCatalog: null,
    selectedSessionId: activeSession?.id ?? null,
    folderOrder: [],
    collapsedFolders: [],
    archivedCollapsed: false,
    activeProfileId: active.id,
    profiles,
    profileGeneration
  }
}

async function settleMicrotasks(): Promise<void> {
  await Promise.resolve()
  await Promise.resolve()
}

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise
    reject = rejectPromise
  })
  return { promise, resolve, reject }
}
