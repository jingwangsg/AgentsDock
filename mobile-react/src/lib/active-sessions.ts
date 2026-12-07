import type { Health, Session } from '../types'

export function healthActiveSessions(health: Health): Set<string> {
  return new Set([...(health.active_sessions ?? []), ...(health.active ?? [])].map(String))
}

/**
 * A health request can start before a live turn event and finish after it. In
 * that case, retaining the newer local state avoids briefly hiding a running
 * chat until the next health poll.
 */
export function reconcileHealthActiveSessions(
  health: Health,
  current: Set<string>,
  requestRevision: number,
  currentRevision: number,
): Set<string> {
  return requestRevision === currentRevision ? healthActiveSessions(health) : current
}

export interface PushedSummaryTransition {
  /** Authoritative active-set update: `true` adds, `false` removes, `null` preserves current state. */
  active: boolean | null
  /** True only when this summary represents an actual turn end rather than a stale previous turn's finish. */
  terminal: boolean
}

function isTerminalTurnEventType(type: string | null | undefined): boolean {
  return type === 'turn_finished' || type === 'turn_stopped'
}

/**
 * Classifies a pushed `session_summary` row for `activeSessionIds` and turn-end notifications.
 *
 * Non-agent-visible events (`turn_started`, `process_started`, `tool_started`, `tool_finished`,
 * `reasoning_summary`, `turn_queued`, ...) advance `latest_event_type`/`latest_event_seq` while
 * `latest_agent_event_type` still names the *previous* turn's `turn_finished`/`turn_stopped`.
 * Treating that stale `latest_agent_event_type` as terminal drops a running chat out of
 * `activeSessionIds` whenever a metadata mutation (such as `markRead`) pushes a summary mid-turn.
 */
export function classifyPushedSessionSummary(
  incoming: Pick<Session, 'running' | 'latest_event_seq' | 'latest_event_type' | 'latest_agent_event_type'>,
  before?: Pick<Session, 'latest_event_seq'>,
): PushedSummaryTransition {
  const incomingSeq = incoming.latest_event_seq ?? 0
  const beforeSeq = before?.latest_event_seq ?? 0
  // load-bearing: a delayed metadata summary from before a newer live event must not flip active state.
  if (before !== undefined && incomingSeq > 0 && beforeSeq > 0 && incomingSeq < beforeSeq) {
    return { active: null, terminal: false }
  }

  if (incoming.running === true) {
    return { active: true, terminal: false }
  }
  if (incoming.running === false) {
    return {
      active: false,
      terminal: isTerminalTurnEventType(incoming.latest_agent_event_type),
    }
  }

  // Legacy servers omit `running` on session summaries.
  if (incoming.latest_event_type === 'turn_started') {
    return { active: true, terminal: false }
  }
  const latestType = incoming.latest_event_type ?? incoming.latest_agent_event_type
  if (isTerminalTurnEventType(latestType) && isTerminalTurnEventType(incoming.latest_agent_event_type)) {
    return { active: false, terminal: true }
  }
  return { active: null, terminal: false }
}
