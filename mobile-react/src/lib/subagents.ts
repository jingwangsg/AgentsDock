// Port of the desktop parser (electron/src/renderer/src/lib/subagents.ts) with
// plain English strings. Keep the two in step when the event contract changes.
import type { Event, JsonValue } from '../types'

export type SubagentStatus = 'starting' | 'running' | 'completed' | 'failed' | 'stopped' | 'killed' | 'tracking_lost'
export type SubagentBackend = 'claude' | 'codex' | 'cursor' | 'gemini'

export interface SubagentLogEntry {
  ts: string
  text: string
}

export interface SubagentActivity {
  key: string
  id: string
  runId: string
  seq?: number
  backend: SubagentBackend
  name: string
  title?: string | null
  nickname?: string
  path?: string
  task?: string
  kind?: string
  status: SubagentStatus
  startedAt: string
  updatedAt: string
  latestActivity?: string
  summary?: string
  providerRef?: string
  /** Launched with run_in_background, or seen as a CLI task: the Agent tool's return is a launch receipt, not completion. */
  background?: boolean
  resumedFromKey?: string
  resumedFromRunId?: string
  resumedByKey?: string
  resumedByRunId?: string
  resumedByStatus?: SubagentStatus
  serverRunIndex?: number
  resumed?: boolean
  continuationIndex?: number
  continuationTotal?: number
  log: SubagentLogEntry[]
}

const ACTIVE_STATUSES = new Set<SubagentStatus>(['starting', 'running'])
const CODEX_COORDINATION_OPERATIONS = new Set([
  'wait',
  'waitagent',
  'listagents',
  'sendinput',
  'sendmessage',
  'followuptask',
  'interruptagent',
  'resumeagent',
  'closeagent',
])
const LOG_LIMIT = 80
const DEFAULT_NAMES: Record<SubagentBackend, string> = {
  claude: 'Claude subagent',
  codex: 'Codex subagent',
  cursor: 'Cursor subagent',
  gemini: 'Antigravity subagent',
}
// The server's output for a Cursor or Antigravity tool call that was open when its turn was stopped.
const CURSOR_TOOL_STOPPED_OUTPUT = 'Cursor tool stopped before completion.'
const GEMINI_TOOL_STOPPED_OUTPUT = 'Antigravity CLI stopped before reporting the tool result.'

