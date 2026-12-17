import {
  AgentServerClient,
  AgentServerClientDisposedError,
  AgentServerClientUnvalidatedError,
  ServerError,
  type WebSocketConnectionError,
  type WebSocketStateDetail,
} from './AgentServerClient'

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message)
}

async function assertRejects(promise: Promise<unknown>, predicate: (error: unknown) => boolean, message: string): Promise<void> {
  try {
    await promise
  } catch (error) {
    assert(predicate(error), `${message}: received ${String(error)}`)
    return
  }
  throw new Error(`${message}: promise resolved`)
}

function assertThrows(callback: () => void, predicate: (error: unknown) => boolean, message: string): void {
  try {
    callback()
  } catch (error) {
    assert(predicate(error), `${message}: received ${String(error)}`)
    return
  }
  throw new Error(`${message}: callback returned`)
}

function delay(milliseconds: number): Promise<void> {
  return new Promise(resolve => setTimeout(resolve, milliseconds))
}

interface FetchRecord {
  url: string
  token: string | null
  teamNetworkToken: string | null
  authorization: string | null
  signal: AbortSignal
  method: string
  body: string | null
  range: string | null
}

const originalFetch = globalThis.fetch
const fetchRecords: FetchRecord[] = []
const rewindAttempts: Array<{ expected_latest_seq: number }> = []
const gitActionAttempts: Array<{ action: string; expected_revision: string }> = []
let busyAttempts = 0
globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
  const signal = init?.signal
  assert(signal, 'Client request did not provide a combined signal')
  const url = String(input)
  fetchRecords.push({
    url,
    token: new Headers(init?.headers).get('X-ZenithDock-Token'),
    teamNetworkToken: new Headers(init?.headers).get('X-AgentsDock-Token'),
    authorization: new Headers(init?.headers).get('Authorization'),
    signal,
    method: init?.method ?? 'GET',
    body: typeof init?.body === 'string' ? init.body : null,
    range: new Headers(init?.headers).get('Range'),
  })
  if (url.startsWith('https://new.example')) {
    return Promise.resolve(new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://validation.example/api/health') {
    return Promise.resolve(new Response(JSON.stringify({ ok: true, server_identity: 'validated-server', api_contract_version: 7 }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://validation.example/api/sessions?summary=true') {
    return Promise.resolve(new Response(JSON.stringify({ sessions: [
      { id: 'quiet', title: 'Quiet', backend: 'codex' },
      { id: 'alerting', title: 'Alerting', backend: 'codex', emergency_alert: { id: 'alert-1', status: 'active' }, unacknowledged_emergency_count: 1 },
    ] }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://revoke.example/api/health') {
    return Promise.resolve(new Response(JSON.stringify({ ok: true, server_identity: 'revoke-server', api_contract_version: 7 }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://rewind.example/api/sessions/chat-1/rewind') {
    rewindAttempts.push(JSON.parse(init?.body as string) as { expected_latest_seq: number })
    if (rewindAttempts.length === 1) {
      return Promise.resolve(new Response(JSON.stringify({ detail: { code: 'stale_latest_seq', message: 'stale', latest_seq: 12 } }), { status: 409, headers: { 'Content-Type': 'application/json' } }))
    }
    return Promise.resolve(new Response(JSON.stringify({ ok: true, from_seq: 4, through_seq: 12, removed_events: 9, provider_rewind: 'claude_fork', session: { id: 'chat-1' } }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://rewind-busy.example/api/sessions/chat-1/rewind') {
    busyAttempts += 1
    if (busyAttempts === 1) {
      return Promise.resolve(new Response(JSON.stringify({ detail: { code: 'rewind_provider_busy', message: 'Codex sign-in is refreshing.', retry_after_seconds: 0.01 } }), { status: 409, headers: { 'Content-Type': 'application/json' } }))
    }
    return Promise.resolve(new Response(JSON.stringify({ ok: true, from_seq: 2, through_seq: 3, removed_events: 2, provider_rewind: 'codex_reset', session: { id: 'chat-1' } }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://rewind-refused.example/api/sessions/chat-1/rewind') {
    return Promise.resolve(new Response(JSON.stringify({ detail: { code: 'turn_queue_not_empty', message: 'Remove queued turns before rewinding or restoring this chat.' } }), { status: 409, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://rewind.example/api/sessions/chat-1/workspace/git') {
    return Promise.resolve(new Response(JSON.stringify({ root: '/repo', branch: 'main', head: 'abc', revision: 'rev-7' }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://rewind.example/api/sessions/chat-1/workspace/git/checkpoint/restore') {
    return Promise.resolve(new Response(JSON.stringify({ root: '/repo', branch: 'main', head: 'def', revision: 'rev-8' }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://git.example/api/sessions/chat-1/workspace/git' || url === 'https://git-stale.example/api/sessions/chat-1/workspace/git') {
    return Promise.resolve(new Response(JSON.stringify({ root: '/repo', branch: 'main', head: 'abc', revision: 'rev-2', operation: null, files: [], staged_count: 0, conflict_count: 0 }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://git.example/api/sessions/chat-1/workspace/git/diff?')) {
    return Promise.resolve(new Response(JSON.stringify({ path: 'src/app v2.ts', view: 'staged', diff: 'diff --git a/src/app v2.ts b/src/app v2.ts\n', binary: false, truncated: false, revision: 'rev-2' }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://git.example/api/sessions/chat-1/workspace/git/conflict?')) {
    return Promise.resolve(new Response(JSON.stringify({ path: 'src/app v2.ts', base: null, ours: 'a', theirs: 'b', result: '<<<<<<<', revision: 'rev-2', binary: false }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://git.example/api/sessions/chat-1/workspace/git/action' || url === 'https://git-stale.example/api/sessions/chat-1/workspace/git/action') {
    const attempt = JSON.parse(init?.body as string) as { action: string; expected_revision: string }
    gitActionAttempts.push(attempt)
    // git-stale.example never accepts a revision; git.example accepts the re-read one.
    if (url.startsWith('https://git-stale.example') || attempt.expected_revision !== 'rev-2') {
      return Promise.resolve(new Response(JSON.stringify({ detail: { code: 'git_stale_revision', message: 'Repository changed since review.' } }), { status: 409, headers: { 'Content-Type': 'application/json' } }))
    }
    return Promise.resolve(new Response(JSON.stringify({ root: '/repo', branch: 'main', head: 'abc', revision: 'rev-3', operation: null, files: [], staged_count: 1, conflict_count: 0 }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://usage.example/api/runtime/usage?')) {
    return Promise.resolve(new Response(JSON.stringify({
      backend: new URL(url).searchParams.get('backend'), status: 'unavailable', source: null,
      account_kind: 'unknown', observed_at: null, windows: [], reason: 'not_reported',
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://git-none.example/api/sessions/chat-1/workspace/git') {
    return Promise.resolve(new Response(JSON.stringify({ detail: { code: 'workspace_not_git', message: "This chat's working directory is not inside a Git worktree." } }), { status: 422, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://subagents.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      session_id: 'chat /?',
      subagents: [{ seq: 4, id: 'e4', session_id: 'chat /?', type: 'subagent_state', ts: '2026-09-28T10:00:04Z', subagent_id: 'child-1', subagent_status: 'running' }],
      count: 1,
      active_count: 1,
      latest_seq: 4,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://paging.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      session: { id: 'session /?', title: 'Paging', backend: 'codex' },
      events: [],
      events_omitted_before: 0,
      events_omitted_after: 0,
      semantic_item_count: 2,
      semantic_total: 5,
      semantic_omitted_before: 3,
      semantic_omitted_after: 0,
      next_semantic_before: 77,
      latest_seq: 91,
      event_count: 91,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://diff.example/api/sessions/session/diffs/run') {
    return Promise.resolve(new Response('*** Update File: app.ts\n-old\n+new', {
      status: 206,
      headers: {
        'Content-Type': 'text/plain',
        'Content-Length': '33',
        'Content-Range': 'bytes 0-32/900000',
      },
    }))
  }
  if (url.includes('/api/sessions/session/diffs/run') && url.startsWith('https://diff-oversized.example')) {
    return Promise.resolve(new Response('unsafe', {
      status: 206,
      headers: { 'Content-Length': '600000', 'Content-Range': 'bytes 0-599999/900000' },
    }))
  }
  if (url.includes('/api/sessions/session/diffs/run') && url.startsWith('https://diff-unbounded.example')) {
    return Promise.resolve(new Response('unproven', { status: 200 }))
  }
  if (url.includes('/api/sessions/session/diffs/run') && url.startsWith('https://diff-malformed.example')) {
    return Promise.resolve(new Response('unproven', {
      status: 206,
      headers: { 'Content-Length': '8', 'Content-Range': 'not-a-range' },
    }))
  }
  if (url.startsWith('https://paging-ignored.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      session: { id: 'session /?', title: 'Paging', backend: 'codex' },
      events: [{
        id: 'event-75',
        session_id: 'session /?',
        seq: 75,
        type: 'assistant_text',
        ts: '2026-07-30T00:00:00Z',
        text: 'Legacy page',
      }],
      events_omitted_before: 74,
      events_omitted_after: 15,
      latest_seq: 91,
      event_count: 91,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://jobs.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      session_id: 'session /?',
      job_id: 'job /?',
      runs: [{
        id: 'job-run-1',
        session_id: 'session /?',
        seq: 8,
        type: 'turn_finished',
        ts: '2026-07-29T00:00:00Z',
        run_id: 'run-1',
        job_id: 'job /?',
        result_text: 'Previous result',
      }],
      total: 4,
      has_more: true,
      next_before: 8,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://job-run.example/api/jobs/')) {
    return Promise.resolve(new Response(JSON.stringify({
      ok: true,
      queued: true,
      deferred: true,
      job_id: 'job /?',
      message: 'Waiting for this chat to become idle.',
      job: {
        id: 'job /?',
        session_id: 'session',
        title: 'Status report',
        prompt: 'Report status',
        interval_seconds: null,
        manual_run_pending: true,
      },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://job-update.example/api/jobs/')) {
    return Promise.resolve(new Response(JSON.stringify({
      job: {
        id: 'job /?',
        session_id: 'session',
        title: 'Status report',
        prompt: 'Report status',
        interval_seconds: null,
        schedule_kind: 'cron',
        enabled: true,
      },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://trace.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      events: [{
        id: 'trace-thought-1',
        session_id: 'session /?',
        seq: 18,
        type: 'reasoning_summary',
        ts: '2026-07-30T00:00:00Z',
        run_id: 'run /?',
        text: 'Checked the latest state',
      }],
      has_more: true,
      next_after: 18,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://queue-run.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      ok: false,
      queued_id: 'queued /?',
      deferred: true,
      message: 'The provider is still starting, so this message remains queued.',
      remaining: 1,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://queue-uncertain.example/api/sessions/')) {
    return Promise.resolve(new Response(JSON.stringify({
      detail: {
        code: 'force_send_delivery_uncertain',
        message: 'Force Send delivery could not be confirmed.',
        action: 'Do not retry automatically. Refresh the chat and verify whether the message appeared.',
        retryable: false,
        delivery_uncertain: true,
        queued_id: 'queued /?',
      },
    }), { status: 409, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://server-update.example/api/admin/update') {
    return Promise.resolve(new Response(JSON.stringify({
      phase: 'pending',
      schedule_id: '0123456789abcdef0123456789abcdef',
      target_version: '0.1.26-beta.12',
      cancelable: true,
      blocker_counts: { active_runs: 1, queued_turns: 0 },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://server-update.example/api/admin/update/cancel') {
    return Promise.resolve(new Response(JSON.stringify({
      phase: 'available',
      schedule_id: null,
      cancelable: null,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://server-update-race.example/api/admin/update/cancel') {
    return Promise.resolve(new Response(JSON.stringify({
      detail: {
        code: 'server_update_changed',
        message: 'The scheduled server update changed before cancellation.',
        action: 'Refresh update status before trying again.',
        retryable: true,
      },
    }), { status: 409, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://codex.example/api/')) {
    const path = new URL(url).pathname
    let value: unknown = { accepted: true }
    if (path === '/api/admin/codex/goals') {
      value = {
        enabled: init?.method === 'PUT' ? JSON.parse(String(init.body)).enabled : true,
        configurable: true,
        message: 'Persistent goals configured.',
      }
    } else if (path === '/api/sessions') {
      value = { session: { id: 'session /?', title: 'Codex', backend: 'codex' } }
    } else if (path.endsWith('/provider/reload')) {
      value = {
        session: { id: 'session /?', title: 'Codex', backend: 'codex', backend_locked: true },
        reloaded: true,
        message: 'Codex reloaded.',
      }
    } else if (path.endsWith('/stop')) {
      value = {
        ok: true,
        stopped: false,
        pending: true,
        deferred: true,
        message: 'The native interrupt is still pending.',
      }
    } else if (path.endsWith('/turns')) {
      value = { session: { id: 'session /?', title: 'Codex', backend: 'codex' } }
    } else if (path === '/api/cross-chat/handoffs/handoff%20%2F%3F') {
      value = {
        handoff: {
          id: 'handoff /?', kind: 'instruction', source_session_id: 'source', source_run_id: 'run',
          target_session_id: 'target', action: 'instruction', status: 'queued', body: 'Check this',
          body_chars: 10, body_sha256: 'hash', created_at: '2026-08-11T00:00:00Z', updated_at: '2026-08-11T00:00:00Z',
        },
      }
    } else if (path === '/api/cross-chat/handoffs/handoff%20%2F%3F/cancel') {
      value = {
        handoff: {
          id: 'handoff /?', kind: 'instruction', source_session_id: 'source', source_run_id: 'run',
          target_session_id: 'target', action: 'instruction', status: 'cancelled',
          created_at: '2026-08-11T00:00:00Z', updated_at: '2026-08-11T00:00:01Z',
        },
      }
    } else if (path === '/api/cross-chat/exchanges/exchange%20%2F%3F') {
      value = {
        exchange: {
          id: 'exchange /?', status: 'active', requester_session_id: 'source', responder_session_id: 'target',
          authorization_source_run_id: 'run', max_legs: 6, used_legs: 1, remaining_legs: 5,
          active_leg_id: 'leg', error_code: null, error: null, expires_at: '2026-08-14T00:00:00Z',
          created_at: '2026-08-11T00:00:00Z', updated_at: '2026-08-11T00:00:00Z', legs: [],
        },
      }
    } else if (path === '/api/cross-chat/exchanges/exchange%20%2F%3F/cancel') {
      value = {
        exchange: {
          id: 'exchange /?', status: 'cancelled', requester_session_id: 'source', responder_session_id: 'target',
          authorization_source_run_id: 'run', max_legs: 6, used_legs: 1, remaining_legs: 5,
          active_leg_id: 'leg', error_code: 'cancelled_by_user', error: 'cancelled', expires_at: '2026-08-14T00:00:00Z',
          created_at: '2026-08-11T00:00:00Z', updated_at: '2026-08-11T00:00:01Z', legs: [],
        },
      }
    } else if (path.endsWith('/codex/runtime')) {
      value = {
        available: true,
        transport: 'app-server',
        interactive_capability: 'codex_interactive_v1',
        thread_loaded: true,
        status: { type: 'idle' },
        goal: null,
        time_budget_seconds: null,
        pending_interactions: [],
        permission_profiles: [],
        background_terminals_supported: true,
      }
    } else if (path.includes('/codex/interactions/')) {
      value = {
        interaction: {
          id: 'interaction /?',
          session_id: 'session /?',
          thread_id: 'thread',
          method: 'item/tool/requestUserInput',
          params: {},
          created_at: '2026-07-28T00:00:00Z',
        },
      }
    } else if (path.endsWith('/claude/runtime')) {
      value = {
        available: true,
        transport: 'agent-sdk',
        interactive_capability: 'claude_sdk_interactive_v1',
        session_loaded: true,
        status: { type: 'idle' },
        pending_interactions: [],
      }
    } else if (path.endsWith('/claude/mcp')) {
      const control = init?.method === 'POST'
        ? JSON.parse(typeof init.body === 'string' ? init.body : '{}') as { action?: string; server_name?: string | null }
        : null
      value = {
        version: 1,
        available: true,
        transport: 'agent-sdk',
        generation: 'claudemcp_opaque',
        session_loaded: true,
        truncated: false,
        servers: [{
          name: 'calendar',
          status: control?.action === 'disable' ? 'disabled' : 'connected',
          enabled: control?.action !== 'disable',
          error: null,
          scope: 'user',
          server_info: { name: 'Calendar', version: '1.0' },
          tool_count: 2,
        }],
        reason: null,
        action: control ? { type: control.action, server_name: control.server_name ?? null } : null,
      }
    } else if (path.endsWith('/claude/context-usage/refresh')) {
      value = {
        available: true,
        transport: 'agent-sdk',
        interactive_capability: 'claude_sdk_interactive_v1',
        session_loaded: true,
        status: { type: 'idle' },
        pending_interactions: [],
        context_usage_refreshed: true,
      }
    } else if (path.includes('/claude/interactions/')) {
      value = {
        interaction: {
          id: 'claude interaction /?',
          session_id: 'session /?',
          thread_id: 'claude-thread',
          method: 'item/tool/requestApproval',
          params: {},
          created_at: '2026-08-05T00:00:00Z',
        },
      }
    } else if (path.endsWith('/cursor/runtime') || path.endsWith('/cursor/goal')) {
      value = {
        available: true,
        persisted_session: true,
        status: { type: 'idle' },
        features: { goals: true },
        goal: null,
        goal_starting: false,
        goal_clearing: false,
      }
    } else if (path.endsWith('/codex/goal')) {
      value = { goal: null, time_budget_seconds: null }
    } else if (path.endsWith('/codex/rollback')) {
      value = { accepted: true, thread: {} }
    } else if (path.endsWith('/codex/background-terminals')) {
      value = { supported: true, terminals: [] }
    } else if (path.endsWith('/codex/background-terminals/terminate')) {
      value = { terminated: true }
    } else if (path.endsWith('/codex/background-terminals/clean')) {
      value = { cleaned: true }
    }
    return Promise.resolve(new Response(JSON.stringify(value), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://auth-reject.example/api/')) {
    return Promise.resolve(new Response(JSON.stringify({ detail: 'Access token rejected' }), { status: 401, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://validation-detail.example/api/sessions?summary=true') {
    return Promise.resolve(new Response(JSON.stringify({
      detail: [{
        type: 'string_too_short',
        loc: ['query', 'q'],
        msg: 'String should have at least 2 characters',
        input: 'x',
        ctx: { min_length: 2 },
      }],
    }), { status: 422, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://workspace.example/api/sessions/session%20%2F%3F/workspace/file') {
    const body = JSON.parse(typeof init?.body === 'string' ? init.body : '{}') as { path?: string; content?: string; expected_revision?: string }
    return Promise.resolve(new Response(JSON.stringify({
      root: '/workspace',
      path: body.path,
      name: 'notes.md',
      content: body.content,
      revision: 'b'.repeat(64),
      size: new TextEncoder().encode(body.content ?? '').byteLength,
      mtime_ns: 42,
      writable: true,
      scope: 'workspace',
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://workspace.example/api/sessions/session%20%2F%3F/workspace/entry')) {
    const body = JSON.parse(typeof init?.body === 'string' ? init.body : '{}') as { path?: string; kind?: string; new_name?: string }
    const query = new URL(url).searchParams
    const path = body.path ?? query.get('path') ?? ''
    const name = body.new_name ?? path.split('/').at(-1) ?? ''
    return Promise.resolve(new Response(JSON.stringify(init?.method === 'DELETE'
      ? { root: '/workspace', path, kind: 'file', removed: true }
      : { root: '/workspace', ...(body.new_name ? { previous_path: path } : {}), entry: { name, path: body.new_name ? `notes/${name}` : path, kind: body.kind ?? 'file', revision: 'c'.repeat(64), writable: true } }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://working-directory.example/api/working-directories/complete?')) {
    return Promise.resolve(new Response(JSON.stringify({
      input: '/srv/pro',
      resolved_path: '/srv/pro',
      exists: false,
      base_path: '/srv',
      suggestions: [{ name: 'project one', path: '/srv/project one/' }],
      truncated: false,
      message: null,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url.startsWith('https://canvas.example/')) {
    const path = new URL(url).pathname
    if (path === '/api/canvas-runtime/vendor.js') {
      return Promise.resolve(new Response('window.vendor = 1; // not json', { status: 200, headers: { 'Content-Type': 'application/javascript' } }))
    }
    const value = path.endsWith('/state')
      ? { state: (JSON.parse(init?.body as string) as { state: unknown }).state }
      : path.endsWith('/canvases')
        ? { canvases: [{ name: 'budget v2', path: 'canvases/budget v2.canvas.tsx', revision: 2, size: 10, updated_at: 't' }], capability: { available: true } }
        : { name: 'budget v2', path: 'canvases/budget v2.canvas.tsx', revision: 2, updated_at: 't', source: 'export default () => null', javascript: 'var x = 1;', diagnostics: null, runtime_version: 'rt-1', state: { filter: 'all' } }
    return Promise.resolve(new Response(JSON.stringify(value), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }
  if (url === 'https://workspace-permission.example/api/sessions/session/workspace/file') {
    return Promise.resolve(new Response(JSON.stringify({
      detail: { code: 'workspace_permission_denied', message: 'Workspace file is read-only.' },
    }), { status: 403, headers: { 'Content-Type': 'application/json' } }))
  }
  return new Promise<Response>((_resolve, reject) => {
    const rejectAbort = () => reject(signal.reason ?? new Error('aborted'))
    if (signal.aborted) rejectAbort()
    else signal.addEventListener('abort', rejectAbort, { once: true })
  })
}) as typeof fetch

try {
  const reconfigured = new AgentServerClient('https://old.example/', 'old-token')
  const oldRequest = reconfigured.health()
  reconfigured.configure('https://new.example', 'new-token')
  await assertRejects(oldRequest, () => true, 'Reconfiguration should abort old HTTP requests')
  await reconfigured.health()
  assert(fetchRecords[0]?.url === 'https://old.example/api/health', 'Old request should capture its original URL')
  assert(fetchRecords[0]?.token === 'old-token', 'Old request should capture its original token')
  assert(fetchRecords[1]?.url === 'https://new.example/api/health', 'New request should use the replacement URL')
  assert(fetchRecords[1]?.token === 'new-token', 'New request should use the replacement token')
  reconfigured.dispose()

  const paging = new AgentServerClient('https://paging.example')
  await paging.sessionPage('session /?', {
    before: 91,
    limit: 80,
    tail: false,
    visible: false,
    compact: true,
  })
  const pagingRequest = fetchRecords.at(-1)
  assert(pagingRequest, 'Session paging should issue a request')
  const pagingURL = new URL(pagingRequest.url)
  assert(pagingURL.pathname === '/api/sessions/session%20%2F%3F', 'Session paging should encode the session ID')
  assert(pagingURL.searchParams.get('before') === '91', 'Session paging should preserve the older-page cursor')
  assert(pagingURL.searchParams.get('limit') === '80', 'Session paging should preserve the page limit')
  assert(pagingURL.searchParams.get('tail') === 'false', 'Session paging should preserve an explicit tail=false')
  assert(pagingURL.searchParams.get('visible') === 'false', 'Session paging should preserve an explicit visible=false')
  assert(pagingURL.searchParams.get('compact') === 'true', 'Compact session paging should opt into the compact server response')

  const diffClient = new AgentServerClient('https://diff.example')
  const boundedDiff = await diffClient.codeDiff('session', 'run')
  assert(boundedDiff.text.includes('+new'), 'Code diff should return the bounded review source')
  assert(boundedDiff.truncated, 'Partial content should report a truncated review')
  assert(fetchRecords.at(-1)?.range === 'bytes=0-524287', 'Code diff should bound the server response with an HTTP range')
  for (const origin of ['https://diff-oversized.example', 'https://diff-unbounded.example', 'https://diff-malformed.example']) {
    const rejectedDiff = await new AgentServerClient(origin).codeDiff('session', 'run')
    assert(rejectedDiff.text === '', `${origin} must not read an unproven response body`)
    assert(rejectedDiff.truncated, `${origin} must surface a bounded-preview warning`)
  }

  const canvasClient = new AgentServerClient('https://canvas.example', 'canvas-token')
  const canvasList = await canvasClient.listCanvases('chat /?')
  assert(fetchRecords.at(-1)?.url === 'https://canvas.example/api/sessions/chat%20%2F%3F/canvases', 'Canvas listing should encode the session id')
  assert(fetchRecords.at(-1)?.token === 'canvas-token', 'Canvas listing should carry the server token')
  assert(canvasList.canvases[0]?.name === 'budget v2', 'Canvas listing should return the server summaries')
  const canvasRecord = await canvasClient.getCanvas('chat /?', 'budget v2')
  assert(fetchRecords.at(-1)?.url === 'https://canvas.example/api/sessions/chat%20%2F%3F/canvases/budget%20v2?source=false', 'Canvas fetch should encode the canvas name and ask for the record without its source')
  assert(canvasRecord.javascript === 'var x = 1;' && canvasRecord.state.filter === 'all', 'Canvas fetch should return the compiled record with its state')
  const canvasSource = await canvasClient.getCanvasSource('chat /?', 'budget v2')
  assert(fetchRecords.at(-1)?.url === 'https://canvas.example/api/sessions/chat%20%2F%3F/canvases/budget%20v2/source', 'Canvas source should be read from the source route')
  assert(canvasSource.source === 'export default () => null' && canvasSource.revision === 2, 'Canvas source read should return the source with its revision')
  const savedState = await canvasClient.putCanvasState('chat /?', 'budget v2', { filter: 'open' })
  assert(fetchRecords.at(-1)?.method === 'PUT' && fetchRecords.at(-1)?.url === 'https://canvas.example/api/sessions/chat%20%2F%3F/canvases/budget%20v2/state', 'Canvas state should PUT to the state route')
  assert(fetchRecords.at(-1)?.body === '{"state":{"filter":"open"}}', 'Canvas state should be wrapped in a state object')
  assert(savedState.state.filter === 'open', 'Canvas state PUT should return the stored state')

  const subagentsClient = new AgentServerClient('https://subagents.example')
  const subagentSnapshot = await subagentsClient.subagents('chat /?')
  assert(fetchRecords.at(-1)?.url === 'https://subagents.example/api/sessions/chat%20%2F%3F/subagents?limit=64', 'Subagent snapshot should encode the session id and default to a 64-record page')
  assert(subagentSnapshot.active_count === 1 && subagentSnapshot.subagents[0]?.subagent_id === 'child-1', 'Subagent snapshot should return the server state records')
  await subagentsClient.subagents('chat /?', 8)
  assert(fetchRecords.at(-1)?.url.endsWith('/subagents?limit=8'), 'Subagent snapshot should pass an explicit limit')
  const vendor = await canvasClient.canvasRuntimeAsset('vendor.js')
  assert(fetchRecords.at(-1)?.url === 'https://canvas.example/api/canvas-runtime/vendor.js' && fetchRecords.at(-1)?.token === 'canvas-token', 'Runtime assets should come from the canvas-runtime route with the server token')
  assert(vendor === 'window.vendor = 1; // not json', 'Runtime assets should be returned as raw text')

  const semanticPage = await paging.sessionPage('session /?', {
    before: 91,
    limit: 80,
    pageMode: 'semantic',
  })
  const semanticRequest = fetchRecords.at(-1)
  assert(semanticRequest, 'Semantic session paging should issue a request')
  const semanticURL = new URL(semanticRequest.url)
  assert(semanticURL.searchParams.get('page_mode') === 'semantic', 'Semantic session paging should opt into logical server pages')
  assert(semanticURL.searchParams.get('compact') === null, 'Semantic session paging should not also request compact filtering')
  assert(semanticPage.has_more, 'Semantic paging should use the semantic omitted count')
  assert(semanticPage.before === null, 'Semantic paging should keep the raw event boundary separate from its cursor')
  assert(semanticPage.next_before === 77, 'Semantic paging should expose the server-provided next cursor')
  assert(semanticPage.next_semantic_before === 77, 'Semantic paging should preserve the explicit semantic cursor')
  assert(semanticPage.semantic_paging === true, 'Semantic paging should be marked authoritative only when the server returns semantic metadata')
  assert(semanticPage.semantic_item_count === 2 && semanticPage.semantic_total === 5, 'Semantic paging should expose server landmark counts')
  paging.dispose()

  const queueRun = new AgentServerClient('https://queue-run.example')
  const deferredRun = await queueRun.runQueuedNow('session /?', 'queued /?')
  assert(deferredRun.ok === false && deferredRun.deferred === true, 'Run now should preserve the server deferred outcome')
  assert(deferredRun.queued_id === 'queued /?' && deferredRun.remaining === 1, 'Run now should expose the authoritative queued item and remaining count')
  assert(deferredRun.message?.includes('remains queued'), 'Run now should expose the server action message')
  assert(fetchRecords.at(-1)?.url === 'https://queue-run.example/api/sessions/session%20%2F%3F/queue/queued%20%2F%3F/run-now', 'Run now should encode both IDs')
  assert(JSON.parse(fetchRecords.at(-1)?.body ?? '{}').accept_deferred_queue_response === true, 'Run now should explicitly negotiate the deferred queue contract')
  queueRun.dispose()

  const queueUncertain = new AgentServerClient('https://queue-uncertain.example')
  await assertRejects(
    queueUncertain.runQueuedNow('session /?', 'queued /?'),
    error => error instanceof ServerError
      && error.status === 409
      && (error.detail as { delivery_uncertain?: unknown } | undefined)?.delivery_uncertain === true
      && (error.detail as { retryable?: unknown } | undefined)?.retryable === false
      && error.message.includes('Do not retry automatically'),
    'Run now should preserve structured non-retryable delivery uncertainty',
  )
  queueUncertain.dispose()

  const ignoredSemantic = new AgentServerClient('https://paging-ignored.example')
  const ignoredSemanticPage = await ignoredSemantic.sessionPage('session /?', {
    before: 91,
    limit: 48,
    pageMode: 'semantic',
  })
  assert(ignoredSemanticPage.semantic_paging === false, 'A server that ignores page_mode must not be treated as semantic')
  assert(ignoredSemanticPage.has_more, 'An ignored semantic request should fall back to the raw omitted count')
  assert(ignoredSemanticPage.before === 75 && ignoredSemanticPage.next_before === 75, 'An ignored semantic request should expose a safe raw cursor')
  ignoredSemantic.dispose()

  const jobs = new AgentServerClient('https://jobs.example')
  const jobPage = await jobs.jobRuns('session /?', 'job /?', 91, 20)
  const jobRequest = fetchRecords.at(-1)
  assert(jobRequest, 'Scheduled-run history should issue a request')
  const jobURL = new URL(jobRequest.url)
  assert(jobURL.pathname === '/api/sessions/session%20%2F%3F/jobs/job%20%2F%3F/runs', 'Scheduled-run history should encode session and job IDs')
  assert(jobURL.searchParams.get('before_seq') === '91', 'Scheduled-run history should preserve its cursor')
  assert(jobURL.searchParams.get('limit') === '20', 'Scheduled-run history should preserve its page size')
  assert(jobPage.supported && jobPage.runs[0]?.result_text === 'Previous result', 'Scheduled-run history should expose a supported page')
  jobs.dispose()

  const jobRun = new AgentServerClient('https://job-run.example')
  const jobRunResult = await jobRun.runJob('job /?')
  const jobRunRequest = fetchRecords.at(-1)
  assert(jobRunRequest?.url === 'https://job-run.example/api/jobs/job%20%2F%3F/run', 'Scheduled Run now should encode the job ID')
  assert(jobRunRequest?.method === 'POST' && jobRunRequest.body === '{}', 'Scheduled Run now should use an empty POST body')
  assert(jobRunResult.deferred === true && jobRunResult.job?.manual_run_pending === true, 'Scheduled Run now should preserve the deferred server outcome')
  assert(jobRunResult.message?.includes('idle'), 'Scheduled Run now should expose inline status text')
  jobRun.dispose()

  const jobUpdate = new AgentServerClient('https://job-update.example')
  await jobUpdate.updateJob('job /?', { next_run_at: null, enabled: true })
  const jobUpdateRequest = fetchRecords.at(-1)
  assert(jobUpdateRequest?.url === 'https://job-update.example/api/jobs/job%20%2F%3F', 'Scheduled update should encode the job ID')
  assert(jobUpdateRequest?.method === 'PATCH', 'Scheduled update should use PATCH')
  const jobUpdateBody = JSON.parse(jobUpdateRequest?.body ?? '{}') as Record<string, unknown>
  assert(Object.prototype.hasOwnProperty.call(jobUpdateBody, 'next_run_at') && jobUpdateBody.next_run_at === null, 'Scheduled update must preserve an explicit null next-run reset on the wire')
  assert(jobUpdateBody.enabled === true, 'Scheduled reset must carry the legacy-compatible enable signal')
  jobUpdate.dispose()

  const serverUpdate = new AgentServerClient('https://server-update.example', 'update-token')
  const updateStatus = await serverUpdate.serverUpdateStatus()
  const updateStatusRequest = fetchRecords.at(-1)
  assert(updateStatusRequest?.url === 'https://server-update.example/api/admin/update', 'Managed update status should use the authoritative admin endpoint')
  assert(updateStatusRequest?.method === 'GET' && updateStatusRequest.token === 'update-token', 'Managed update status should use an authenticated GET')
  assert(updateStatus.phase === 'pending' && updateStatus.cancelable === true, 'Managed update status should preserve its pending cancellation state')
  assert(updateStatus.blocker_counts?.active_runs === 1, 'Managed update status should preserve blocker counts')
  const canceledUpdate = await serverUpdate.cancelServerUpdate('0123456789abcdef0123456789abcdef')
  const cancelUpdateRequest = fetchRecords.at(-1)
  assert(cancelUpdateRequest?.url === 'https://server-update.example/api/admin/update/cancel', 'Managed update cancellation should use the narrow cancel endpoint')
  assert(cancelUpdateRequest?.method === 'POST' && cancelUpdateRequest.token === 'update-token', 'Managed update cancellation should use an authenticated POST')
  assert(cancelUpdateRequest?.body === '{"schedule_id":"0123456789abcdef0123456789abcdef"}', 'Managed update cancellation should send only the exact schedule ID')
  assert(canceledUpdate.phase === 'available', 'Managed update cancellation should return the authoritative replacement status')
  serverUpdate.dispose()

  const updateRejections: ServerError[] = []
  const serverUpdateRace = new AgentServerClient('https://server-update-race.example', '', {
    onServerError: error => updateRejections.push(error),
  })
  await assertRejects(
    serverUpdateRace.cancelServerUpdate('0123456789abcdef0123456789abcdef'),
    error => error instanceof ServerError
      && error.status === 409
      && (error.detail as { code?: unknown } | undefined)?.code === 'server_update_changed'
      && error.message.includes('Refresh update status'),
    'Managed update cancellation should preserve structured compare-and-swap failures',
  )
  assert(updateRejections.length === 1, 'The active client should report structured server rejections to its workspace owner')
  assert((updateRejections[0]?.detail as { code?: unknown } | undefined)?.code === 'server_update_changed', 'The server rejection callback should preserve structured detail')
  serverUpdateRace.dispose()

  const trace = new AgentServerClient('https://trace.example')
  const tracePage = await trace.runTrace('session /?', 'run /?', 25, 12, 40)
  const traceRequest = fetchRecords.at(-1)
  assert(traceRequest, 'Trace detail should issue a request')
  const traceURL = new URL(traceRequest.url)
  assert(traceURL.pathname === '/api/sessions/session%20%2F%3F/runs/run%20%2F%3F/trace', 'Trace detail should encode session and run IDs')
  assert(traceURL.searchParams.get('anchor_seq') === '25', 'Trace detail should preserve its timeline anchor')
  assert(traceURL.searchParams.get('after_seq') === '12', 'Trace detail should preserve its forward cursor')
  assert(traceURL.searchParams.get('limit') === '40', 'Trace detail should preserve its page size')
  assert(tracePage.events[0]?.text === 'Checked the latest state', 'Trace detail should return reasoning events')
  assert(tracePage.has_more && tracePage.next_after === 18, 'Trace detail should expose its next-page cursor')
  trace.dispose()

  const unanchoredTrace = new AgentServerClient('https://trace.example')
  await unanchoredTrace.runTrace('session /?', 'run /?', 0, 0, 40)
  const unanchoredTraceRequest = fetchRecords.at(-1)
  assert(unanchoredTraceRequest, 'Unanchored trace detail should issue a request')
  const unanchoredTraceURL = new URL(unanchoredTraceRequest.url)
  assert(
    !unanchoredTraceURL.searchParams.has('anchor_seq'),
    'An unavailable trace anchor must be omitted so the server can select the latest run occurrence',
  )
  assert(unanchoredTraceURL.searchParams.get('after_seq') === '0', 'Unanchored trace detail should preserve its forward cursor')
  unanchoredTrace.dispose()

  const workingDirectory = new AgentServerClient('https://working-directory.example', 'working-directory-token')
  const directoryCompletion = await workingDirectory.completeWorkingDirectory('/srv/pro', 12)
  const directoryRequest = fetchRecords.at(-1)
  assert(directoryRequest, 'Working-directory completion should issue a request')
  const directoryURL = new URL(directoryRequest.url)
  assert(directoryURL.pathname === '/api/working-directories/complete', 'Working-directory completion should use the server-host folder endpoint')
  assert(directoryURL.searchParams.get('path') === '/srv/pro', 'Working-directory completion should preserve the requested server path')
  assert(directoryURL.searchParams.get('limit') === '12', 'Working-directory completion should preserve its bounded result limit')
  assert(directoryRequest.token === 'working-directory-token', 'Working-directory completion should use the authenticated active-server client')
  assert(directoryCompletion.suggestions[0]?.path === '/srv/project one/', 'Working-directory completion should preserve authoritative server paths')
  workingDirectory.dispose()

  const validationDetail = new AgentServerClient('https://validation-detail.example')
  await assertRejects(
    validationDetail.sessions(),
    error => error instanceof ServerError
      && error.status === 422
      && error.message === 'String should have at least 2 characters',
    'FastAPI validation arrays should become readable messages instead of raw JSON',
  )
  validationDetail.dispose()

  const workspace = new AgentServerClient('https://workspace.example', 'workspace-token')
  const expectedRevision = 'a'.repeat(64)
  const savedWorkspaceFile = await workspace.workspaceWriteFile('session /?', 'notes / draft.md', '# Updated\n', expectedRevision)
  const workspaceWriteRequest = fetchRecords.at(-1)
  assert(workspaceWriteRequest, 'Workspace save should issue a request')
  assert(workspaceWriteRequest.url === 'https://workspace.example/api/sessions/session%20%2F%3F/workspace/file', 'Workspace save should encode the session ID')
  assert(workspaceWriteRequest.method === 'PUT', 'Workspace save should use PUT')
  assert(workspaceWriteRequest.token === 'workspace-token', 'Workspace save should authenticate through the validated client')
  assert(JSON.stringify(JSON.parse(workspaceWriteRequest.body ?? '{}')) === JSON.stringify({ path: 'notes / draft.md', content: '# Updated\n', expected_revision: expectedRevision }), 'Workspace save should send the path, content, and content revision exactly')
  assert(savedWorkspaceFile.path === 'notes / draft.md' && savedWorkspaceFile.revision === 'b'.repeat(64), 'Workspace save should return the authoritative file and new content revision')
  const createdWorkspaceEntry = await workspace.workspaceCreateEntry('session /?', 'notes/New File.ts', 'file')
  const createWorkspaceRequest = fetchRecords.at(-1)
  assert(createWorkspaceRequest?.method === 'POST', 'Workspace create should use POST')
  assert(JSON.stringify(JSON.parse(createWorkspaceRequest.body ?? '{}')) === JSON.stringify({ path: 'notes/New File.ts', kind: 'file' }), 'Workspace create should preserve its path and kind')
  assert(createdWorkspaceEntry.entry.path === 'notes/New File.ts', 'Workspace create should return its new entry')
  const renamedWorkspaceEntry = await workspace.workspaceRenameEntry('session /?', 'notes/New File.ts', 'Renamed.ts', 'c'.repeat(64))
  const renameWorkspaceRequest = fetchRecords.at(-1)
  assert(renameWorkspaceRequest?.method === 'PATCH', 'Workspace rename should use PATCH')
  assert(JSON.stringify(JSON.parse(renameWorkspaceRequest.body ?? '{}')) === JSON.stringify({ path: 'notes/New File.ts', new_name: 'Renamed.ts', expected_revision: 'c'.repeat(64) }), 'Workspace rename should require the current revision')
  assert(renamedWorkspaceEntry.previous_path === 'notes/New File.ts', 'Workspace rename should return its previous path')
  const removedWorkspaceEntry = await workspace.workspaceRemoveEntry('session /?', 'notes/Renamed.ts', 'd'.repeat(64))
  const removeWorkspaceRequest = fetchRecords.at(-1)
  assert(removeWorkspaceRequest?.method === 'DELETE', 'Workspace removal should use DELETE')
  const removeWorkspaceURL = new URL(removeWorkspaceRequest.url)
  assert(removeWorkspaceURL.searchParams.get('path') === 'notes/Renamed.ts', 'Workspace removal should encode its path')
  assert(removeWorkspaceURL.searchParams.get('expected_revision') === 'd'.repeat(64), 'Workspace removal should require the current revision')
  assert(removeWorkspaceURL.searchParams.get('recursive') === 'false', 'Workspace file removal should not recurse by default')
  assert(removedWorkspaceEntry.removed, 'Workspace removal should return server confirmation')
  workspace.dispose()

  const permissionFailures: Array<ServerError | WebSocketConnectionError> = []
  const workspacePermission = new AgentServerClient(
    'https://workspace-permission.example',
    'workspace-token',
    { requireValidation: true, onAuthorizationFailure: error => permissionFailures.push(error) },
  )
  workspacePermission.markValidated()
  await assertRejects(
    workspacePermission.workspaceWriteFile('session', 'notes.md', 'new content', expectedRevision),
    error => error instanceof ServerError && error.status === 403 && (error.detail as { code?: string })?.code === 'workspace_permission_denied',
    'Workspace permission failures should preserve their structured server error',
  )
  assert(workspacePermission.isValidated, 'A workspace 403 must not revoke the authenticated client')
  assert(permissionFailures.length === 0, 'A workspace 403 must not report a bearer-token failure')
  workspacePermission.dispose()

  const codex = new AgentServerClient('https://codex.example', 'codex-token')
  const codexFetchStart = fetchRecords.length
  await codex.createSession({
    title: 'Codex',
    folder: '',
    cwd: '/workspace',
    backend: 'codex',
    system_prompt: 'Stay focused.',
  })
  const createBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(createBody.system_prompt === 'Stay focused.', 'Session creation should send the system prompt')
  for (const field of ['codex_approval_policy', 'codex_sandbox_mode', 'codex_permission_profile', 'codex_approvals_reviewer', 'claude_permission_mode', 'cursor_permission_mode']) {
    assert(!Object.hasOwn(createBody, field), `Session creation must leave ${field} to the server (full access is the default)`)
  }
  assert(createBody.provider_jobs_access === null, 'The server should own an omitted provider jobs access default')

  await codex.createSession({
    title: 'Restricted Codex',
    folder: '',
    cwd: '/workspace',
    backend: 'codex',
    provider_jobs_access: 'read_only',
  })
  const explicitCreateBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(explicitCreateBody.provider_jobs_access === 'read_only', 'Session creation must serialize explicit provider jobs access')

  await codex.sendTurn('session /?', 'Default-safe turn', [])
  const defaultTurnBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(!Object.hasOwn(defaultTurnBody, 'client_capabilities'), 'Turns must not opt into interactive Codex requests by default')
  await codex.sendTurn('session /?', 'Interactive turn', [], null, null, ['codex_interactive_v1'])
  const interactiveTurnBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(
    Array.isArray(interactiveTurnBody.client_capabilities)
      && interactiveTurnBody.client_capabilities[0] === 'codex_interactive_v1',
    'Callers should be able to opt into the Codex interactive capability explicitly',
  )
  await codex.sendTurn('session /?', 'Claude SDK turn', [], null, null, ['claude_sdk_interactive_v1'])
  const claudeTurnBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(
    Array.isArray(claudeTurnBody.client_capabilities)
      && claudeTurnBody.client_capabilities[0] === 'claude_sdk_interactive_v1',
    'Callers should be able to opt into the Claude Agent SDK capability explicitly',
  )
  await codex.sendTurn('session /?', '/pdf summarize', [], null, null, ['claude_sdk_interactive_v1'], [], [], { id: 'cmd-1', revision: 'rev-1' })
  const skillTurnBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(
    JSON.stringify(skillTurnBody.skill_selection) === JSON.stringify({ id: 'cmd-1', revision: 'rev-1' }),
    'A palette selection must travel as the opaque skill_selection {id, revision}',
  )
  assert(!Object.hasOwn(claudeTurnBody, 'skill_selection'), 'Turns without a selection must omit skill_selection')
  await codex.providerCommands('session /?')
  assert(fetchRecords.at(-1)?.url === 'https://codex.example/api/sessions/session%20%2F%3F/provider-commands?refresh=false', 'Provider commands read the session-scoped inventory route')
  await codex.providerCommands('session /?', true)
  assert(fetchRecords.at(-1)?.url.endsWith('/provider-commands?refresh=true'), 'A forced refresh must be passed to the server')
  await codex.setClaudeGoal('session /?', 'tests pass')
  assert(fetchRecords.at(-1)?.method === 'PUT' && fetchRecords.at(-1)?.url.endsWith('/claude/goal') && JSON.parse(fetchRecords.at(-1)?.body ?? '{}').condition === 'tests pass', 'Claude goals use PUT /claude/goal with the condition')
  await codex.clearClaudeGoal('session /?')
  assert(fetchRecords.at(-1)?.method === 'DELETE' && fetchRecords.at(-1)?.url.endsWith('/claude/goal'), 'Clearing a Claude goal uses DELETE /claude/goal')
  await codex.setGeminiGoal('session /?', 'tests pass')
  assert(fetchRecords.at(-1)?.method === 'PUT' && fetchRecords.at(-1)?.url === 'https://codex.example/api/sessions/session%20%2F%3F/gemini/goal' && JSON.parse(fetchRecords.at(-1)?.body ?? '{}').objective === 'tests pass', 'Antigravity goals use PUT /gemini/goal with the objective')
  await codex.clearGeminiGoal('session /?')
  assert(fetchRecords.at(-1)?.method === 'DELETE' && fetchRecords.at(-1)?.url.endsWith('/gemini/goal'), 'Clearing an Antigravity goal uses DELETE /gemini/goal')
  const cursorRuntime = await codex.cursorRuntime('session /?')
  assert(
    cursorRuntime.features?.goals === true
      && fetchRecords.at(-1)?.method === 'GET'
      && fetchRecords.at(-1)?.url === 'https://codex.example/api/sessions/session%20%2F%3F/cursor/runtime',
    'Cursor runtime reads GET /cursor/runtime',
  )
  await codex.setCursorGoal('session /?', { objective: 'tests pass', action: 'start' })
  assert(
    fetchRecords.at(-1)?.method === 'PUT'
      && fetchRecords.at(-1)?.url === 'https://codex.example/api/sessions/session%20%2F%3F/cursor/goal'
      && JSON.stringify(JSON.parse(fetchRecords.at(-1)?.body ?? '{}')) === JSON.stringify({ objective: 'tests pass', action: 'start' }),
    'Starting a Cursor goal uses PUT /cursor/goal with objective and action',
  )
  await codex.setCursorGoal('session /?', { action: 'continue' })
  assert(
    fetchRecords.at(-1)?.method === 'PUT'
      && JSON.stringify(JSON.parse(fetchRecords.at(-1)?.body ?? '{}')) === JSON.stringify({ action: 'continue' }),
    'Continuing a Cursor goal sends action=continue to PUT /cursor/goal',
  )
  await codex.setCursorGoal('session /?', { action: 'resume' })
  assert(
    fetchRecords.at(-1)?.method === 'PUT'
      && JSON.stringify(JSON.parse(fetchRecords.at(-1)?.body ?? '{}')) === JSON.stringify({ action: 'resume' }),
    'Resuming a Cursor goal sends action=resume to PUT /cursor/goal',
  )
  await codex.clearCursorGoal('session /?')
  assert(fetchRecords.at(-1)?.method === 'DELETE' && fetchRecords.at(-1)?.url.endsWith('/cursor/goal'), 'Clearing a Cursor goal uses DELETE /cursor/goal')
  const chatReference = {
    session_id: 'target',
    display_title_snapshot: 'Target',
    source_text_start: 4,
    source_text_end: 11,
    action: 'request_reply' as const,
  }
  await codex.sendTurn(
    'session /?',
    'Ask @Target',
    [],
    null,
    null,
    ['codex_interactive_v1', 'cross_chat_handoffs_v1', 'cross_chat_handoffs_v2'],
    [chatReference],
  )
  const crossChatTurnBody = JSON.parse(fetchRecords.at(-1)?.body ?? '{}') as Record<string, unknown>
  assert(
    JSON.stringify(crossChatTurnBody.chat_references) === JSON.stringify([chatReference]),
    'Turns should forward structured cross-chat references unchanged',
  )
  await codex.updateQueued(
    'session /?',
    'queued /?',
    'Ask @Target',
    [chatReference],
    ['codex_interactive_v1', 'cross_chat_handoffs_v1', 'cross_chat_handoffs_v2'],
  )
  const queuedEditRequest = fetchRecords.at(-1)
  const queuedEditBody = JSON.parse(queuedEditRequest?.body ?? '{}') as Record<string, unknown>
  assert(
    queuedEditRequest?.url === 'https://codex.example/api/sessions/session%20%2F%3F/queue/queued%20%2F%3F',
    'Queued reference edits should encode both IDs',
  )
  assert(
    JSON.stringify(queuedEditBody.chat_references) === JSON.stringify([chatReference])
      && Array.isArray(queuedEditBody.client_capabilities)
      && queuedEditBody.client_capabilities.includes('cross_chat_handoffs_v2'),
    'Queued edits should preserve structured references with refreshed v2 capability authority',
  )
  assert((await codex.crossChatHandoff('handoff /?')).body === 'Check this', 'Handoff details should unwrap the authenticated response')
  assert((await codex.cancelCrossChatHandoff('handoff /?')).status === 'cancelled', 'Handoff cancellation should unwrap the summary')
  assert((await codex.crossChatExchange('exchange /?')).status === 'active', 'Exchange details should unwrap the authenticated response')
  assert((await codex.cancelCrossChatExchange('exchange /?')).status === 'cancelled', 'Exchange cancellation should unwrap the full exchange')
  await codex.skipQueuedCrossChatDelivery('session /?', 'queued /?', {
    cross_chat_exchange_id: 'exchange /?',
    cross_chat_exchange_leg_id: 'leg /?',
  })
  const exactSkipRequest = fetchRecords.at(-1)
  assert(exactSkipRequest?.url === 'https://codex.example/api/sessions/session%20%2F%3F/queue/queued%20%2F%3F/skip-cross-chat-delivery', 'Exact delivery skip should encode both queue identifiers')
  assert(JSON.parse(exactSkipRequest?.body ?? '{}').cross_chat_exchange_leg_id === 'leg /?', 'Exact delivery skip should bind the exchange leg identity')
  await codex.teamNetworkGet('/api/team-hub-server', '/v1/server-session')
  const teamNetworkGetRequest = fetchRecords.at(-1)
  assert(teamNetworkGetRequest?.url === 'https://codex.example/api/team-hub-server/v1/server-session', 'Team Network should stay on the authenticated AgentsServer proxy')
  assert(teamNetworkGetRequest?.teamNetworkToken === 'codex-token', 'Team Network proxy calls should use the exact AgentsDock control-token header')
  assert(teamNetworkGetRequest?.token === null && teamNetworkGetRequest.authorization === null, 'Team Network proxy calls should not mix legacy or Hub authorization headers into the control-token lane')
  await codex.teamNetworkPost('/api/team-hub-server', '/v1/teams/team/network/messages', { body: 'hello' })
  const teamNetworkPostRequest = fetchRecords.at(-1)
  assert(teamNetworkPostRequest?.teamNetworkToken === 'codex-token' && teamNetworkPostRequest.token === null && teamNetworkPostRequest.authorization === null, 'Team Network mutations should use only the exact AgentsDock control-token header')
  assert(teamNetworkPostRequest?.method === 'POST' && teamNetworkPostRequest.body === '{"body":"hello"}', 'Team Network mutations should preserve their JSON request body')
  assertThrows(() => { void codex.teamNetworkGet('https://hub.invalid', '/v1/teams') }, error => error instanceof Error && /Invalid Teamspace proxy route/.test(error.message), 'Team Network should reject direct Hub URLs')

  const stopResult = await codex.stopTurn('session /?')
  assert(stopResult.stopped === false, 'Stop acknowledgements must preserve an unfinished native interrupt')
  assert(stopResult.pending === true && stopResult.deferred === true, 'Stop acknowledgements must preserve retryable pending fields')
  assert(stopResult.message === 'The native interrupt is still pending.', 'Stop acknowledgements must preserve server guidance')

  const reloadResult = await codex.reloadProvider('session /?')
  assert(reloadResult.reloaded === true, 'Provider reload should return the structured server result')
  assert(reloadResult.session.backend_locked === true, 'Provider reload should preserve additive session contract fields')
  const reloadRequest = fetchRecords.at(-1)
  assert(reloadRequest?.url === 'https://codex.example/api/sessions/session%20%2F%3F/provider/reload', 'Provider reload should encode the session ID')
  assert(reloadRequest.method === 'POST' && reloadRequest.body === '{}', 'Provider reload should POST an explicit empty object')

  await codex.codexRuntime('session /?')
  await codex.resolveCodexInteraction('session /?', 'interaction /?', { decision: 'accept' })
  const claudeRuntime = await codex.claudeRuntime('session /?')
  assert(claudeRuntime.transport === 'agent-sdk', 'Claude runtime should return the server transport snapshot')
  const claudeMcp = await codex.claudeMcp('session /?')
  assert(claudeMcp.generation === 'claudemcp_opaque', 'Claude MCP status should preserve its opaque generation token')
  assert(claudeMcp.servers[0]?.name === 'calendar', 'Claude MCP status should preserve the display-safe server list')
  const disabledClaudeMcp = await codex.controlClaudeMcp('session /?', {
    version: 1,
    action: 'disable',
    server_name: 'calendar',
    expected_generation: claudeMcp.generation ?? '',
  })
  assert(disabledClaudeMcp.servers[0]?.enabled === false, 'Claude MCP control should return the refreshed snapshot')
  const mcpControlRequest = fetchRecords.at(-1)
  assert(mcpControlRequest?.url === 'https://codex.example/api/sessions/session%20%2F%3F/claude/mcp', 'Claude MCP control should encode the session ID')
  assert(mcpControlRequest.method === 'POST', 'Claude MCP control should use POST')
  assert(JSON.stringify(JSON.parse(mcpControlRequest.body ?? '{}')) === JSON.stringify({
    version: 1,
    action: 'disable',
    server_name: 'calendar',
    expected_generation: 'claudemcp_opaque',
  }), 'Claude MCP control should echo the exact opaque generation and action')
  const refreshedClaudeRuntime = await codex.refreshClaudeContextUsage('session /?')
  assert(refreshedClaudeRuntime.context_usage_refreshed === true, 'Claude context refresh should return the sampled runtime snapshot')
  const contextRefreshRequest = fetchRecords.at(-1)
  assert(
    contextRefreshRequest?.url === 'https://codex.example/api/sessions/session%20%2F%3F/claude/context-usage/refresh',
    'Claude context refresh should encode the session ID in its dedicated endpoint',
  )
  assert(contextRefreshRequest.method === 'POST', 'Claude context refresh should use POST')
  assert(contextRefreshRequest.body === '{}', 'Claude context refresh should send an explicit empty JSON object')
  assert(contextRefreshRequest.token === 'codex-token', 'Claude context refresh should use the authenticated client')
  const claudeInteraction = await codex.resolveClaudeInteraction(
    'session /?',
    'claude interaction /?',
    { decision: 'accept' },
  )
  assert(claudeInteraction.id === 'claude interaction /?', 'Claude interaction resolution should unwrap the interaction')
  await codex.codexGoal('session /?')
  await codex.setCodexGoal('session /?', { objective: 'Ship parity', time_budget_seconds: 900 })
  await codex.clearCodexGoal('session /?')
  const serverGoals = await codex.codexServerGoals()
  assert(serverGoals.enabled && serverGoals.configurable, 'Server goal settings should return their capability and confirmed state')
  const serverGoalsRead = fetchRecords.at(-1)
  assert(serverGoalsRead?.url === 'https://codex.example/api/admin/codex/goals' && serverGoalsRead.method === 'GET', 'Server goals should use the dedicated GET endpoint')
  assert(serverGoalsRead.teamNetworkToken === 'codex-token' && serverGoalsRead.token === null, 'Server goal reads should use only the modern authenticated header')
  const disabledServerGoals = await codex.setCodexServerGoals(false)
  assert(disabledServerGoals.enabled === false, 'Server goal settings should apply the confirmed response, including disabled state')
  const serverGoalsWrite = fetchRecords.at(-1)
  assert(serverGoalsWrite?.url === 'https://codex.example/api/admin/codex/goals' && serverGoalsWrite.method === 'PUT', 'Server goals should use the dedicated PUT endpoint')
  assert(serverGoalsWrite.teamNetworkToken === 'codex-token' && serverGoalsWrite.token === null, 'Server goal writes should use only the modern authenticated header')
  assert(serverGoalsWrite.body === '{"enabled":false}', 'Server goal writes should send only the requested configuration')
  await codex.compactCodexThread('session /?')
  await codex.rollbackCodexThread('session /?', { num_turns: 2, confirmed: true })
  await codex.reviewCodexThread('session /?', { target: { type: 'uncommittedChanges' } })
  await codex.shellCodexThread('session /?', { command: 'git status --short', confirmed: true })
  await codex.codexBackgroundTerminals('session /?')
  assert(
    await codex.terminateCodexBackgroundTerminal('session /?', {
      process_id: 'process /?',
      confirmed: true,
    }),
    'Codex terminal termination should unwrap the server result',
  )
  assert(
    await codex.cleanCodexBackgroundTerminals('session /?', { confirmed: true }),
    'Codex terminal cleanup should unwrap the server result',
  )
  const codexRequests = fetchRecords.slice(codexFetchStart)
  assert(codexRequests.every(record => (
    record.teamNetworkToken === 'codex-token'
      ? record.token === null
      : record.token === 'codex-token' && record.teamNetworkToken === null
  )), 'Every endpoint should use exactly its expected authenticated request lane')
  assert(
    codexRequests.some(record => record.method === 'PUT' && new URL(record.url).pathname.endsWith('/codex/goal')),
    'Setting a Codex goal should use the authenticated PUT endpoint',
  )
  assert(
    codexRequests.some(record => new URL(record.url).pathname.includes('/interactions/interaction%20%2F%3F/resolve')),
    'Codex interaction IDs should be encoded in endpoint paths',
  )
  assert(
    codexRequests.some(record => new URL(record.url).pathname.endsWith('/claude/runtime')),
    'Claude runtime should use the authenticated per-session endpoint',
  )
  assert(
    codexRequests.some(record => {
      const path = new URL(record.url).pathname
      if (!path.includes('/claude/interactions/claude%20interaction%20%2F%3F/resolve')) return false
      return JSON.stringify(JSON.parse(record.body ?? '{}')) === JSON.stringify({ response: { decision: 'accept' } })
    }),
    'Claude interaction IDs should be encoded and responses should use the server envelope',
  )
  assert(
    codexRequests.some(record => {
      if (!record.url.endsWith('/codex/background-terminals/terminate')) return false
      const body = JSON.parse(record.body ?? '{}') as { process_id?: string; confirmed?: boolean }
      return body.process_id === 'process /?' && body.confirmed === true
    }),
    'Background-terminal termination should send the opaque process ID and explicit confirmation',
  )
  assert(
    codexRequests.some(record => {
      if (!record.url.endsWith('/codex/rollback')) return false
      const body = JSON.parse(record.body ?? '{}') as { num_turns?: number; confirmed?: boolean }
      return body.num_turns === 2 && body.confirmed === true
    }),
    'Codex rollback should send the server-required explicit confirmation',
  )
  assert(
    codexRequests.some(record => {
      if (!record.url.endsWith('/codex/background-terminals/clean')) return false
      return (JSON.parse(record.body ?? '{}') as { confirmed?: boolean }).confirmed === true
    }),
    'Stopping all Codex background terminals should send explicit confirmation',
  )
  codex.dispose()

  const disposed = new AgentServerClient('https://dispose.example', 'dispose-token')
  const pendingRequest = disposed.health()
  disposed.dispose()
  await assertRejects(
    pendingRequest,
    error => error instanceof AgentServerClientDisposedError,
    'Disposal should reject outstanding HTTP requests with a disposal error',
  )
  await assertRejects(
    disposed.health(),
    error => error instanceof AgentServerClientDisposedError,
    'Disposed clients should reject new HTTP requests',
  )
  assertThrows(
    () => disposed.url('/api/health'),
    error => error instanceof AgentServerClientDisposedError,
    'Disposed clients should reject synchronous URL work',
  )

  const combined = new AgentServerClient('https://signals.example')
  const internals = combined as unknown as {
    captureScope(): { signal: AbortSignal }
    fetchWithTimeout(url: string, init: RequestInit, timeoutMs: number, scopeSignal: AbortSignal): Promise<Response>
  }
  const callerController = new AbortController()
  const callerRequest = internals.fetchWithTimeout(
    'https://signals.example/caller',
    { signal: callerController.signal },
    30_000,
    internals.captureScope().signal,
  )
  callerController.abort(new Error('caller cancelled'))
  await assertRejects(
    callerRequest,
    error => error instanceof Error && error.message === 'caller cancelled',
    'Caller abort signals should be preserved by the combined request signal',
  )
  await assertRejects(
    internals.fetchWithTimeout('https://signals.example/timeout', {}, 1, internals.captureScope().signal),
    error => error instanceof Error && error.name === 'AbortError',
    'Request timeout should remain active alongside client and caller signals',
  )
  assert(!combined.isDisposed, 'Caller cancellation and timeout should not dispose the client')
  combined.dispose()

  const validationClient = new AgentServerClient(
    'https://validation.example',
    'validation-token',
    { requireValidation: true },
  )
  assert(!validationClient.isValidated, 'Validation-required clients should begin health-only')
  const health = await validationClient.health()
  assert(health.server_identity === 'validated-server', 'Health should remain available before validation')
  const fetchesAfterHealth = fetchRecords.length
  const blockedHTTPCalls: Array<[string, () => unknown]> = [
    ['runtime catalog', () => validationClient.runtimeCatalog()],
    ['sessions', () => validationClient.sessions()],
    ['jobs', () => validationClient.jobs()],
    ['create session', () => validationClient.createSession({} as never)],
    ['update session', () => validationClient.updateSession('session', {})],
    ['reload provider', () => validationClient.reloadProvider('session')],
    ['delete session', () => validationClient.deleteSession('session')],
    ['fork session', () => validationClient.forkSession('session')],
    ['reorder session', () => validationClient.reorderSession('session', 'target', 'after')],
    ['mark read', () => validationClient.markRead('session')],
    ['mark unread', () => validationClient.markUnread('session')],
    ['session page', () => validationClient.sessionPage('session')],
    ['timeline index', () => validationClient.timelineIndex('session')],
    ['code diff', () => validationClient.codeDiff('session', 'run')],
    ['timeline search', () => validationClient.searchTimeline('session', 'query')],
    ['session search', () => validationClient.searchSessions('query')],
    ['send turn', () => validationClient.sendTurn('session', 'prompt', [])],
    ['stop turn', () => validationClient.stopTurn('session')],
    ['Codex runtime', () => validationClient.codexRuntime('session')],
    ['Claude runtime', () => validationClient.claudeRuntime('session')],
    ['Cursor runtime', () => validationClient.cursorRuntime('session')],
    ['set Cursor goal', () => validationClient.setCursorGoal('session', { objective: 'ship', action: 'start' })],
    ['clear Cursor goal', () => validationClient.clearCursorGoal('session')],
    ['Claude MCP status', () => validationClient.claudeMcp('session')],
    ['Claude MCP control', () => validationClient.controlClaudeMcp('session', { version: 1, action: 'reconnect', server_name: 'calendar', expected_generation: 'generation' })],
    ['refresh Claude context usage', () => validationClient.refreshClaudeContextUsage('session')],
    ['resolve Codex interaction', () => validationClient.resolveCodexInteraction('session', 'interaction', {})],
    ['Codex goal', () => validationClient.codexGoal('session')],
    ['set Codex goal', () => validationClient.setCodexGoal('session', {})],
    ['clear Codex goal', () => validationClient.clearCodexGoal('session')],
    ['server Codex goals', () => validationClient.codexServerGoals()],
    ['set server Codex goals', () => validationClient.setCodexServerGoals(false)],
    ['compact Codex thread', () => validationClient.compactCodexThread('session')],
    ['rollback Codex thread', () => validationClient.rollbackCodexThread('session', { num_turns: 1, confirmed: true })],
    ['review Codex thread', () => validationClient.reviewCodexThread('session', { target: { type: 'uncommittedChanges' } })],
    ['Codex shell command', () => validationClient.shellCodexThread('session', { command: 'pwd', confirmed: true })],
    ['Codex background terminals', () => validationClient.codexBackgroundTerminals('session')],
    ['terminate Codex background terminal', () => validationClient.terminateCodexBackgroundTerminal('session', { process_id: 'process', confirmed: true })],
    ['clean Codex background terminals', () => validationClient.cleanCodexBackgroundTerminals('session', { confirmed: true })],
    ['queue', () => validationClient.queue('session')],
    ['subagents', () => validationClient.subagents('session')],
    ['update queued turn', () => validationClient.updateQueued('session', 'queued', 'prompt')],
    ['cross-chat handoff', () => validationClient.crossChatHandoff('handoff')],
    ['cancel cross-chat handoff', () => validationClient.cancelCrossChatHandoff('handoff')],
    ['cross-chat exchange', () => validationClient.crossChatExchange('exchange')],
    ['cancel cross-chat exchange', () => validationClient.cancelCrossChatExchange('exchange')],
    ['skip exact queued cross-chat delivery', () => validationClient.skipQueuedCrossChatDelivery('session', 'queued', { cross_chat_exchange_id: 'exchange', cross_chat_exchange_leg_id: 'leg' })],
    ['Team Network get', () => validationClient.teamNetworkGet('/api/team-hub-server', '/v1/server-session')],
    ['Team Network post', () => validationClient.teamNetworkPost('/api/team-hub-server', '/v1/teams/team/network/messages', {})],
    ['remove queued turn', () => validationClient.removeQueued('session', 'queued')],
    ['move queued turn', () => validationClient.moveQueued('session', 'queued', 'up')],
    ['run queued turn', () => validationClient.runQueuedNow('session', 'queued')],
    ['create job', () => validationClient.createJob({} as never)],
    ['update job', () => validationClient.updateJob('job', {} as never)],
    ['delete job', () => validationClient.deleteJob('job')],
    ['run job', () => validationClient.runJob('job')],
    ['files', () => validationClient.files('session')],
    ['workspace file write', () => validationClient.workspaceWriteFile('session', 'notes.md', 'content', 'a'.repeat(64))],
    ['upload', () => validationClient.upload('session', {} as never)],
    ['processes', () => validationClient.processes('session')],
    ['process log', () => validationClient.processLog('session', '/tmp/log')],
    ['tmux panes', () => validationClient.tmux('session')],
    ['tmux capture', () => validationClient.captureTmux('session', 'pane')],
    ['terminal windows', () => validationClient.terminalWindows('session')],
    ['terminal action', () => validationClient.terminalAction('session', 'new-window')],
    ['delete terminal', () => validationClient.deleteTerminal('session')],
    ['preview digest', () => validationClient.previewDigest('source', 'target', 'normal', '')],
    ['send digest', () => validationClient.sendDigest('source', 'target', 'normal', '')],
  ]
  for (const [name, action] of blockedHTTPCalls) {
    await assertRejects(
      Promise.resolve().then(action),
      error => error instanceof AgentServerClientUnvalidatedError,
      `Unvalidated clients should reject ${name}`,
    )
  }
  assert(fetchRecords.length === fetchesAfterHealth, 'Blocked HTTP calls must not reach fetch')
  for (const [name, action] of [
    ['URL access', () => validationClient.url('/api/sessions')],
    ['file URL access', () => validationClient.fileURL('chat', 'file')],
    ['auth header access', () => validationClient.authHeaders()],
    ['timeline stream', () => validationClient.stream('session', 0, { onEvent: () => undefined, onState: () => undefined })],
  ] satisfies Array<[string, () => unknown]>) {
    assertThrows(
      action,
      error => error instanceof AgentServerClientUnvalidatedError,
      `Unvalidated clients should reject ${name}`,
    )
  }
  validationClient.markValidated()
  assert(validationClient.isValidated, 'markValidated should unlock a validation-required client')
  assert(validationClient.fileURL('chat', 'file') === 'https://validation.example/api/sessions/chat/files/file', 'Validated clients should expose scoped file URLs')
  assert(validationClient.authHeaders()['X-ZenithDock-Token'] === 'validation-token', 'Validated clients should expose their auth header')
  const summarySessions = await validationClient.sessions()
  assert(fetchRecords.at(-1)?.url === 'https://validation.example/api/sessions?summary=true', 'The chat list must request the summary projection like the desktop client')
  assert(summarySessions.length === 2, 'Validated clients should allow non-health HTTP requests')
  assert(summarySessions[0]?.emergency_alert === null && summarySessions[0]?.unacknowledged_emergency_count === 0, 'A summary row without emergency keys must carry the explicit cleared tombstone')
  assert(summarySessions[1]?.emergency_alert?.id === 'alert-1' && summarySessions[1]?.unacknowledged_emergency_count === 1, 'A summary row with an active alert must keep it')
  validationClient.configure('https://revoke.example', 'revoke-token')
  validationClient.markValidated()
  const pendingRevocationRequest = validationClient.sessions()
  validationClient.revokeValidation()
  assert(!validationClient.isValidated, 'Revocation should return validation-required clients to health-only mode')
  await assertRejects(
    pendingRevocationRequest,
    error => error instanceof AgentServerClientUnvalidatedError,
    'Revocation should abort authenticated HTTP requests with an unvalidated error',
  )
  validationClient.revokeValidation()
  assert(!validationClient.isValidated, 'Repeated revocation should be idempotent')
  const healthAfterRevocation = await validationClient.health()
  assert(healthAfterRevocation.server_identity === 'revoke-server', 'Health should remain available after revocation')
  validationClient.markValidated()
  validationClient.configure('https://validation.example', 'validation-token')
  validationClient.markValidated()
  validationClient.configure('https://validation-next.example', 'next-token')
  assert(!validationClient.isValidated, 'Changing a validation-required client connection should revoke validation')
  assertThrows(
    () => validationClient.url('/api/sessions'),
    error => error instanceof AgentServerClientUnvalidatedError,
    'Reconfigured validation-required clients should return to health-only mode',
  )
  validationClient.dispose()
  assertThrows(
    () => validationClient.revokeValidation(),
    error => error instanceof AgentServerClientDisposedError,
    'Disposed validation-required clients should reject revocation',
  )
  assertThrows(
    () => validationClient.markValidated(),
    error => error instanceof AgentServerClientDisposedError,
    'Disposal should take precedence over validation state',
  )
  await assertRejects(
    validationClient.health(),
    error => error instanceof AgentServerClientDisposedError,
    'Disposed health-only clients should reject health checks',
  )

  const authorizationFailures: Array<ServerError | WebSocketConnectionError> = []
  const authenticationClient = new AgentServerClient(
    'https://auth-reject.example',
    'expired-token',
    { requireValidation: true, onAuthorizationFailure: error => authorizationFailures.push(error) },
  )
  const initialAuthenticationRevision = authenticationClient.validationRevision
  authenticationClient.markValidated()
  const validatedAuthenticationRevision = authenticationClient.validationRevision
  assert(validatedAuthenticationRevision === initialAuthenticationRevision, 'Successful validation should preserve the invalidation epoch')
  await assertRejects(
    authenticationClient.sessions(),
    error => {
      assert(!authenticationClient.isValidated, 'An authenticated 401 must revoke validation before the request rejects')
      assert(authorizationFailures.length === 1, 'An authenticated 401 must notify its owner before the request rejects')
      return error instanceof ServerError && error.status === 401
    },
    'An authenticated 401 should preserve the server rejection',
  )
  const revokedAuthenticationRevision = authenticationClient.validationRevision
  assert(revokedAuthenticationRevision > validatedAuthenticationRevision, 'An authenticated 401 revocation should advance the validation revision')
  const fetchesBeforeRejectedHealth = fetchRecords.length
  await assertRejects(
    authenticationClient.health(),
    error => error instanceof ServerError && error.status === 401,
    'Health should remain callable while an authentication client is unvalidated',
  )
  assert(fetchRecords.length === fetchesBeforeRejectedHealth + 1, 'An unvalidated health request should still reach fetch')
  assert(!authenticationClient.isValidated, 'A rejected health check must not restore validation')
  assert(authenticationClient.validationRevision > revokedAuthenticationRevision, 'Every explicit authentication rejection should advance the invalidation epoch')
  assert(authorizationFailures.length === 2, 'Health authentication rejection should notify the client owner')
  authenticationClient.dispose()

  const ungatedClient = new AgentServerClient('https://ungated.example')
  ungatedClient.revokeValidation()
  assert(ungatedClient.isValidated, 'Revocation should not lock a client that does not require validation')
  assert(ungatedClient.url('/api/health') === 'https://ungated.example/api/health', 'Ungated clients should remain usable after revocation')
  ungatedClient.dispose()

  {
  const rewind = new AgentServerClient('https://rewind.example')
  const result = await rewind.rewindSession('chat-1', 'run-4', 9)
  assert(result.through_seq === 12 && result.provider_rewind === 'claude_fork', 'Rewind should return the server result after a stale-guard retry')
  assert(
    rewindAttempts.map(attempt => attempt.expected_latest_seq).join(',') === '9,12',
    'A stale_latest_seq conflict should be retried exactly once with the server latest_seq',
  )
  const rewindRequest = fetchRecords.filter(record => record.url.endsWith('/rewind')).at(-1)
  assert(rewindRequest?.body?.includes('"confirmed":true') && rewindRequest.body.includes('"to_run_id":"run-4"'), 'Rewind should confirm and name the target run')
  const busy = new AgentServerClient('https://rewind-busy.example')
  const busyResult = await busy.rewindSession('chat-1', 'run-2', 3)
  assert(busyAttempts === 2 && busyResult.provider_rewind === 'codex_reset', 'A refreshing Codex sign-in should be retried once after retry_after_seconds')
  await assertRejects(
    new AgentServerClient('https://rewind-refused.example').rewindSession('chat-1', 'run-2', 3),
    error => error instanceof ServerError && error.status === 409 && error.message.includes('Remove queued turns'),
    'Other 409 conflicts should surface the server message',
  )
  const status = await rewind.workspaceGitStatus('chat-1')
  assert(status.revision === 'rev-7', 'Workspace git status should expose the revision guard')
  const statusRequest = fetchRecords.filter(record => record.url.endsWith('/workspace/git')).at(-1)
  assert(statusRequest?.teamNetworkToken !== undefined, 'Workspace git calls use the native-control authentication mode')
  const restored = await rewind.restoreCheckpoint('chat-1', 'run-4', status.revision)
  assert(restored.revision === 'rev-8', 'Checkpoint restore should return the new workspace status')
  const restoreRequest = fetchRecords.filter(record => record.url.endsWith('/checkpoint/restore')).at(-1)
  assert(
    restoreRequest?.body === JSON.stringify({ run_id: 'run-4', expected_revision: 'rev-7', confirmed: true }),
    'Checkpoint restore should send the run, the expected revision, and confirmation',
  )

  const git = new AgentServerClient('https://git.example', 'git-token')
  const diff = await git.workspaceGitDiff('chat-1', 'src/app v2.ts', 'staged')
  const diffRequest = fetchRecords.at(-1)
  assert(diffRequest?.url === 'https://git.example/api/sessions/chat-1/workspace/git/diff?path=src%2Fapp%20v2.ts&view=staged', 'Workspace git diff should encode the path and carry the view')
  assert(diffRequest.teamNetworkToken === 'git-token', 'Workspace git diff uses the native-control authentication mode')
  assert(diff.view === 'staged' && diff.diff.startsWith('diff --git'), 'Workspace git diff should return the server payload')
  const conflict = await git.workspaceGitConflict('chat-1', 'src/app v2.ts')
  assert(fetchRecords.at(-1)?.url === 'https://git.example/api/sessions/chat-1/workspace/git/conflict?path=src%2Fapp%20v2.ts', 'Workspace git conflict should encode the path')
  assert(conflict.ours === 'a' && conflict.theirs === 'b', 'Workspace git conflict should return both sides')
  gitActionAttempts.length = 0
  const staged = await git.workspaceGitAction('chat-1', { action: 'stage', paths: ['src/app v2.ts'], expected_revision: 'rev-1' })
  assert(staged.revision === 'rev-3', 'A stale stage should succeed after one status re-read')
  assert(gitActionAttempts.map(attempt => attempt.expected_revision).join(',') === 'rev-1,rev-2', 'A stale stage is retried exactly once with the re-read revision')
  const actionRequest = fetchRecords.filter(record => record.url.endsWith('/workspace/git/action')).at(-1)
  assert(
    actionRequest?.method === 'POST' && actionRequest.body === JSON.stringify({ action: 'stage', paths: ['src/app v2.ts'], expected_revision: 'rev-2' }),
    'The retried action keeps its paths and carries the fresh revision',
  )
  gitActionAttempts.length = 0
  await assertRejects(
    new AgentServerClient('https://git-stale.example').workspaceGitAction('chat-1', { action: 'unstage', paths: ['a.ts'], expected_revision: 'rev-1' }),
    error => error instanceof ServerError && error.status === 409 && (error.detail as { code?: string })?.code === 'git_stale_revision',
    'A second stale conflict surfaces instead of looping',
  )
  assert(gitActionAttempts.length === 2, 'A stale unstage is attempted at most twice')
  gitActionAttempts.length = 0
  await assertRejects(
    new AgentServerClient('https://git-stale.example').workspaceGitAction('chat-1', { action: 'commit', message: 'x', expected_revision: 'rev-1' }),
    error => error instanceof ServerError && error.status === 409,
    'A stale commit surfaces without a retry',
  )
  assert(gitActionAttempts.length === 1, 'A stale commit is attempted once')
  await assertRejects(
    new AgentServerClient('https://git-none.example').workspaceGitStatus('chat-1'),
    error => error instanceof ServerError && error.status === 422
      && (error.detail as { code?: string })?.code === 'workspace_not_git'
      && error.message === "This chat's working directory is not inside a Git worktree.",
    'A non-Git workspace surfaces the workspace_not_git detail code and message',
  )

  const usage = new AgentServerClient('https://usage.example', 'usage-token')
  const claudeUsage = await usage.runtimeUsage('claude', 'chat 1', { refresh: true })
  const claudeUsageRequest = fetchRecords.at(-1)
  assert(
    claudeUsageRequest?.url === 'https://usage.example/api/runtime/usage?backend=claude&session_id=chat+1&refresh=true',
    'Provider usage should carry the backend, encoded session id, and the refresh flag',
  )
  assert(
    claudeUsageRequest.teamNetworkToken === 'usage-token' && claudeUsageRequest.token === null,
    'Provider usage should use the native-control authentication mode',
  )
  assert(claudeUsage.status === 'unavailable' && claudeUsage.reason === 'not_reported', 'Provider usage should map an unavailable snapshot')
  await usage.runtimeUsage('codex', 'chat 1')
  assert(
    fetchRecords.at(-1)?.url === 'https://usage.example/api/runtime/usage?backend=codex&session_id=chat+1',
    'Provider usage should omit the refresh flag unless it is requested',
  )
}
} finally {
  globalThis.fetch = originalFetch
}

interface FakeCloseEvent {
  code: number
  reason: string
}

class FakeWebSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static instances: FakeWebSocket[] = []

  readonly url: string
  readonly protocols: string[] | undefined
  readyState = FakeWebSocket.CONNECTING
  binaryType = 'blob'
  closeCalls = 0
  sent: unknown[] = []
  onopen: (() => void) | null = null
  onmessage: ((event: { data: unknown }) => void) | null = null
  onclose: ((event: FakeCloseEvent) => void) | null = null
  onerror: (() => void) | null = null

  constructor(url: string | URL, protocols?: string | string[]) {
    this.url = String(url)
    this.protocols = typeof protocols === 'string' ? [protocols] : protocols
    FakeWebSocket.instances.push(this)
  }

  send(data: unknown): void { this.sent.push(data) }

  emitOpen(): void {
    this.readyState = FakeWebSocket.OPEN
    this.onopen?.()
  }

  close(): void {
    if (this.readyState === FakeWebSocket.CLOSED) return
    this.closeCalls += 1
    this.readyState = FakeWebSocket.CLOSED
    this.onclose?.({ code: 1000, reason: '' })
  }

  emitClose(code: number, reason = ''): void {
    this.readyState = FakeWebSocket.CLOSED
    this.onclose?.({ code, reason })
  }
}

const originalWebSocket = globalThis.WebSocket
globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket

try {
  FakeWebSocket.instances = []
  const captured = new AgentServerClient('https://captured.example', 'captured-token')
  captured.stream('session-one', 4, { onEvent: () => undefined, onState: () => undefined })
  const firstSocket = FakeWebSocket.instances[0]
  assert(firstSocket, 'Timeline stream should create a socket')
  assert(new URL(firstSocket.url).searchParams.get('visible') === 'true', 'Timeline streams should identify themselves as visible clients')
  firstSocket.emitClose(1006)
  ;(captured as unknown as { configuration: { baseURL: string; token: string } }).configuration = {
    baseURL: 'https://mutated.example',
    token: 'mutated-token',
  }
  await delay(550)
  const retrySocket = FakeWebSocket.instances[1]
  assert(retrySocket, 'Retryable close should create a replacement socket')
  assert(retrySocket.url.startsWith('wss://captured.example/'), 'Timeline retry should retain the captured server URL')
  assert(new URL(retrySocket.url).searchParams.get('token') === 'captured-token', 'Timeline retry should retain the captured token')
  retrySocket.emitOpen()
  retrySocket.emitClose(1006)
  await delay(550)
  assert(FakeWebSocket.instances.length === 2, 'An immediately dropped handshake must not reset timeline retry backoff')
  await delay(500)
  assert(Number(FakeWebSocket.instances.length) === 3, 'Timeline retry should continue after its increased backoff delay')
  for (const next of [4, 5]) {
    FakeWebSocket.instances.at(-1)!.emitClose(1006)
    await delay(2200)
    assert(Number(FakeWebSocket.instances.length) === next, 'A dropped timeline should retry at least every two seconds')
  }
  captured.dispose()

  FakeWebSocket.instances = []
  const runtimeClient = new AgentServerClient('https://runtime.example', 'runtime-token')
  const runtimePackets: Array<{ session_id: string; usage_generation?: number | null }> = []
  const runtimeTimelineSeqs: number[] = []
  runtimeClient.stream('session-runtime', 5, {
    onEvent: event => { runtimeTimelineSeqs.push(event.seq) },
    onState: () => undefined,
    onProviderRuntime: event => { runtimePackets.push(event) },
  })
  const runtimeSocket = FakeWebSocket.instances[0]
  assert(runtimeSocket, 'Provider runtime test should create a timeline socket')
  runtimeSocket.onmessage?.({ data: JSON.stringify({
    type: 'provider_runtime_changed',
    session_id: 'session-runtime',
    backend: 'claude',
    runtime: 'context_usage',
    ephemeral: true,
    usage_generation: 7,
  }) })
  runtimeSocket.onmessage?.({ data: JSON.stringify({
    type: 'provider_runtime_changed',
    session_id: 'another-session',
    backend: 'claude',
    runtime: 'context_usage',
    ephemeral: true,
    usage_generation: 8,
  }) })
  runtimeSocket.onmessage?.({ data: JSON.stringify({
    id: 'event-6',
    session_id: 'session-runtime',
    seq: 6,
    type: 'assistant_text',
    ts: 'now',
  }) })
  runtimeSocket.emitClose(1006)
  await delay(550)
  assert(runtimePackets.length === 1, 'Only matching Claude runtime invalidations should reach the separate callback')
  assert(runtimePackets[0]?.usage_generation === 7, 'Runtime invalidation should retain its generation metadata')
  assert(runtimeTimelineSeqs.length === 1 && runtimeTimelineSeqs[0] === 6, 'Ephemeral runtime packets must never enter the durable timeline')
  assert(
    new URL(FakeWebSocket.instances[1]?.url ?? '').searchParams.get('after') === '6',
    'Ephemeral runtime packets must not advance the reconnect cursor',
  )
  runtimeClient.dispose()

  FakeWebSocket.instances = []
  const revoked = new AgentServerClient('https://revoked.example', 'revoked-token', { requireValidation: true })
  revoked.markValidated()
  revoked.stream('session-revoked', 0, { onEvent: () => undefined, onState: () => undefined })
  const revokedTimelineSocket = FakeWebSocket.instances[0]
  assert(revokedTimelineSocket, 'Validated client should create the authenticated timeline transport')
  revoked.revokeValidation()
  assert(revokedTimelineSocket.closeCalls === 1, 'Revocation should close the timeline socket')
  revoked.revokeValidation()
  assert(revokedTimelineSocket.closeCalls === 1, 'Repeated revocation should not close the transport twice')
  await delay(550)
  assert(FakeWebSocket.instances.length === 1, 'Revocation should cancel authenticated transport retries')
  revoked.dispose()

  FakeWebSocket.instances = []
  const states: Array<{ connected: boolean; detail?: WebSocketStateDetail }> = []
  const fatal = new AgentServerClient('https://fatal.example', 'fatal-token', { requireValidation: true })
  fatal.markValidated()
  fatal.stream('session-two', 0, { onEvent: () => undefined, onState: (connected, detail) => states.push({ connected, detail }) })
  const fatalSocket = FakeWebSocket.instances[0]
  assert(fatalSocket, 'Fatal timeline test should create a socket')
  fatalSocket.emitClose(4401)
  await delay(550)
  assert(FakeWebSocket.instances.length === 1, 'Fatal WebSocket close should not retry')
  const fatalState = states.at(-1)
  assert(fatalState?.connected === false, 'Fatal WebSocket close should report disconnected')
  assert(fatalState.detail?.fatal === true, 'Fatal WebSocket close should expose fatal detail')
  assert(fatalState.detail?.code === 4401, 'Fatal WebSocket close should expose its close code')
  assert(fatalState.detail?.retrying === false, 'Fatal WebSocket close should report that it will not retry')
  assert(!fatal.isValidated, 'An authentication close should revoke client validation before returning control')
  fatal.dispose()

  FakeWebSocket.instances = []
  const retrying = new AgentServerClient('https://retry.example', 'retry-token')
  let disposedTimelineEvents = 0
  retrying.stream('session-retry', 0, { onEvent: () => { disposedTimelineEvents += 1 }, onState: () => undefined })
  const retryingSocket = FakeWebSocket.instances[0]
  assert(retryingSocket, 'Retry disposal test should create a socket')
  retryingSocket.emitClose(1006)
  retrying.dispose()
  retryingSocket.onmessage?.({ data: '{"seq":1}' })
  await delay(550)
  assert(FakeWebSocket.instances.length === 1, 'Client disposal should cancel a pending timeline retry')
  assert(disposedTimelineEvents === 0, 'Timeline should ignore packets queued after disposal')

  // A remote saved from a hub's /api/admin/remote-servers registry uses a
  // /api/remote/{id} path prefix as its whole server address (see
  // server/remote_servers.py); both HTTP and WS URL builders must keep it.
  FakeWebSocket.instances = []
  const hubProxied = new AgentServerClient('http://hub.example:7850/api/remote/abc123', 'hub-token', { requireValidation: false })
  assert(
    hubProxied.fileURL('chat', 'file') === 'http://hub.example:7850/api/remote/abc123/api/sessions/chat/files/file',
    'A hub-proxied base must keep its /api/remote/{id} prefix in HTTP URLs',
  )
  hubProxied.stream('session-hub', 0, { onEvent: () => undefined, onState: () => undefined })
  const hubSocket = FakeWebSocket.instances[0]
  assert(hubSocket, 'A hub-proxied client should still open a timeline socket')
  assert(
    hubSocket.url.startsWith('ws://hub.example:7850/api/remote/abc123/api/sessions/session-hub/events'),
    `A hub-proxied WS URL must swap only the protocol and keep the proxy prefix, got ${hubSocket.url}`,
  )
  assert(
    new URL(hubSocket.url).searchParams.get('reasoning_stream') === 'true'
      && new URL(hubSocket.url).searchParams.get('reasoning_text') === 'true',
    `Timeline stream must request live reasoning stream snapshots, got ${hubSocket.url}`,
  )
  hubProxied.dispose()

  // Transient reasoning_summary_stream snapshots carry seq=0 and must route to
  // onReasoningStream without being dropped by lastSeq or advancing the durable cursor.
  FakeWebSocket.instances = []
  const streamClient = new AgentServerClient('http://stream.example:7850', 'stream-token', { requireValidation: false })
  const receivedEvents: number[] = []
  const receivedStreams: number[] = []
  streamClient.stream('session-live', 407, {
    onEvent: ev => receivedEvents.push(ev.seq),
    onState: () => undefined,
    onReasoningStream: snap => receivedStreams.push(snap.revision),
  })
  const liveSocket = FakeWebSocket.instances[0]
  assert(liveSocket, 'Expected timeline socket for reasoning stream test')
  liveSocket.onmessage?.({
    data: JSON.stringify({
      type: 'reasoning_summary_stream',
      seq: 0,
      session_id: 'session-live',
      instance_id: 'srv-1',
      revision: 7,
      items: [{
        run_id: 'run-1',
        item_id: 'gemini-thought-1',
        backend: 'gemini',
        phase: 'summary',
        text: '**Writing jobs_daemon.rs**\n\nDrafting RRULE.',
        after_seq: 407,
        ts: '2026-12-08T09:10:00Z',
      }],
    }),
  })
  liveSocket.onmessage?.({ data: JSON.stringify({ type: 'reasoning_summary_stream', seq: 999 }) })
  liveSocket.onmessage?.({ data: JSON.stringify({ id: 'e408', session_id: 'session-live', seq: 408, type: 'assistant_text', ts: '2026-12-08T09:11:00Z', text: 'ok' }) })
  assert(
    JSON.stringify(receivedStreams) === JSON.stringify([7])
      && JSON.stringify(receivedEvents) === JSON.stringify([408]),
    `Expected reasoning stream rev [7] and durable seq [408], got streams=${JSON.stringify(receivedStreams)} events=${JSON.stringify(receivedEvents)}`,
  )
  // A coalesced delta catchup packet advances the reconnect cursor to merged_through_seq, not seq.
  liveSocket.onmessage?.({
    data: JSON.stringify({
      id: 'e409', session_id: 'session-live', seq: 409, merged_through_seq: 447,
      type: 'assistant_text', delta: true, item_id: 'g-1', ts: '2026-12-08T09:11:01Z', text: 'merged prefix',
    }),
  })
  liveSocket.onclose?.({ code: 1006, reason: '' })
  const reconnectCountBefore = FakeWebSocket.instances.length
  await new Promise(resolve => setTimeout(resolve, 1_100))
  const reconnectedSocket = FakeWebSocket.instances[reconnectCountBefore]
  assert(
    reconnectedSocket && new URL(reconnectedSocket.url).searchParams.get('after') === '447',
    `Expected stream reconnect cursor after=447 from merged_through_seq, got ${reconnectedSocket?.url}`,
  )
  streamClient.dispose()

  // Token subprotocol negotiation follows the desktop client: query token until
  // /api/health advertises websocket_auth_v1, then `agentsdock-token.<base64url>`.
  // The HTTP mock above is already restored here, so health gets a local stub.
  const fetchBeforeNegotiation = globalThis.fetch
  globalThis.fetch = ((input: RequestInfo | URL) => {
    const url = String(input)
    const capabilities = url.startsWith('https://subprotocol.example') ? { websocket_auth_v1: { available: true, required: false, version: 1 } } : {}
    return Promise.resolve(new Response(JSON.stringify({ ok: true, server_identity: new URL(url).hostname, api_contract_version: 7, capabilities }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }) as typeof fetch
  FakeWebSocket.instances = []
  const negotiatedToken = 'tok\u00ff\u00ff+/'
  const negotiated = new AgentServerClient('https://subprotocol.example', negotiatedToken)
  negotiated.stream('session-before-health', 0, { onEvent: () => undefined, onState: () => undefined })
  const beforeHealthSocket = FakeWebSocket.instances[0]
  assert(beforeHealthSocket && new URL(beforeHealthSocket.url).searchParams.get('token') === negotiatedToken, 'Before health advertises the capability the token stays a query parameter')
  assert(beforeHealthSocket.protocols === undefined, 'Before health advertises the capability no subprotocol is offered')
  await negotiated.health()
  negotiated.stream('session-subprotocol', 3, { onEvent: () => undefined, onState: () => undefined })
  const subprotocolSocket = FakeWebSocket.instances[1]
  assert(subprotocolSocket, 'A negotiated stream should create a socket')
  assert(!new URL(subprotocolSocket.url).searchParams.has('token'), 'A negotiated stream must not carry the token in its URL')
  assert(new URL(subprotocolSocket.url).searchParams.get('after') === '3', 'A negotiated stream keeps its cursor parameters')
  const desktopEncoding = `agentsdock-token.${Buffer.from(negotiatedToken, 'utf8').toString('base64url')}`
  assert(
    JSON.stringify(subprotocolSocket.protocols) === JSON.stringify(['agentsdock-events-v1', desktopEncoding]),
    `The token subprotocol must match the desktop client's base64url form, got ${JSON.stringify(subprotocolSocket.protocols)}`,
  )
  negotiated.configure('https://legacy-auth.example', 'legacy-token')
  await negotiated.health()
  negotiated.stream('session-legacy', 0, { onEvent: () => undefined, onState: () => undefined })
  const legacySocket = FakeWebSocket.instances[2]
  assert(legacySocket && new URL(legacySocket.url).searchParams.get('token') === 'legacy-token' && legacySocket.protocols === undefined, 'A server without the capability keeps the query token after reconfiguration')
  negotiated.dispose()
  globalThis.fetch = fetchBeforeNegotiation

  // The chat-row stream offers v2 first, which adds the shared folder order after each change; a server without it
  // accepts v1 from the same offer.
  globalThis.fetch = (() => Promise.resolve(new Response(JSON.stringify({
    ok: true, server_identity: 'srv-summary', api_contract_version: 9,
    capabilities: { websocket_auth_v1: { available: true }, session_summary_events_v1: { available: true } },
  }), { status: 200, headers: { 'Content-Type': 'application/json' } }))) as typeof fetch
  FakeWebSocket.instances = []
  const summaries = new AgentServerClient('https://summary.example', 'summary-token')
  await summaries.health()
  const pushedRows: string[] = []
  const deletedSessions: Array<string | undefined> = []
  const pushedOrders: unknown[] = []
  const pushedGroups: string[] = []
  const deletedGroups: string[] = []
  summaries.sessionSummaryStream({
    onSession: row => { pushedRows.push(row.id) },
    onSessionDeleted: sessionId => { deletedSessions.push(sessionId) },
    onFolderOrder: packet => { pushedOrders.push(packet) },
    onGroupChatSummary: group => { pushedGroups.push(group.id) },
    onGroupChatDeleted: groupId => { deletedGroups.push(groupId) },
    onOpen: () => undefined,
  })
  const summarySocket = FakeWebSocket.instances[0]
  assert(
    JSON.stringify(summarySocket?.protocols) === JSON.stringify(['agentsdock-session-summaries-v4', 'agentsdock-session-summaries-v3', 'agentsdock-session-summaries-v2', 'agentsdock-session-summaries-v1', `agentsdock-token.${Buffer.from('summary-token').toString('base64url')}`]),
    `The summary stream offers v4, v3, v2, then v1, then the token, got ${JSON.stringify(summarySocket?.protocols)}`,
  )
  summarySocket.emitOpen()
  const folderOrder = { type: 'folder_order', server_identity: 'srv-summary', order: ['Lab', 'General'], revision: 101 }
  for (const packet of [
    folderOrder,
    { ...folderOrder, order: ['Lab', 7], revision: 102 },
    { ...folderOrder, revision: '103' },
    { type: 'session_summary', server_identity: 'srv-summary', session: { id: 'chat-1' } },
    { type: 'session_deleted', server_identity: 'srv-summary', session_id: 'chat-gone' },
    { type: 'session_deleted', server_identity: 'srv-summary' },
    { type: 'group_chat_summary', server_identity: 'srv-summary', group: { id: 'grp-1', title: 'Team' } },
    { type: 'group_chat_deleted', server_identity: 'srv-summary', group_id: 'grp-1' },
  ]) summarySocket.onmessage?.({ data: JSON.stringify(packet) })
  assert(JSON.stringify(pushedOrders) === JSON.stringify([folderOrder]), `Only a well-formed folder_order packet reaches onFolderOrder, got ${JSON.stringify(pushedOrders)}`)
  assert(pushedRows.join() === 'chat-1', 'Chat rows still reach onSession on v4')
  assert(JSON.stringify(deletedSessions) === JSON.stringify(['chat-gone', undefined]), `session_deleted reaches onSessionDeleted with id or undefined on lag, got ${JSON.stringify(deletedSessions)}`)
  assert(pushedGroups.join() === 'grp-1' && deletedGroups.join() === 'grp-1', 'Group chat updates reach handlers on v4')
  summaries.dispose()
  globalThis.fetch = fetchBeforeNegotiation

} finally {
  globalThis.WebSocket = originalWebSocket
}

// Cross-server mail lives on the hub: a hub-proxied profile calls the hub with
// its own (hub) token; a directly addressed server is its own hub.
{
  const fetchBeforeCrossServer = globalThis.fetch
  const crossServerRequests: Array<{ url: string; token: string | null; method: string; body: string | null }> = []
  globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
    crossServerRequests.push({ url: String(input), token: new Headers(init?.headers).get('X-ZenithDock-Token'), method: init?.method ?? 'GET', body: typeof init?.body === 'string' ? init.body : null })
    return Promise.resolve(new Response(JSON.stringify({ servers: [], pair: {}, created: true }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }) as typeof fetch
  try {
    const remote = new AgentServerClient('http://hub.example:7850/api/remote/abc123', 'hub-token')
    await remote.crossServerChats()
    const pair = { source_server_identity: 'srv-remote', source_session_id: 'source', target_server_identity: 'srv-hub', target_session_id: 'target' }
    await remote.createCrossServerPair(pair)
    const direct = new AgentServerClient('https://direct.example', 'direct-token')
    await direct.crossServerChats()
    assert(JSON.stringify(crossServerRequests) === JSON.stringify([
      { url: 'http://hub.example:7850/api/cross-server/chats', token: 'hub-token', method: 'GET', body: null },
      { url: 'http://hub.example:7850/api/cross-server/pairs', token: 'hub-token', method: 'POST', body: JSON.stringify(pair) },
      { url: 'https://direct.example/api/cross-server/chats', token: 'direct-token', method: 'GET', body: null },
    ]), `Cross-server calls must address the hub, got ${JSON.stringify(crossServerRequests)}`)
    remote.dispose()
    direct.dispose()
  } finally {
    globalThis.fetch = fetchBeforeCrossServer
  }
}

// The polled lists (chat list, a chat's subagents and files) send back the ETag of the copy held here; a 304, or a 200
// a platform HTTP cache answered with that same tag, resolves to that same copy. A server without tags is read in full.
{
  const fetchBeforeRevalidation = globalThis.fetch
  const sent: Array<{ url: string; ifNoneMatch: string | null }> = []
  let body = { session_id: 'chat', subagents: [{ seq: 4, subagent_id: 'child-1', subagent_status: 'running' }], count: 1, active_count: 1, latest_seq: 4 }
  let tag: string | null = 'W/"one"'
  let answer304 = true
  globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
    const ifNoneMatch = new Headers(init?.headers).get('If-None-Match')
    sent.push({ url: String(input), ifNoneMatch })
    if (answer304 && tag && ifNoneMatch === tag) return Promise.resolve(new Response(null, { status: 304, headers: { ETag: tag } }))
    return Promise.resolve(new Response(JSON.stringify(String(input).includes('/files?') ? { files: [], total: 0, offset: 0, limit: 60, has_more: false } : String(input).includes('summary=true') ? { sessions: [{ id: 'quiet', title: 'Quiet', backend: 'codex' }] } : body), {
      status: 200,
      headers: { 'Content-Type': 'application/json', ...(tag ? { ETag: tag } : {}) },
    }))
  }) as typeof fetch
  try {
    const revalidating = new AgentServerClient('https://etag.example', 'etag-token')
    const first = await revalidating.subagents('chat')
    const unchanged = await revalidating.subagents('chat')
    assert(sent[0].ifNoneMatch === null && sent[1].ifNoneMatch === 'W/"one"', `The second poll must send back the tag it holds, got ${JSON.stringify(sent)}`)
    assert(unchanged === first, 'A 304 resolves to the copy already held')
    answer304 = false
    assert(await revalidating.subagents('chat') === first, 'A 200 that a platform cache answered with the same tag is the same copy')
    body = { ...body, subagents: [{ seq: 5, subagent_id: 'child-1', subagent_status: 'completed' }] }
    tag = 'W/"two"'
    const changed = await revalidating.subagents('chat')
    assert(changed !== first && changed.subagents[0].subagent_status === 'completed', 'A new tag replaces the copy')
    answer304 = true
    assert(await revalidating.subagents('chat') === changed && sent.at(-1)!.ifNoneMatch === 'W/"two"', 'The new tag is the one sent back next')

    const list = await revalidating.sessions()
    assert(list[0].emergency_alert === null && await revalidating.sessions() === list, 'The chat list keeps its parsed rows across a 304')
    const files = await revalidating.files('chat')
    assert(await revalidating.files('chat') === files, 'The files list keeps its copy across a 304')

    // Only a few lists are held: the least recently read goes first, and is read in full again.
    for (let index = 0; index < 6; index += 1) await revalidating.subagents(`other-${index}`)
    sent.length = 0
    await revalidating.subagents('chat')
    assert(sent[0].ifNoneMatch === null, `An evicted copy must not send a tag it no longer holds, got ${JSON.stringify(sent)}`)

    // An older server sends no tag: nothing is held and nothing is sent back.
    tag = null
    const legacy = new AgentServerClient('https://legacy-etag.example', 'etag-token')
    const legacyFirst = await legacy.subagents('chat')
    const legacySecond = await legacy.subagents('chat')
    assert(sent.filter(record => record.url.startsWith('https://legacy-etag.example')).every(record => record.ifNoneMatch === null), 'An untagged list is never revalidated')
    assert(legacySecond !== legacyFirst, 'An untagged list is parsed again every time')
    revalidating.dispose()
    legacy.dispose()
  } finally {
    globalThis.fetch = fetchBeforeRevalidation
  }
}

{
  // terminalSocketConfig sends the token via Sec-WebSocket-Protocol once health advertises websocket_auth_v1,
  // and keeps the legacy query fallback on older servers without that capability.
  const fetchBefore = globalThis.fetch
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url
    const capabilities = url.startsWith('https://term-subprotocol.example') ? { websocket_auth_v1: { available: true } } : {}
    return new Response(JSON.stringify({ ok: true, api_contract_version: 8, server_identity: 'srv', capabilities }), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    })
  }) as typeof fetch
  try {
    const modern = new AgentServerClient('https://term-subprotocol.example', 'term-secret')
    await modern.health()
    const modernConfig = modern.terminalSocketConfig('term_1', '/work')
    const modernUrl = new URL(modernConfig.url)
    assert(modernUrl.searchParams.get('token') === null, 'modern terminal WS must not leak token in query string')
    assert(modernUrl.searchParams.get('cwd') === '/work', 'cwd preserved on terminal WS URL')
    assert(
      JSON.stringify(modernConfig.protocols) === JSON.stringify(['agentsdock-terminal-v1', `agentsdock-token.${Buffer.from('term-secret').toString('base64url')}`]),
      `unexpected modern terminal protocols: ${JSON.stringify(modernConfig.protocols)}`,
    )
    const legacy = new AgentServerClient('https://term-legacy.example', 'term-secret')
    await legacy.health()
    const legacyConfig = legacy.terminalSocketConfig('term_1')
    assert(new URL(legacyConfig.url).searchParams.get('token') === 'term-secret', 'legacy terminal WS keeps query token fallback')
    assert(legacyConfig.protocols === undefined, 'legacy terminal WS omits subprotocols')
    modern.dispose()
    legacy.dispose()
  } finally {
    globalThis.fetch = fetchBefore
  }
}

{
  // Group chats live on the hub for proxy profiles ({hub}/api/remote/{id}) and on the active server directly otherwise.
  const fetchBefore = globalThis.fetch
  const calls: Array<{ url: string; method: string; token: string | null }> = []
  globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
    calls.push({
      url: String(input),
      method: init?.method ?? 'GET',
      token: new Headers(init?.headers).get('X-ZenithDock-Token'),
    })
    return Promise.resolve(new Response(JSON.stringify({
      groups: [],
      server_identity: 'hub-id',
      revision: 1,
      group: { id: 'grp-1', title: 'Team' },
      event: { id: 'e1', seq: 1 },
      added_members: [],
      deduplicated: false,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }) as typeof fetch
  try {
    const proxied = new AgentServerClient('http://hub.example:7850/api/remote/mac-a', 'hub-secret')
    await proxied.listGroupChats()
    await proxied.createGroupChat({ folder: 'General', entry_server_identity: 'remote-a' })
    await proxied.sendGroupChatMessage('grp-1', { text: 'hello' })
    assert(
      JSON.stringify(calls) === JSON.stringify([
        { url: 'http://hub.example:7850/api/group-chats', method: 'GET', token: 'hub-secret' },
        { url: 'http://hub.example:7850/api/group-chats', method: 'POST', token: 'hub-secret' },
        { url: 'http://hub.example:7850/api/group-chats/grp-1/messages', method: 'POST', token: 'hub-secret' },
      ]),
      `Expected hub-hoisted group chat URLs, got ${JSON.stringify(calls)}`,
    )
    proxied.dispose()
  } finally {
    globalThis.fetch = fetchBefore
  }
}

{
  // Sync priority defers secondary reads so OkHttp's per-host pool stays free for health,
  // chat list, active timeline sync, explicit refreshes, and user mutations.
  const fetchBefore = globalThis.fetch
  const requested: string[] = []
  globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input))
    requested.push(`${(init?.method ?? 'GET').toUpperCase()} ${url.pathname}${url.search}`)
    const payload = url.pathname === '/api/health'
      ? { ok: true, api_contract_version: 8, server_identity: 'prio-srv' }
      : url.pathname === '/api/sessions'
        ? { sessions: [] }
        : url.pathname === '/api/runtime/catalog'
          ? { backends: {} }
          : url.pathname === '/api/jobs'
            ? { jobs: [] }
            : url.pathname === '/api/surfaces'
              ? { surfaces: [] }
              : url.pathname === '/api/sessions/chat-1/files'
                ? { files: [], total: 0, has_more: false, next_offset: null }
                : {
                    session: { id: 'chat-1', title: 'Chat', backend: 'codex', archived: false, created_at: '', updated_at: '' },
                    events: [],
                    queued_turns: [],
                    has_more: false,
                    before: null,
                    next_before: null,
                    total: 0,
                    latest_seq: 1,
                  }
    return Promise.resolve(new Response(JSON.stringify(payload), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }) as typeof fetch
  try {
    const client = new AgentServerClient('https://sync-priority.example', 'prio-token', { requireValidation: false })
    const release = client.enterSyncPriority()
    const deferredCatalog = client.runtimeCatalog()
    const deferredJobs = client.jobs()
    const deferredSurfaces = client.listSurfaces()
    const deferredFiles = client.files('chat-1')
    const deferredPrefetch = client.sessionPage('chat-2', { tail: true, limit: 20, visible: true, prefetch: true })
    await delay(20)
    assert(requested.length === 0, `Deferred reads must wait during sync priority, got ${JSON.stringify(requested)}`)

    // Critical reads and explicit refresh=true bypass sync priority immediately.
    await client.health()
    await client.sessions()
    await client.sessionPage('chat-1', { after: 0, limit: 240, tail: false, visible: true })
    await client.runtimeCatalog(true)
    assert(
      requested.every(entry =>
        entry.startsWith('GET /api/health')
        || entry.startsWith('GET /api/sessions?')
        || entry.startsWith('GET /api/sessions/chat-1?')
        || entry === 'GET /api/runtime/catalog?refresh=true',
      ),
      `Only critical reads should run before release, got ${JSON.stringify(requested)}`,
    )
    assert(requested.length === 4, `Expected 4 critical reads, got ${requested.length}`)

    release()
    await Promise.all([deferredCatalog, deferredJobs, deferredSurfaces, deferredFiles, deferredPrefetch])
    assert(requested.length === 9, `Expected all 5 deferred reads to flush on release, got ${JSON.stringify(requested)}`)
    client.dispose()
  } finally {
    globalThis.fetch = fetchBefore
  }
}

{
  // nudgeStreams wakes a stream sleeping in exponential backoff as soon as HTTP proves reachability.
  const wsBefore = globalThis.WebSocket
  globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket
  try {
    FakeWebSocket.instances = []
    const nudged = new AgentServerClient('https://nudge.example', 'nudge-token', { requireValidation: false })
    nudged.stream('session-nudge', 12, { onEvent: () => undefined, onState: () => undefined })
    assert(FakeWebSocket.instances.length === 1, 'initial timeline socket should open immediately')
    // Repeated nudges reset the delay without leaving a second scheduled reconnect.
    for (let attempt = 0; attempt < 3; attempt += 1) {
      FakeWebSocket.instances.at(-1)!.emitClose(1006)
      nudged.nudgeStreams()
    }
    const countBeforeBackoff = FakeWebSocket.instances.length
    FakeWebSocket.instances.at(-1)!.emitClose(1006)
    await delay(25)
    assert(FakeWebSocket.instances.length === countBeforeBackoff, 'backoff timer should hold reconnect before nudge')
    nudged.nudgeStreams()
    assert(FakeWebSocket.instances.length === countBeforeBackoff + 1, 'nudgeStreams must immediately open a new socket without waiting for backoff')
    nudged.dispose()
  } finally {
    globalThis.WebSocket = wsBefore
  }
}

{
  // Always-On Delegated Hub admin endpoints use native-control token headers (X-AgentsDock-Token, never Authorization).
  const fetchBefore = globalThis.fetch
  const calls: Array<{ url: string; method: string; token: string | null; auth: string | null; body: unknown }> = []
  globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
    const headers = new Headers(init?.headers)
    calls.push({
      url: String(input),
      method: init?.method ?? 'GET',
      token: headers.get('X-AgentsDock-Token') ?? headers.get('X-ZenithDock-Token'),
      auth: headers.get('Authorization'),
      body: typeof init?.body === 'string' ? JSON.parse(init.body) : null,
    })
    const url = String(input)
    if (url.endsWith('/sync-auth')) {
      return Promise.resolve(new Response(JSON.stringify({
        remote_id: 'vm-1',
        remote_name: 'VM',
        synced: ['claude', 'gemini', 'cursor', 'codex'],
        skipped: [],
        promoted_standalone_hub: true,
        provider_auth_mode: 'standalone',
      }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
    }
    return Promise.resolve(new Response(JSON.stringify({
      delegated_hub: {
        active: init?.method !== 'DELETE',
        remote_id: init?.method !== 'DELETE' ? 'vm-1' : null,
        remote_name: init?.method !== 'DELETE' ? 'VM' : null,
        reverse_port: 17850,
        proxy_remotes: true,
        reachable: true,
        hub_identity: 'srv-vm',
        provider_auth_mode: 'standalone',
        delegated_remote_count: 2,
      },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }) as typeof fetch
  try {
    const hub = new AgentServerClient('http://mac.example:7850', 'mac-secret', { requireValidation: false })
    const status = await hub.delegatedHub()
    assert(status.delegated_hub.active === true, 'expected active delegated hub status')
    await hub.setDelegatedHub({ remote_id: 'vm-1', sync_auth: true })
    const synced = await hub.syncDelegatedHubAuth('vm-1')
    assert(synced.synced.length === 4, 'expected 4 synced providers')
    const cleared = await hub.clearDelegatedHub()
    assert(cleared.delegated_hub.active === false, 'expected cleared delegated hub status')
    assert(
      JSON.stringify(calls) === JSON.stringify([
        { url: 'http://mac.example:7850/api/admin/remote-servers/delegated-hub', method: 'GET', token: 'mac-secret', auth: null, body: null },
        { url: 'http://mac.example:7850/api/admin/remote-servers/delegated-hub', method: 'PUT', token: 'mac-secret', auth: null, body: { remote_id: 'vm-1', sync_auth: true } },
        { url: 'http://mac.example:7850/api/admin/remote-servers/delegated-hub/sync-auth', method: 'POST', token: 'mac-secret', auth: null, body: { remote_id: 'vm-1', promote_standalone_hub: true } },
        { url: 'http://mac.example:7850/api/admin/remote-servers/delegated-hub', method: 'DELETE', token: 'mac-secret', auth: null, body: null },
      ]),
      `Unexpected delegated hub calls: ${JSON.stringify(calls)}`,
    )
    hub.dispose()
  } finally {
    globalThis.fetch = fetchBefore
  }
}

{
  // Skeleton events capability learned from /api/health enables skeleton=true on sessionPage and WS stream,
  // and blobText fetches & caches /api/blobs/:sha256 without sending Range (preserving gzip).
  const fetchBefore = globalThis.fetch
  const wsBefore = globalThis.WebSocket
  const seenUrls: string[] = []
  const seenRangeHeaders: Array<string | null> = []
  const openedSockets: string[] = []
  const sha = 'a'.repeat(64)
  let blobFetches = 0
  class SkeletonFakeSocket {
    static OPEN = 1
    static CONNECTING = 0
    readyState = 0
    constructor(public url: string) { openedSockets.push(url) }
    close() {}
  }
  globalThis.WebSocket = SkeletonFakeSocket as unknown as typeof WebSocket
  globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url
    seenUrls.push(url)
    const headers = new Headers(init?.headers)
    seenRangeHeaders.push(headers.get('range'))
    if (url.endsWith('/api/health')) {
      return Promise.resolve(new Response(JSON.stringify({
        ok: true,
        capabilities: { skeleton_events_v1: { available: true, version: 1 } },
      }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
    }
    if (url.includes(`/api/blobs/${sha}`)) {
      blobFetches += 1
      return Promise.resolve(new Response('full tool output line 1\nfull tool output line 2', {
        status: 200,
        headers: { 'Content-Type': 'text/plain' },
      }))
    }
    return Promise.resolve(new Response(JSON.stringify({
      session: { id: 's1', title: 'S1', backend: 'claude', created_at: '2026-01-01T00:00:00Z', updated_at: '2026-01-01T00:00:00Z' },
      events: [],
      queued_turns: [],
      latest_seq: 0,
    }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
  }) as typeof fetch
  try {
    const skel = new AgentServerClient('http://skel.example:7850', 'skel-tok', { requireValidation: false })
    assert(skel.skeletonEventsSupported === false, 'skeleton capability starts false before /api/health')
    await skel.health()
    assert(skel.skeletonEventsSupported === true, 'skeleton capability learned from /api/health')
    await skel.sessionPage('s1', { limit: 20, tail: true, visible: true })
    assert(new URL(seenUrls.at(-1)!).searchParams.get('skeleton') === 'true', 'sessionPage must pass skeleton=true when supported')
    const stopStream = skel.stream('s1', 5, { onEvent: () => {}, onState: () => {} })
    assert(new URL(openedSockets[0]!).searchParams.get('skeleton') === 'true', 'timeline WS must pass skeleton=true when supported')
    stopStream()

    const b1 = await skel.blobText(sha.toUpperCase())
    assert(b1.text === 'full tool output line 1\nfull tool output line 2' && !b1.truncated, 'blobText should return decoded text')
    assert(seenRangeHeaders.at(-1) === null, 'blobText must omit Range so gzip compression stays active')
    const b2 = await skel.blobText(sha)
    assert(b2.text === b1.text && blobFetches === 1, 'second blobText read must hit LRU cache')

    let rejected = false
    try { await skel.blobText('../etc/passwd') } catch { rejected = true }
    assert(rejected, 'blobText must reject non-64-hex digests')
    skel.dispose()
  } finally {
    globalThis.fetch = fetchBefore
    globalThis.WebSocket = wsBefore
  }
}

// Regression: timeline page requests use the 30s multi-hop timeout and `fetchWithTimeout`
// rejects with a structured `TimeoutError` (matching XHR) instead of a bare `AbortError`.
{
  const fetchBefore = globalThis.fetch
  const setTimeoutBefore = globalThis.setTimeout
  const seenDelays: number[] = []
  globalThis.fetch = ((_input: RequestInfo | URL, init?: RequestInit) => new Promise((_resolve, reject) => {
    init?.signal?.addEventListener('abort', () => {
      const abortErr = new Error('Aborted')
      abortErr.name = 'AbortError'
      reject(abortErr)
    }, { once: true })
  })) as typeof fetch
  globalThis.setTimeout = ((fn: (...args: unknown[]) => void, delay?: number, ...args: unknown[]) => {
    if (typeof delay === 'number' && delay >= 10_000) {
      seenDelays.push(delay)
      return setTimeoutBefore(fn, 15, ...args)
    }
    return setTimeoutBefore(fn, delay, ...args)
  }) as typeof setTimeout
  try {
    const slow = new AgentServerClient('http://slow.example:7850', 'tok-slow', { requireValidation: false })
    let caught: unknown = null
    try {
      await slow.sessionPage('s-slow', { limit: 60, tail: true, visible: true })
    } catch (error) {
      caught = error
    }
    assert(seenDelays.includes(30_000), `timeline sessionPage must use 30_000ms timeout, saw ${JSON.stringify(seenDelays)}`)
    assert(caught instanceof Error && caught.name === 'AbortError' && /timed out/i.test(caught.message),
      `fetchWithTimeout must throw AbortError with timed-out message on expiry, got ${caught instanceof Error ? `${caught.name}: ${caught.message}` : String(caught)}`)
    slow.dispose()
  } finally {
    globalThis.setTimeout = setTimeoutBefore
    globalThis.fetch = fetchBefore
  }
}

console.log('agent server client scope regressions passed')
