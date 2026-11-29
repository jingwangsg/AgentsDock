// Subagent selection shared by the mobile live activity bar and historical
// turn traces. Keeps Send-now-interrupted subagents visible while the steered
// turn runs, deduplicates them once resumed, and attaches finished turns'
// subagents to their trace rows (matching Desktop's per-turn SubagentRows).
import { isSubagentActive, subagentsFromEvents, type SubagentActivity } from './subagents'
import type { Event } from '../types'

type SubagentBackend = 'claude' | 'codex' | 'cursor'

export const EMPTY_SUBAGENTS: SubagentActivity[] = []

interface ParsedSessionSubagents {
  backend: SubagentBackend | undefined
  latestRunId: string | null
  all: SubagentActivity[]
  byRun: Map<string, SubagentActivity[]>
  toolIdsByAgentKey: Map<string, Set<string>>
  requestedResume: Map<string, string>
}

const sessionCache = new WeakMap<readonly Event[], WeakMap<Record<string, Event>, ParsedSessionSubagents>>()

function subagentOwnerBackend(backend?: string | null): SubagentBackend | undefined {
  return backend === 'claude' || backend === 'codex' || backend === 'cursor' ? backend : undefined
}

function bySpawnOrder(left: SubagentActivity, right: SubagentActivity): number {
  return Date.parse(left.startedAt || '0') - Date.parse(right.startedAt || '0')
}

function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : {}
}

function cleanText(value: unknown): string {
  return typeof value === 'string' ? value.trim() : ''
}

export function latestRunIdFromEvents(events: readonly Event[]): string | null {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    if (events[index].type === 'turn_started') {
      const runId = cleanText(events[index].run_id)
      if (runId) return runId
    }
  }
  return null
}

/**
 * Returns `[runId, ...interruptedPredecessors]` ordered newest-to-oldest by
 * walking `turn_started.steer_interrupted_run_id` backwards from `runId`.
 */
export function steeredInterruptedRunChain(events: readonly Event[], runId: string): string[] {
  const interruptedByRun = new Map<string, string>()
  for (const event of events) {
    if (event.type !== 'turn_started') continue
    const startedRunId = cleanText(event.run_id)
    const interruptedRunId = cleanText(event.steer_interrupted_run_id)
    if (startedRunId && interruptedRunId) interruptedByRun.set(startedRunId, interruptedRunId)
  }
  const chain: string[] = [runId]
  const seen = new Set<string>([runId])
  let current = runId
  while (true) {
    const previous = interruptedByRun.get(current)
    if (!previous || seen.has(previous)) break
    seen.add(previous)
    chain.push(previous)
    current = previous
  }
  return chain
}

function cursorRequestedResumeRefs(events: readonly Event[]): Map<string, string> {
  const refs = new Map<string, string>()
  for (const event of events) {
    if (event.type !== 'tool_started') continue
    if (String(event.tool?.name || '').toLowerCase() !== 'task') continue
    const runId = cleanText(event.run_id)
    const toolId = cleanText(event.tool?.id) || cleanText(event.tool_id)
    const input = asRecord(event.tool?.input)
    const resume = cleanText(input.resume)
    if (runId && toolId && resume) refs.set(`${runId}:${toolId}`, resume)
  }
  return refs
}

function parsedSessionSubagents(
  events: readonly Event[],
  subagentStates: Record<string, Event>,
  backend?: string | null,
): ParsedSessionSubagents {
  const owner = subagentOwnerBackend(backend)
  let byStates = sessionCache.get(events)
  const cached = byStates?.get(subagentStates)
  if (cached && cached.backend === owner) return cached

  const stateValues = Object.values(subagentStates)
  const all = subagentsFromEvents(stateValues.length ? [...events, ...stateValues] : events, owner)
  const byRun = new Map<string, SubagentActivity[]>()
  const agentKeyByRunAndId = new Map<string, string>()
  for (const agent of all) {
    const bucket = byRun.get(agent.runId)
    if (bucket) bucket.push(agent)
    else byRun.set(agent.runId, [agent])
    if (agent.runId && agent.id) agentKeyByRunAndId.set(`${agent.runId}:${agent.id}`, agent.key)
  }
  for (const bucket of byRun.values()) bucket.sort(bySpawnOrder)

  const toolIdsByAgentKey = new Map<string, Set<string>>()
  for (const stateEvent of stateValues) {
    const runId = cleanText(stateEvent.run_id)
    const subagentId = cleanText(stateEvent.subagent_id)
    const toolId = cleanText(stateEvent.subagent_tool_id)
    if (!runId || !subagentId || !toolId) continue
    const agentKey = agentKeyByRunAndId.get(`${runId}:${subagentId}`)
    if (!agentKey) continue
    let set = toolIdsByAgentKey.get(agentKey)
    if (!set) {
      set = new Set<string>()
      toolIdsByAgentKey.set(agentKey, set)
    }
    set.add(toolId)
  }

  const parsed: ParsedSessionSubagents = {
    backend: owner,
    latestRunId: latestRunIdFromEvents(events),
    all,
    byRun,
    toolIdsByAgentKey,
    requestedResume: cursorRequestedResumeRefs(events),
  }
  if (!byStates) {
    byStates = new WeakMap()
    sessionCache.set(events, byStates)
  }
  byStates.set(subagentStates, parsed)
  return parsed
}