export function subagentsFromEvents(events: readonly Event[], ownerBackend?: SubagentBackend): SubagentActivity[] {
  const agents = new Map<string, SubagentActivity>()
  const taskKeys = new Map<string, string>()
  const toolKeys = new Map<string, string>()
  // One CLI session per Claude chat: a task id names the same task in every run. A background
  // agent launched in one run finishes in whichever run is open then, so its frames look up by id.
  const claudeTaskKeys = new Map<string, string>()
  const claudeTaskStartedKeys = new Set<string>()
  const runBackends = new Map<string, SubagentBackend>()
  const unsupportedRuns = new Set<string>()
  const authoritativeKeys = new Set<string>()
  // A Cursor sub-agent's server state is folded from the chat's own tool and turn events, and it arrives with the
  // 5 s snapshot poll. So a chat event newer than the latest state received (its seq, by agent key) is applied.
  const cursorStateSeqs = new Map<string, number>()
  const geminiStateSeqs = new Map<string, number>()
  const agentStartSeqs = new Map<string, number>()
  const confirmedProviderRefs = new Set<string>()
  const requestedResumeRefs = new Map<string, string>()
  const spawnedTaskKeys = new Set<string>()

  const ensure = (key: string, seed: Omit<SubagentActivity, 'key' | 'log'>): SubagentActivity => {
    const current = agents.get(key)
    if (current) return current
    const created = { key, log: [], ...seed }
    agents.set(key, created)
    return created
  }

  const note = (agent: SubagentActivity, ts: string, text: unknown): void => {
    const clean = compactText(text)
    if (!clean) return
    agent.updatedAt = ts || agent.updatedAt
    agent.latestActivity = clean
    if (agent.log.at(-1)?.text !== clean) agent.log = [...agent.log, { ts, text: clean }].slice(-LOG_LIMIT)
  }

  const rekey = (agent: SubagentActivity, key: string): SubagentActivity => {
    if (agent.key === key) return agent
    const previousKey = agent.key
    agents.delete(previousKey)
    agent.key = key
    agents.set(key, agent)
    const startSeq = agentStartSeqs.get(previousKey)
    agentStartSeqs.delete(previousKey)
    if (startSeq != null) agentStartSeqs.set(key, startSeq)
    const requestedRef = requestedResumeRefs.get(previousKey)
    requestedResumeRefs.delete(previousKey)
    if (requestedRef) requestedResumeRefs.set(key, requestedRef)
    if (claudeTaskStartedKeys.delete(previousKey)) claudeTaskStartedKeys.add(key)
    if (spawnedTaskKeys.delete(previousKey)) spawnedTaskKeys.add(key)
    for (const [alias, mappedKey] of taskKeys) {
      if (mappedKey === previousKey) taskKeys.set(alias, key)
    }
    for (const [alias, mappedKey] of toolKeys) {
      if (mappedKey === previousKey) toolKeys.set(alias, key)
    }
    return agent
  }

  let orderedEvents: readonly Event[] = events
  for (let index = 1; index < events.length; index += 1) {
    if (events[index - 1].seq <= events[index].seq) continue
    orderedEvents = [...events].sort((a, b) => a.seq - b.seq)
    break
  }

  for (const event of orderedEvents) {
    const runId = String(event.run_id || '')
    if (event.backend && event.backend !== 'claude' && event.backend !== 'codex' && event.backend !== 'cursor' && event.backend !== 'gemini') {
      if (runId) unsupportedRuns.add(runId)
      continue
    }
    if (unsupportedRuns.has(runId)) continue
    const eventBackend = event.backend === 'claude' || event.backend === 'codex' || event.backend === 'cursor' || event.backend === 'gemini' ? event.backend : undefined
    if (runId && eventBackend) runBackends.set(runId, eventBackend)
    const backend = eventBackend || runBackends.get(runId) || ownerBackend || 'codex'
    const tool = event.tool || undefined
    const toolName = String(tool?.name || '').toLowerCase()
    const input = asRecord(tool?.input)
    const toolId = String(event.tool_id || input.id || '')
    const normalizedAgentOperation = String(
      input.description || input.operation || '',
    ).replace(/[^a-z0-9]/gi, '').toLowerCase()
    const isLegacyCodexSpawn = (
      toolName === 'agent'
      && backend === 'codex'
      && normalizedAgentOperation === 'spawnagent'
    )
    const isCoordinationOnlyAgent = (
      toolName === 'agent'
      && backend === 'codex'
      && CODEX_COORDINATION_OPERATIONS.has(normalizedAgentOperation)
    )
    const isClaudeAgentTool = (toolName === 'agent' || tool?.name === 'Task') && backend === 'claude' && !isCoordinationOnlyAgent
    const isCursorTaskTool = toolName === 'task' && backend === 'cursor'
    const isGeminiSubagentTool = (toolName === 'invoke_subagent' || toolName === 'invoke_agent') && backend === 'gemini'

    if (event.type === 'subagent_state' && event.subagent_id) {
      const childId = String(event.subagent_id)
      const projectedToolId = String(event.subagent_tool_id || '')
      const identity = subagentEventIdentity(event)
      const key = backend === 'codex' ? `${backend}:subagent:${childId}` : `${backend}:${runId}:subagent:${childId}`
      const existingKey = (
        taskKeys.get(taskAlias(backend, childId, runId))
        || (projectedToolId ? toolKeys.get(toolAlias(backend, runId, projectedToolId)) : undefined)
        || (backend === 'cursor' ? toolKeys.get(toolAlias(backend, runId, childId)) : undefined)
      )
      const allowFuzzyFallback = backend !== 'cursor' && !((backend === 'claude' || backend === 'gemini') && projectedToolId)
      const fallback = allowFuzzyFallback ? [...agents.values()]
        .filter(candidate => (
          candidate.backend === backend
          && candidate.status === 'running'
          && !authoritativeKeys.has(candidate.key)
          && !candidate.key.startsWith(`${backend}:subagent:`)
          && (!runId || candidate.runId === runId)
          && (agentStartSeqs.get(candidate.key) ?? Number.MAX_SAFE_INTEGER) <= event.seq
        ))
        .sort((a, b) => (agentStartSeqs.get(b.key) ?? 0) - (agentStartSeqs.get(a.key) ?? 0))[0] : undefined
      const existing = agents.get(key) || (existingKey ? agents.get(existingKey) : undefined) || fallback
      // Stop can reject the parent Agent tool while its child runs in the background.
      // A newer snapshot supersedes that inferred failure. A native terminal receipt still wins.
      if (backend === 'claude' && existing && authoritativeKeys.has(existing.key) && !ACTIVE_STATUSES.has(existing.status)
        && ACTIVE_STATUSES.has(normalizedStatus(event.subagent_status))) continue
      const agent = existing ? rekey(existing, key) : ensure(key, {
        id: childId,
        runId,
        backend,
        name: preferredIdentityName(identity, backend),
        ...identity,
        kind: event.subagent_kind || 'agent',
        status: normalizedStatus(event.subagent_status),
        startedAt: event.subagent_started_at || event.ts,
        updatedAt: event.ts,
      })
      agent.id = childId
      agent.runId = runId || agent.runId
      agent.backend = backend
      applySubagentIdentity(agent, identity)
      agent.kind = event.subagent_kind || agent.kind
      agent.status = normalizedStatus(event.subagent_status)
      agent.startedAt = event.subagent_started_at || agent.startedAt
      agent.updatedAt = event.ts
      agent.summary = event.subagent_summary || agent.summary
      const providerRef = cleanIdentityText(event.subagent_provider_ref)
      if (providerRef) {
        agent.providerRef = providerRef
        confirmedProviderRefs.add(providerRef)
      }
      if (typeof event.subagent_run_index === 'number' && Number.isInteger(event.subagent_run_index) && event.subagent_run_index >= 0) {
        agent.serverRunIndex = event.subagent_run_index
      }
      if (event.subagent_log?.length) agent.log = event.subagent_log.slice(-LOG_LIMIT)
      authoritativeKeys.add(key)
      if (backend === 'cursor') cursorStateSeqs.set(key, event.seq)
      if (backend === 'gemini') geminiStateSeqs.set(key, event.seq)
      agentStartSeqs.set(key, Math.min(agentStartSeqs.get(key) ?? event.seq, event.seq))
      taskKeys.set(taskAlias(backend, childId, runId), key)
      if (projectedToolId) toolKeys.set(toolAlias(backend, runId, projectedToolId), key)
      else if (backend === 'cursor') toolKeys.set(toolAlias(backend, runId, childId), key)
      note(agent, event.ts, event.subagent_activity)
    }

    if (event.type === 'tool_started' && (isClaudeAgentTool || isLegacyCodexSpawn || isCursorTaskTool || isGeminiSubagentTool)) {
      const id = String(tool?.id || toolId || event.id)
      const alias = toolAlias(backend, runId, id)
      const key = toolKeys.get(alias) || `${backend}:${runId}:${id}`
      const task = isGeminiSubagentTool
        ? cleanIdentityText(input.Role || input.role || input.agent_name || input.TypeName || input.type_name)
        : cleanIdentityText(input.description || input.subagent_type)
      const agent = ensure(key, {
        id,
        runId,
        backend,
        name: task || DEFAULT_NAMES[backend],
        task: task || undefined,
        kind: backend === 'codex'
          ? 'collaborator'
          : isGeminiSubagentTool
            ? String(input.TypeName || input.type_name || input.agent_name || 'agent')
            : String(input.subagent_type || 'agent'),
        status: 'starting',
        startedAt: event.ts,
        updatedAt: event.ts,
      })
      if (input.run_in_background === true) agent.background = true
      if (isCursorTaskTool) {
        const resumedRef = cleanIdentityText(input.resume)
        if (resumedRef) requestedResumeRefs.set(agent.key, resumedRef)
        else spawnedTaskKeys.add(agent.key)
      }
      if (!agentStartSeqs.has(agent.key)) agentStartSeqs.set(agent.key, event.seq)
      toolKeys.set(alias, key)
      if (!authoritativeKeys.has(agent.key)) note(agent, event.ts, `Starting ${agent.name}`)
    }

    if (event.type === 'tool_started' && toolName === 'spawn_agent') {
      const id = String(tool?.id || toolId || event.id)
      const alias = toolAlias('codex', runId, id)
      const key = toolKeys.get(alias) || `codex:${runId}:${id}`
      const task = cleanIdentityText(input.task_name)
      const agent = ensure(key, {
        id,
        runId,
        backend: 'codex',
        name: task || 'Codex subagent',
        task: task || undefined,
        kind: 'collaborator',
        status: 'starting',
        startedAt: event.ts,
        updatedAt: event.ts,
      })
      if (!agentStartSeqs.has(agent.key)) agentStartSeqs.set(agent.key, event.seq)
      toolKeys.set(alias, key)
      if (!authoritativeKeys.has(agent.key)) note(agent, event.ts, `Starting ${agent.name}`)
    }

    if (event.type === 'tool_finished' && isCursorTaskTool) {
      const agent = agents.get(toolKeys.get(toolAlias(backend, runId, String(event.tool_id || tool?.id || ''))) || '')
      // No exit code: the CLI reported an intermediate status of a call that is still open.
      if (agent && ACTIVE_STATUSES.has(agent.status) && event.exit_code != null && event.seq > (cursorStateSeqs.get(agent.key) ?? -1)) {
        // A call that left its work running names the reason; `isBackground` alone is false for work moved there later.
        const receipt = parseRawEvent(event.output)
        const reason = receipt.backgroundReason
        if (event.exit_code === 0 && (receipt.isBackground === true || (typeof reason === 'string' && reason !== '' && !reason.endsWith('_UNSPECIFIED')))) {
          // Started with run_in_background: the call returns at once, and the sub-agent ends with its turn at the latest.
          agent.background = true
          agent.status = 'running'
          note(agent, event.ts, 'Running in the background')
        } else {
          agent.status = event.exit_code === 0 ? 'completed' : event.output === CURSOR_TOOL_STOPPED_OUTPUT ? 'stopped' : 'failed'
          note(agent, event.ts, agent.status === 'completed' ? 'Subagent completed' : agent.status === 'stopped' ? 'Parent turn stopped' : 'Subagent failed')
        }
      }
    }

    if (event.type === 'tool_finished' && isGeminiSubagentTool) {
      const agent = agents.get(toolKeys.get(toolAlias(backend, runId, String(event.tool_id || tool?.id || ''))) || '')
      if (agent && ACTIVE_STATUSES.has(agent.status) && !authoritativeKeys.has(agent.key)) {
        const stopped = event.stopped === true || event.output === GEMINI_TOOL_STOPPED_OUTPUT
        const failed = !stopped && (event.is_error === true || (event.exit_code != null && event.exit_code !== 0))
        const rawOutput = String(event.output || '').trim()
        // Antigravity's invoke_subagent returns immediately with a launch receipt (or empty
        // output when structured rawOutput was omitted) while the child runs asynchronously.
        const isAsyncLaunchReceipt = !stopped && !failed && toolName === 'invoke_subagent' && (
          rawOutput === ''
          || /^Created the following subagent\b/i.test(rawOutput)
          || /"conversationId"\s*:/.test(rawOutput)
          || /The subagent will send you a message when it has completed/i.test(rawOutput)
        )
        if (isAsyncLaunchReceipt) {
          agent.background = true
          agent.status = 'running'
          const convMatch = rawOutput.match(/"conversationId"\s*:\s*"([^"]+)"/)
          if (convMatch?.[1]) {
            if (!agent.providerRef) agent.providerRef = convMatch[1]
            taskKeys.set(taskAlias(backend, convMatch[1], runId), agent.key)
          }
          note(agent, event.ts, 'Running in the background')
        } else {
          agent.status = stopped ? 'stopped' : failed ? 'failed' : 'completed'
          const detail = compactText(event.output)
          note(agent, event.ts, stopped
            ? 'Parent turn stopped'
            : failed
              ? detail || 'Subagent failed'
              : detail || 'Subagent completed')
        }
      }
    }

    if (
      event.type === 'tool_finished'
      && (isClaudeAgentTool || isLegacyCodexSpawn || toolName === 'spawn_agent')
    ) {
      const id = String(event.tool_id || tool?.id || '')
      const key = toolKeys.get(toolAlias(backend, runId, id))
      const agent = key ? agents.get(key) : undefined
      if (agent) {
        // The CLI can reject the parent's wait after moving the child to the
        // background. The child's own lifecycle determines its status and log.
        if (agent.backend === 'claude' && event.is_error && agent.background && claudeTaskStartedKeys.has(agent.key)) continue
        // A background Claude agent's tool result is only its launch receipt; it finishes through its task frames.
        const launchReceipt = agent.backend === 'claude' && !event.is_error && agent.background === true
        if (!authoritativeKeys.has(agent.key)) {
          if (launchReceipt) { if (agent.status === 'starting') agent.status = 'running' }
          else agent.status = event.is_error ? 'failed' : agent.backend === 'claude' ? 'completed' : 'running'
        }
        if (agent.backend === 'codex') {
          const providerIdentity = parseProviderIdentity(event.output)
          agent.providerRef = providerIdentity.providerRef || agent.providerRef
          applySubagentIdentity(agent, providerIdentity)
        }
        if (launchReceipt) note(agent, event.ts, 'Running in the background')
        else if (agent.status !== 'tracking_lost') {
          note(agent, event.ts, event.is_error
            ? event.output || 'Subagent failed'
            : agent.backend === 'claude' ? event.output || 'Subagent completed' : 'Subagent attached')
        }
      }
    }

    if (event.type === 'raw_event' && event.backend === 'claude') {
      const raw = parseRawEvent(event.raw)
      const subtype = String(raw.subtype || '')
      const taskId = String(raw.task_id || '')
      const parentToolId = String(raw.parent_tool_use_id || '')
      const rawToolId = String(raw.tool_use_id || '')

      if (raw.type === 'system' && subtype === 'task_started' && raw.task_type === 'local_agent' && taskId) {
        const key = taskKeys.get(taskAlias('claude', taskId, runId))
          || toolKeys.get(toolAlias('claude', runId, rawToolId)) || claudeTaskKeys.get(taskId) || `claude:${runId}:${rawToolId || taskId}`
        const task = cleanIdentityText(raw.description)
        const fallbackName = task || cleanIdentityText(raw.subagent_type) || 'Claude subagent'
        const agent = ensure(key, {
          id: taskId,
          runId,
          backend: 'claude',
          name: fallbackName,
          task: task || undefined,
          kind: String(raw.subagent_type || 'agent'),
          status: 'running',
          startedAt: event.ts,
          updatedAt: event.ts,
        })
        if (!ACTIVE_STATUSES.has(agent.status)) continue
        claudeTaskStartedKeys.add(agent.key)
        if (!agentStartSeqs.has(agent.key)) agentStartSeqs.set(agent.key, event.seq)
        agent.id = taskId
        if (task) {
          agent.name = task
          agent.task = task
        }
        agent.kind = String(raw.subagent_type || agent.kind || 'agent')
        agent.status = 'running'
        // The CLI tracks it as a task, so its completion arrives as a task frame.
        if (raw.is_backgrounded === true) agent.background = true
        taskKeys.set(taskAlias('claude', taskId, runId), key)
        claudeTaskKeys.set(taskId, key)
        if (rawToolId) toolKeys.set(toolAlias('claude', runId, rawToolId), key)
        note(agent, event.ts, raw.description || 'Subagent started')
      } else if (raw.type === 'system' && subtype === 'task_progress' && taskId) {
        const agent = agents.get(taskKeys.get(taskAlias('claude', taskId, runId)) || claudeTaskKeys.get(taskId) || '')
        if (agent && ACTIVE_STATUSES.has(agent.status)) {
          agent.status = 'running'
          note(agent, event.ts, raw.description || 'Working')
        }
      } else if (raw.type === 'system' && subtype === 'task_notification' && taskId) {
        const agent = agents.get(taskKeys.get(taskAlias('claude', taskId, runId)) || claudeTaskKeys.get(taskId) || '')
        if (agent) {
          const nextStatus = normalizedStatus(raw.status)
          if (!ACTIVE_STATUSES.has(agent.status) && ACTIVE_STATUSES.has(nextStatus)) continue
          agent.status = nextStatus
          if (!ACTIVE_STATUSES.has(nextStatus)) authoritativeKeys.add(agent.key)
          agent.summary = compactText(raw.summary)
          note(agent, event.ts, raw.summary || `Subagent ${subagentStatusLabel(agent.status)}`)
        }
      } else if (raw.type === 'system' && subtype === 'task_updated' && taskId) {
        // An agent stopped on its own (the CLI's stop_task), or ended by an older CLI, can end with this frame alone.
        const agent = agents.get(taskKeys.get(taskAlias('claude', taskId, runId)) || claudeTaskKeys.get(taskId) || '')
        const patch = asRecord(raw.patch)
        if (agent && patch.is_backgrounded === true) agent.background = true
        if (agent && patch.status) {
          const nextStatus = normalizedStatus(patch.status)
          if (!ACTIVE_STATUSES.has(agent.status) && ACTIVE_STATUSES.has(nextStatus)) continue
          agent.status = nextStatus
          if (!ACTIVE_STATUSES.has(nextStatus)) authoritativeKeys.add(agent.key)
          agent.summary = compactText(patch.summary) || agent.summary
          note(agent, event.ts, patch.summary || `Subagent ${subagentStatusLabel(agent.status)}`)
        }
      } else if (parentToolId) {
        const agent = agents.get(toolKeys.get(toolAlias('claude', runId, parentToolId)) || '')
        if (agent && ACTIVE_STATUSES.has(agent.status)) note(agent, event.ts, childActivity(raw))
      }
    }

    if (event.type === 'turn_finished' || event.type === 'turn_stopped' || event.type === 'error') {
      for (const agent of agents.values()) {
        if (
          agent.backend === 'codex'
          || (agent.backend === 'cursor'
            ? event.seq <= (cursorStateSeqs.get(agent.key) ?? -1)
            : agent.backend === 'gemini'
              ? event.seq <= (geminiStateSeqs.get(agent.key) ?? -1)
              : authoritativeKeys.has(agent.key))
          || agent.runId !== runId
          || !ACTIVE_STATUSES.has(agent.status)
        ) continue
        const parentStopped = event.type === 'turn_stopped' || (event.type === 'turn_finished' && event.stopped === true)
        const parentFailed = event.type === 'error' || (event.exit_code != null && event.exit_code !== 0)
        // A background Claude agent outlives its turn, also one the user stopped (Stop ends the turn alone, as Claude Code's Esc);
        // only a hard stop, which retires the chat's process, or an error takes it down.
        // A Cursor sub-agent runs inside the turn's CLI process and ends with it.
        if (agent.backend === 'claude' && agent.background === true && event.type !== 'turn_stopped' && !parentFailed) continue
        agent.status = parentStopped ? 'stopped' : parentFailed ? 'failed' : 'completed'
        note(agent, event.ts, agent.status === 'stopped'
          ? 'Parent turn stopped'
          : agent.status === 'failed' ? 'Parent turn ended with an error' : 'Parent turn completed')
      }
    }
  }

  for (const agent of agents.values()) {
    agent.seq = agentStartSeqs.get(agent.key) ?? agent.seq ?? 0
    if (agent.backend === 'cursor' && !agent.providerRef && agent.status !== 'failed') {
      const requested = requestedResumeRefs.get(agent.key)
      if (requested && confirmedProviderRefs.has(requested)) agent.providerRef = requested
    }
  }
  linkCursorContinuations(agents.values(), spawnedTaskKeys, requestedResumeRefs)
  return [...agents.values()].sort((a, b) => {
    const active = Number(ACTIVE_STATUSES.has(b.status)) - Number(ACTIVE_STATUSES.has(a.status))
    return active || Date.parse(b.startedAt || '0') - Date.parse(a.startedAt || '0')
  })
}

