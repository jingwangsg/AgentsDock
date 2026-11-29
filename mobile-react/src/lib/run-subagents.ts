// Subagent selection shared by the mobile live activity bar and historical
// turn traces.
//
// Placement and ownership contract (unified with main's continuation badges):
// - `RunActivityBar` owns the latest turn's subagents plus every still-active
//   subagent from any earlier turn (e.g. a Claude background agent or Codex
//   collaborator). While a Cursor Send-now turn is live, `RunActivityBar` also
//   carries forward stopped subagents from the interrupted Cursor turn chain
//   until each is resumed (or superseded by a newer run in the chain).
// - Historical `TraceRowView`s own terminal (non-active) subagents of earlier
//   turns scoped to their slice's `(afterSeq, throughSeq]` range, keeping
//   stopped rows inline with `main`'s `Resumed · <status>` badges once resumed,
//   and only when the run's subagent set is known to be complete (never showing
//   a partial count from a 64-item truncated snapshot or a sampled compact page).
import { isSubagentActive, subagentsFromEvents, type SubagentActivity } from './subagents'
import type { Event } from '../types'

type SubagentBackend = 'claude' | 'codex' | 'cursor'
type CacheBackendKey = SubagentBackend | 'none'

export const EMPTY_SUBAGENTS: SubagentActivity[] = []

export interface SubagentSnapshotMeta {
  /** True when `/subagents` returned all retained subagents (`count <= subagents.length`). */
  complete: boolean
  /**
   * When truncated by the server's 64-item cap, the lowest `seq` among returned
   * terminal records (`Infinity` if none survived). Only runs whose
   * `turn_started.seq` is strictly greater than this floor are complete.
   */
  truncatedFloorSeq: number | null
}

export interface HistoricalRunSubagentOptions {
  afterSeq?: number
  throughSeq?: number
  snapshotMeta?: SubagentSnapshotMeta
  semanticPaging?: boolean | null
}

interface ParsedSessionSubagents {
  backend: SubagentBackend | undefined
  latestRunId: string | null
  all: SubagentActivity[]
  byRun: Map<string, SubagentActivity[]>
  runStartSeqByRun: Map<string, number>
  requestedResume: Map<string, string>
}

const ACTIVE_STATE_STATUSES = new Set(['starting', 'pending', 'pendinginit', 'queued', 'running'])

// Keyed by `(events, subagentStates, ownerBackend)` so alternating calls with
// `session.backend` and `row.backend` never evict each other on the same array.
const sessionCache = new WeakMap<
  readonly Event[],
  WeakMap<Record<string, Event>, Map<CacheBackendKey, ParsedSessionSubagents>>
>()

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

export function subagentSnapshotMeta(
  snapshot: { count?: number; subagents: readonly Event[] },
): SubagentSnapshotMeta {
  const truncated = typeof snapshot.count === 'number' && snapshot.count > snapshot.subagents.length
  if (!truncated) return { complete: true, truncatedFloorSeq: null }
  const terminalSeqs: number[] = []
  for (const stateEvent of snapshot.subagents) {
    const status = String(stateEvent.subagent_status || '').toLowerCase()
    if (ACTIVE_STATE_STATUSES.has(status)) continue
    if (typeof stateEvent.seq === 'number' && Number.isFinite(stateEvent.seq)) {
      terminalSeqs.push(stateEvent.seq)
    }
  }
  return {
    complete: false,
    truncatedFloorSeq: terminalSeqs.length ? Math.min(...terminalSeqs) : Number.POSITIVE_INFINITY,
  }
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
  const cacheKey: CacheBackendKey = owner ?? 'none'
  let byStates = sessionCache.get(events)
  let byBackend = byStates?.get(subagentStates)
  const cached = byBackend?.get(cacheKey)
  if (cached) return cached

  const stateValues = Object.values(subagentStates)
  const all = subagentsFromEvents(stateValues.length ? [...events, ...stateValues] : events, owner)
  const byRun = new Map<string, SubagentActivity[]>()
  for (const agent of all) {
    const bucket = byRun.get(agent.runId)
    if (bucket) bucket.push(agent)
    else byRun.set(agent.runId, [agent])
  }
  for (const bucket of byRun.values()) bucket.sort(bySpawnOrder)

  const runStartSeqByRun = new Map<string, number>()
  for (const event of events) {
    if (event.type !== 'turn_started') continue
    const runId = cleanText(event.run_id)
    if (runId && Number.isFinite(event.seq) && !runStartSeqByRun.has(runId)) {
      runStartSeqByRun.set(runId, event.seq)
    }
  }

  const parsed: ParsedSessionSubagents = {
    backend: owner,
    latestRunId: latestRunIdFromEvents(events),
    all,
    byRun,
    runStartSeqByRun,
    requestedResume: cursorRequestedResumeRefs(events),
  }
  if (!byStates) {
    byStates = new WeakMap()
    sessionCache.set(events, byStates)
  }
  if (!byBackend) {
    byBackend = new Map()
    byStates.set(subagentStates, byBackend)
  }
  byBackend.set(cacheKey, parsed)
  return parsed
}