/**
 * Subagents owned by `RunActivityBar`:
 * - The latest turn's children, plus any earlier turn's child still running
 *   (e.g. a Claude background agent or Codex collaborator).
 * - While a Send-now turn is live (`active`), also carries forward `stopped`
 *   subagents from its interrupted predecessor run(s) until each is resumed by
 *   a newer run in the chain, so interrupted subagents never vanish mid-steer.
 */
export function activeRunSubagents(
  events: readonly Event[],
  subagentStates: Record<string, Event>,
  backend: string | undefined,
  active: boolean,
): SubagentActivity[] {
  const parsed = parsedSessionSubagents(events, subagentStates, backend)
  const latestRunId = parsed.latestRunId
  if (!latestRunId) return EMPTY_SUBAGENTS

  const chain = active ? steeredInterruptedRunChain(events, latestRunId) : [latestRunId]
  if (chain.length === 1) {
    const ownOrLive = parsed.all.filter(agent => agent.runId === latestRunId || isSubagentActive(agent))
    return ownOrLive.length ? ownOrLive.sort(bySpawnOrder) : EMPTY_SUBAGENTS
  }

  const selected: SubagentActivity[] = []
  const seenKeys = new Set<string>()
  const supersededKeys = new Set<string>()
  const supersededRefs = new Set<string>()

  const recordSuperseded = (agent: SubagentActivity): void => {
    if (agent.providerRef) supersededRefs.add(agent.providerRef)
    const requested = parsed.requestedResume.get(`${agent.runId}:${agent.id}`)
    if (requested) supersededRefs.add(requested)
    const resumedFromKey = (agent as SubagentActivity & { resumedFromKey?: string }).resumedFromKey
    if (resumedFromKey) supersededKeys.add(resumedFromKey)
  }

  for (const agent of parsed.all) {
    if (agent.runId === latestRunId || isSubagentActive(agent)) {
      selected.push(agent)
      seenKeys.add(agent.key)
      recordSuperseded(agent)
    }
  }

  for (let index = 1; index < chain.length; index += 1) {
    const candidates = parsed.byRun.get(chain[index]) ?? EMPTY_SUBAGENTS
    const levelSupersedes: SubagentActivity[] = []
    for (const agent of candidates) {
      if (seenKeys.has(agent.key)) {
        levelSupersedes.push(agent)
        continue
      }
      if (agent.status !== 'stopped') continue
      const requested = parsed.requestedResume.get(`${agent.runId}:${agent.id}`)
      const superseded = (
        supersededKeys.has(agent.key)
        || Boolean(agent.providerRef && supersededRefs.has(agent.providerRef))
        || supersededRefs.has(agent.id)
        || Boolean(requested && supersededRefs.has(requested))
      )
      if (!superseded) {
        selected.push(agent)
        seenKeys.add(agent.key)
      }
      levelSupersedes.push(agent)
    }
    for (const agent of levelSupersedes) recordSuperseded(agent)
  }

  return selected.length ? selected.sort(bySpawnOrder) : EMPTY_SUBAGENTS
}

/**
 * Subagents for a historical timeline trace row. Returns `EMPTY_SUBAGENTS` for
 * the latest turn (which `RunActivityBar` owns) and for synthetic `:stop` rows,
 * so rows never duplicate while every earlier turn keeps its subagent summary
 * visible in the timeline (matching Desktop).
 */
export function historicalRunSubagents(
  events: readonly Event[],
  subagentStates: Record<string, Event>,
  backend: string | undefined,
  runId: string | null,
  rowKey: string,
  rowEvents: readonly Event[],
): SubagentActivity[] {
  if (!runId || rowKey.endsWith(':stop')) return EMPTY_SUBAGENTS
  const parsed = parsedSessionSubagents(events, subagentStates, backend)
  if (!parsed.latestRunId || runId === parsed.latestRunId) return EMPTY_SUBAGENTS
  const runAgents = parsed.byRun.get(runId) ?? EMPTY_SUBAGENTS
  if (!runAgents.length) return EMPTY_SUBAGENTS
  if (!rowKey.includes(':trace:')) return runAgents

  const toolIds = new Set<string>()
  const taskIds = new Set<string>()
  for (const event of rowEvents) {
    const toolId = cleanText(event.tool?.id) || cleanText(event.tool_id)
    if (toolId) toolIds.add(toolId)
    if (event.type === 'raw_event' && event.backend === 'claude' && event.raw) {
      try {
        const raw = asRecord(JSON.parse(event.raw))
        const taskId = cleanText(raw.task_id)
        const rawToolId = cleanText(raw.tool_use_id)
        if (taskId) taskIds.add(taskId)
        if (rawToolId) toolIds.add(rawToolId)
      } catch {
        // Ignore non-JSON raw payloads.
      }
    }
  }
  if (!toolIds.size && !taskIds.size) return EMPTY_SUBAGENTS
  const matched = runAgents.filter(agent => {
    if (toolIds.has(agent.id) || taskIds.has(agent.id)) return true
    const mappedTools = parsed.toolIdsByAgentKey.get(agent.key)
    if (!mappedTools) return false
    for (const toolId of mappedTools) {
      if (toolIds.has(toolId)) return true
    }
    return false
  })
  return matched.length ? matched : EMPTY_SUBAGENTS
}