function compareSubagentChronology(a: SubagentActivity, b: SubagentActivity): number {
  if (a.serverRunIndex != null && b.serverRunIndex != null && a.serverRunIndex !== b.serverRunIndex) {
    return a.serverRunIndex - b.serverRunIndex
  }
  const seqDiff = (a.seq ?? 0) - (b.seq ?? 0)
  if (seqDiff !== 0) return seqDiff
  return Date.parse(a.startedAt || '0') - Date.parse(b.startedAt || '0')
}

function linkCursorContinuations(
  agents: Iterable<SubagentActivity>,
  spawnedTaskKeys: ReadonlySet<string>,
  requestedResumeRefs: ReadonlyMap<string, string>,
): void {
  const byRef = new Map<string, SubagentActivity[]>()
  for (const agent of agents) {
    if (agent.backend !== 'cursor' || !agent.providerRef) continue
    const group = byRef.get(agent.providerRef)
    if (group) group.push(agent)
    else byRef.set(agent.providerRef, [agent])
  }
  for (const chain of byRef.values()) {
    chain.sort(compareSubagentChronology)
    const allIndexed = chain.every(item => item.serverRunIndex != null)
    const completeFromSpawn = !allIndexed
      && chain.length >= 2
      && spawnedTaskKeys.has(chain[0].key)
      && chain.every((item, idx) => item.serverRunIndex == null || item.serverRunIndex === idx)

    let indices: Array<number | undefined>
    let total: number | undefined
    if (allIndexed) {
      let prev = 0
      indices = chain.map(item => {
        const resolved = Math.max(item.serverRunIndex! + 1, prev + 1)
        prev = resolved
        return resolved
      })
      total = prev >= 2 ? prev : undefined
    } else if (completeFromSpawn) {
      indices = chain.map((_, idx) => idx + 1)
      total = chain.length
    } else {
      const last = chain[chain.length - 1]
      const knownTotal = last.serverRunIndex != null && last.serverRunIndex + 1 >= 2
        ? last.serverRunIndex + 1
        : undefined
      total = knownTotal
      indices = chain.map(item => (
        knownTotal != null && item.serverRunIndex != null ? item.serverRunIndex + 1 : undefined
      ))
    }

    const hasContinuation = chain.length >= 2
      || (total != null && total >= 2)
      || chain.some(item => requestedResumeRefs.has(item.key) || (item.serverRunIndex != null && item.serverRunIndex > 0))
    if (!hasContinuation) continue

    for (let i = 0; i < chain.length; i += 1) {
      const current = chain[i]
      const idx = indices[i]
      if (idx != null && total != null && total >= 2) {
        current.continuationIndex = idx
        current.continuationTotal = total
      }
      if (
        i > 0
        || (idx != null && idx > 1)
        || (current.serverRunIndex != null && current.serverRunIndex > 0)
        || requestedResumeRefs.has(current.key)
      ) {
        current.resumed = true
      }
      if (i > 0) {
        current.resumedFromKey = chain[i - 1].key
        current.resumedFromRunId = chain[i - 1].runId
      }
      if (i + 1 < chain.length) {
        current.resumedByKey = chain[i + 1].key
        current.resumedByRunId = chain[i + 1].runId
        current.resumedByStatus = chain[i + 1].status
      }
    }
  }
}