/**
 * Subagents owned by `RunActivityBar`:
 * - The latest turn's children, plus any earlier turn's child still running
 *   (e.g. a Claude background agent or Codex collaborator).
 * - For Cursor chats only, while a Send-now turn is live (`active`), carries
 *   forward `stopped` subagents from its interrupted predecessor run(s) until
 *   each is resumed or superseded by a newer run in the chain.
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

  // Claude and Codex subagents survive native steers; carry-forward is Cursor-only.
  const chain = active && parsed.backend === 'cursor'
    ? steeredInterruptedRunChain(events, latestRunId)
    : [latestRunId]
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
    if (agent.resumedFromKey) supersededKeys.add(agent.resumedFromKey)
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
      // Every subagent at this level (including completed/failed resumes)
      // supersedes its predecessor in older runs so a completed resume in run B
      // never lets run A's stopped predecessor reappear during run C.
      levelSupersedes.push(agent)
      if (seenKeys.has(agent.key)) continue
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
    }
    for (const agent of levelSupersedes) recordSuperseded(agent)
  }

  return selected.length ? selected.sort(bySpawnOrder) : EMPTY_SUBAGENTS
}

/**
 * Terminal subagents for a historical timeline trace slice.
 * - Returns `EMPTY_SUBAGENTS` for the latest turn (owned by `RunActivityBar`).
 * - Excludes active subagents (owned exclusively by `RunActivityBar`, one place
 *   per subagent at a time, and no timer on historical trace rows).
 * - Scopes to `(afterSeq, throughSeq]` so multi-slice native-steered turns only
 *   show subagents spawned in that slice (matching Desktop's `subagentsForRun`).
 * - Enforces completeness so a truncated 64-item `/subagents` snapshot or a
 *   sampled compact page never renders a partial count.
 */
export function historicalRunSubagents(
  events: readonly Event[],
  subagentStates: Record<string, Event>,
  backend: string | undefined,
  runId: string | null,
  options: HistoricalRunSubagentOptions = {},
): SubagentActivity[] {
  if (!runId) return EMPTY_SUBAGENTS
  const parsed = parsedSessionSubagents(events, subagentStates, backend)
  if (!parsed.latestRunId || runId === parsed.latestRunId) return EMPTY_SUBAGENTS

  const runStartSeq = parsed.runStartSeqByRun.get(runId)
  const meta = options.snapshotMeta
  const complete = meta
    ? (meta.complete || (runStartSeq != null && meta.truncatedFloorSeq != null && runStartSeq > meta.truncatedFloorSeq))
    : (!options.semanticPaging && runStartSeq != null)
  if (!complete) return EMPTY_SUBAGENTS

  const runAgents = parsed.byRun.get(runId) ?? EMPTY_SUBAGENTS
  if (!runAgents.length) return EMPTY_SUBAGENTS

  const after = options.afterSeq ?? -1
  const through = options.throughSeq ?? Number.POSITIVE_INFINITY
  const matched = runAgents.filter(agent => {
    if (isSubagentActive(agent)) return false
    const seq = agent.seq ?? 0
    return seq > after && seq <= through
  })
  return matched.length ? matched : EMPTY_SUBAGENTS
}

/**
 * Structural equality for selector stabilization: when live events append to a
 * newer turn, earlier finished trace rows keep their previous array reference
 * and avoid re-rendering.
 */
export function sameSubagentList(
  left: readonly SubagentActivity[],
  right: readonly SubagentActivity[],
): boolean {
  if (left === right) return true
  if (left.length !== right.length) return false
  for (let index = 0; index < left.length; index += 1) {
    const a = left[index]
    const b = right[index]
    if (a === b) continue
    if (
      a.key !== b.key
      || a.id !== b.id
      || a.runId !== b.runId
      || a.seq !== b.seq
      || a.backend !== b.backend
      || a.name !== b.name
      || a.title !== b.title
      || a.nickname !== b.nickname
      || a.path !== b.path
      || a.task !== b.task
      || a.kind !== b.kind
      || a.status !== b.status
      || a.startedAt !== b.startedAt
      || a.updatedAt !== b.updatedAt
      || a.latestActivity !== b.latestActivity
      || a.summary !== b.summary
      || a.providerRef !== b.providerRef
      || a.resumed !== b.resumed
      || a.resumedFromKey !== b.resumedFromKey
      || a.resumedByKey !== b.resumedByKey
      || a.resumedByStatus !== b.resumedByStatus
      || a.continuationIndex !== b.continuationIndex
      || a.continuationTotal !== b.continuationTotal
      || a.serverRunIndex !== b.serverRunIndex
      || a.log.length !== b.log.length
    ) return false
    for (let logIndex = 0; logIndex < a.log.length; logIndex += 1) {
      if (a.log[logIndex].ts !== b.log[logIndex].ts || a.log[logIndex].text !== b.log[logIndex].text) {
        return false
      }
    }
  }
  return true
}