export function isSubagentActive(agent: SubagentActivity): boolean {
  return ACTIVE_STATUSES.has(agent.status)
}

export function subagentStatusLabel(status: SubagentStatus): string {
  return status === 'tracking_lost' ? 'Tracking lost' : status === 'killed' ? 'Killed' : status
}

export function subagentLogText(agent: SubagentActivity): string {
  const task = subagentTaskLabel(agent)
  const continuationLine = agent.continuationTotal && agent.continuationTotal > 1 && agent.continuationIndex
    ? agent.resumedFromKey || agent.continuationIndex > 1
      ? agent.resumedFromRunId && agent.resumedFromRunId === agent.runId
        ? `Run ${agent.continuationIndex} of ${agent.continuationTotal} · Resumed earlier in this turn`
        : `Run ${agent.continuationIndex} of ${agent.continuationTotal} · Resumed from an earlier turn`
      : agent.resumedByKey
        ? agent.resumedByRunId && agent.resumedByRunId === agent.runId
          ? `Run ${agent.continuationIndex} of ${agent.continuationTotal} · Resumed later in this turn`
          : `Run ${agent.continuationIndex} of ${agent.continuationTotal} · Resumed in a later turn`
        : ''
    : agent.resumed || agent.resumedFromKey
      ? agent.resumedFromRunId && agent.resumedFromRunId === agent.runId
        ? 'Resumed earlier in this turn'
        : 'Resumed from an earlier turn'
      : agent.resumedByKey
        ? agent.resumedByRunId && agent.resumedByRunId === agent.runId
          ? 'Resumed later in this turn'
          : 'Resumed in a later turn'
        : ''
  const header = [
    subagentDisplayName(agent),
    agent.nickname && agent.nickname !== subagentDisplayName(agent) ? agent.nickname : '',
    agent.path && agent.path !== subagentDisplayName(agent) ? `Path: ${agent.path}` : '',
    task && task !== agent.name && task !== agent.path ? `Task: ${task}` : '',
    `${agent.backend} · ${agent.kind || 'subagent'} · ${subagentStatusLabel(agent.status)}`,
    continuationLine,
    agent.providerRef ? `Provider: ${agent.providerRef}` : '',
  ].filter(Boolean)
  return [...header, '', ...agent.log.map(entry => `${formatLogTime(entry.ts)}  ${entry.text}`)].join('\n')
}

export function subagentDisplayName(agent: SubagentActivity): string {
  if (agent.title) return agent.title
  const task = subagentTaskLabel(agent)
  if (task) return readableSubagentTask(task)
  if (agent.path) {
    const segments = agent.path.split('/').filter(Boolean)
    const leaf = segments.length > 1 ? segments.at(-1) : undefined
    if (leaf && leaf !== agent.id) return readableSubagentTask(leaf)
  }
  if (agent.nickname) return agent.nickname
  return cleanIdentityText(agent.name) || DEFAULT_NAMES[agent.backend]
}

function subagentTaskLabel(agent: SubagentActivity): string {
  const task = cleanIdentityText(agent.task)
  // Older state records also copy the nickname into subagent_name, which the
  // parser retains as a legacy task fallback. That is not a task description.
  return task && task !== agent.id && task !== agent.nickname && !subagentPath(task) ? task : ''
}

function readableSubagentTask(task: string): string {
  // Format task identifiers for display only; never rename the provider thread
  // or alter the stored path, nickname, or identity.
  const label = task.replace(/[_-]+/g, ' ').trim() || task
  if (!task.includes(' ') || task.includes('_')) return label.charAt(0).toUpperCase() + label.slice(1)
  return task
}

export function subagentDetailText(agent: SubagentActivity): string {
  const displayName = subagentDisplayName(agent)
  if (agent.nickname && agent.nickname !== displayName) return agent.nickname
  if (agent.path && agent.path !== displayName) return agent.path
  const task = subagentTaskLabel(agent)
  if (task && task !== displayName) return task
  const activity = cleanIdentityText(agent.latestActivity)
  return activity || agent.kind || 'subagent'
}

function parseRawEvent(value?: string | null): Record<string, unknown> {
  if (!value) return {}
  try {
    return asRecord(JSON.parse(value))
  } catch {
    return {}
  }
}

function childActivity(raw: Record<string, unknown>): string {
  const message = asRecord(raw.message)
  const content = Array.isArray(message.content) ? message.content : []
  for (const value of content) {
    const block = asRecord(value)
    if (block.type === 'tool_use') {
      const input = asRecord(block.input)
      return String(input.description || input.command || `Using ${block.name || 'tool'}`)
    }
    if (block.type === 'text' && block.text) return String(block.text)
    if (block.type === 'tool_result' && block.is_error === true) return String(block.content || 'Tool failed')
  }
  return ''
}

function normalizedStatus(value: unknown): SubagentStatus {
  const status = String(value || '').toLowerCase()
  if (status === 'tracking_lost' || status === 'killed') return status
  if (status === 'completed' || status === 'complete' || status === 'done') return 'completed'
  if (status === 'failed' || status === 'error' || status === 'errored' || status === 'systemerror' || status === 'notfound') return 'failed'
  if (status === 'stopped' || status === 'cancelled' || status === 'canceled' || status === 'interrupted' || status === 'shutdown' || status === 'closed') return 'stopped'
  if (status === 'starting' || status === 'pending' || status === 'pendinginit' || status === 'queued') return 'starting'
  return 'running'
}

interface SubagentIdentity {
  title?: string | null
  nickname?: string
  path?: string
  task?: string
  providerRef?: string
}

function subagentEventIdentity(event: Event): SubagentIdentity {
  // `subagent_task`, `agent_nickname`, `agent_path` and `task_name` are older
  // record shapes the desktop still honours; they are not part of the declared contract.
  const legacy = event as Event & {
    subagent_task?: string | null
    agent_nickname?: string | null
    agent_path?: string | null
    task_name?: string | null
  }
  const nickname = cleanIdentityText(event.subagent_nickname || legacy.agent_nickname)
  const explicitPath = cleanIdentityText(event.subagent_path || legacy.agent_path)
  const explicitTask = cleanIdentityText(legacy.subagent_task || legacy.task_name)
  const projectedName = cleanIdentityText(event.subagent_name)
  const projectedPath = subagentPath(projectedName)
  // Omitted fields from older servers preserve identity; an explicit clear
  // falls back to task/path, then nickname, without changing child identity.
  const title = event.subagent_title === null
    || typeof event.subagent_title === 'string' && !event.subagent_title.trim() ? null
    : typeof event.subagent_title === 'string' ? cleanIdentityText(event.subagent_title) || undefined
      : undefined
  return {
    title,
    nickname: nickname || undefined,
    path: explicitPath || projectedPath || undefined,
    task: explicitTask || (!projectedPath && projectedName !== nickname ? projectedName : '') || undefined,
  }
}

function applySubagentIdentity(agent: SubagentActivity, identity: SubagentIdentity): void {
  if (identity.title !== undefined) agent.title = identity.title
  if (identity.nickname) agent.nickname = identity.nickname
  if (identity.path) agent.path = identity.path
  if (identity.task) agent.task = identity.task
  agent.name = agent.nickname || agent.task || agent.path || cleanIdentityText(agent.name)
    || DEFAULT_NAMES[agent.backend]
}

function preferredIdentityName(identity: SubagentIdentity, backend: SubagentBackend): string {
  return identity.nickname || identity.task || identity.path
    || DEFAULT_NAMES[backend]
}

function parseProviderIdentity(output?: string | null): SubagentIdentity {
  if (!output) return {}
  try {
    const parsed = asRecord(JSON.parse(output))
    const taskName = cleanIdentityText(parsed.task_name)
    return {
      nickname: cleanIdentityText(parsed.agent_nickname || parsed.nickname) || undefined,
      path: cleanIdentityText(parsed.agent_path) || subagentPath(taskName) || undefined,
      task: cleanIdentityText(parsed.task || (!subagentPath(taskName) ? taskName : '')) || undefined,
      providerRef: cleanIdentityText(parsed.agent_id || parsed.thread_id || parsed.task_name) || undefined,
    }
  } catch {
    return {}
  }
}

function asRecord(value: JsonValue | unknown): Record<string, any> {
  return value && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, any> : {}
}

function taskAlias(backend: SubagentBackend, id: string, runId: string): string {
  return backend === 'claude' ? `${backend}:${runId}:${id}` : `${backend}:${id}`
}

function toolAlias(backend: SubagentBackend, runId: string, id: string): string {
  return `${backend}:${runId}:${id}`
}

function compactText(value: unknown): string {
  return String(value || '').replace(/\s+/g, ' ').trim().slice(0, 600)
}

function cleanIdentityText(value: unknown): string {
  const clean = compactText(value)
  if (
    !clean
    || /^(?:Codex|Claude|Cursor) subagent$/i.test(clean)
    || /^\[AgentsDock context\](?:\s|$)/i.test(clean)
  ) return ''
  return clean
}

function subagentPath(value: string): string {
  return /^\/root(?:\/[^\s]+)*$/.test(value) ? value : ''
}

function formatLogTime(value: string): string {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return '--:--:--'
  return [date.getHours(), date.getMinutes(), date.getSeconds()].map(part => String(part).padStart(2, '0')).join(':')
}
