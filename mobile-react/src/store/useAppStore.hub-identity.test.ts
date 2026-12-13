import assert from 'node:assert/strict'
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http'
import AsyncStorage from '@react-native-async-storage/async-storage'
import * as SecureStore from 'expo-secure-store'
import * as Notifications from 'expo-notifications'
import type { Session, StoredProfileSettings } from '../types'

// One hub serves itself at `/` and its remote r1 at `/api/remote/r1`; a second
// server stands for a directly addressed profile.
const identities: Record<string, string> = { hub: 'server-hub', r1: 'remote-old', direct: 'direct-new' }
let catalogAvailable = true
let holdCatalog: Promise<void> | null = null
const catalogReads: string[] = []
let catalogModel = ''
let holdJobs: Promise<void> | null = null
const running: Record<string, string[]> = {}
const redeployRequests: string[] = []
// The `force` each redeploy request carried: the user's confirmation that the remote's running chats stop.
const redeployForced: boolean[] = []
// Remotes with work that is not a running chat (a background agent or shell): the hub's deploy would wait for it.
const backgroundWork = new Set<string>()
// A hub from before `deploy_waits` reports only a remote's health.
let hubReportsDeployWaits = true
// The job the hub's server list reports as running; a hub from before the field, or one that runs none, sends no such field.
let runningJobId: string | null = null
// What the hub's deploy job reports of its CLI step; a hub without that step sends no such field.
let redeployCliFailures: string[] | undefined
const updateAllRequests: boolean[] = []
// A hub that restarts first in its update-all job (`update_all_hub_first`): whether each request asked for that
// order, the polls of its job, and whether the restarted hub has lost the job.
let hubRestartsFirst = false
const updateAllHubFirst: boolean[] = []
let firstJobPolls = 0
let firstJobForgotten = false
const instances: Record<string, string> = { hub: 'hub-instance-1', r1: 'r1-instance-1', direct: 'direct-instance-1' }
// Health answers the hub's old instance id this many more times: the stopping process still answers.
let staleHubInstanceAnswers = 0
let staleHubInstance = ''
let slowJobPolls = 0
const healthDown = new Set<string>()
// Set to the hub's current token once a test rotates it on the server; null accepts any token.
let requiredToken: string | null = null
const remoteTokens: string[] = []
const removeRequests: string[] = []
// Once set, the hub advertises its remote registry; the next listing is held and answers with what the hub had on arrival.
let hubRemotes: string[] | null = null
let holdListing: Promise<void> | null = null
let failNextListing = false
// The hub is in a restart: it takes the next registry request's connection and answers nothing.
let dropNextListing = false
// The polls of two more jobs. "job-lossy": one poll is lost and one meets a proxy's 502 while a remote installs.
// "job-silent": nothing answers after the first poll; at its first unanswered poll the test's clock jumps.
let lossyJobPolls = 0
let silentJobPolls = 0
const realNow = Date.now
let listings = 0
// The SSH host the hub lists for a remote (its id unless moved), the bodies of the moves it received, and how
// the move's job ends: with `hold` it runs until cancelled.
const sshHosts: Record<string, string> = {}
const moveRequests: unknown[] = []
let moveJob: { error: string | null; hold: boolean; cliFailures?: string[] } = { error: null, hold: false }
let moveJobPolls = 0
const cancelRequests: string[] = []
// The remotes the hub lists as hidden, and the bodies of the hide/show requests it received.
const hiddenRemotes = new Set<string>()
const hideRequests: unknown[] = []
// A hub from before hiding: it ignores the flag and answers without it.
let hubIgnoresHidden = false
// The names the hub keeps for its remotes (the id unless renamed), the bodies of the renames it received, and
// whether it fails the next one.
const remoteNames: Record<string, string> = {}
const renameRequests: unknown[] = []
let failNextRename = false
let delegatedHubRemoteId: string | null = null
const delegatedSetRequests: unknown[] = []
const delegatedSyncRequests: unknown[] = []
let delegatedClearCount = 0

function mockServer(route: (path: string) => { key: string; path: string } | null): Server {
  return createServer((request: IncomingMessage, response: ServerResponse) => {
    const target = route(new URL(request.url ?? '/', 'http://127.0.0.1').pathname)
    const reply = (status: number, value: unknown) => {
      response.writeHead(status, { 'Content-Type': 'application/json' })
      response.end(JSON.stringify(value))
    }
    if (!target) return reply(404, { detail: 'Unhandled test endpoint' })
    const presented = String(request.headers['x-zenithdock-token'] ?? request.headers['x-agentsdock-token'] ?? '')
    if (target.key === 'r1') remoteTokens.push(presented)
    if (requiredToken && target.key !== 'direct' && presented !== requiredToken) return reply(401, { detail: 'invalid token' })
    if (target.path === '/api/health') {
      if (healthDown.has(target.key)) return reply(502, { detail: 'remote_unreachable' })
      const capabilities = target.key === 'hub' && hubRemotes ? { capabilities: { remote_servers_v1: { available: true, ids: hubRemotes, hidden: hubRemotes.filter(id => hiddenRemotes.has(id)), names: hubRemotes.map(id => remoteNames[id] ?? id) } } }
        // Without `available`, so nothing reconciles the profiles this part of the test set up.
        : target.key === 'hub' && hubRestartsFirst ? { capabilities: { remote_servers_v1: { update_all_hub_first: true } } } : {}
      let instance = instances[target.key]
      if (target.key === 'hub' && staleHubInstanceAnswers > 0) { staleHubInstanceAnswers -= 1; instance = staleHubInstance }
      return reply(200, { ok: true, server_identity: identities[target.key], server_instance_id: instance, server_version: 'hub-identity-test', api_contract_version: 8, active_sessions: [], active: running[target.key] ?? [], ...capabilities })
    }
    if (request.method === 'GET' && target.path === '/api/admin/remote-servers') {
      const listed = (hubRemotes ?? []).map(id => ({
        id,
        name: remoteNames[id] ?? id,
        ssh_host: sshHosts[id] ?? id,
        install_dir: '',
        remote_port: 0,
        local_port: 0,
        created_at: '2026-09-30T10:00:00Z',
        proxy_path: `/api/remote/${id}`,
        tunnel: null,
        hidden: hiddenRemotes.has(id),
        ...(delegatedHubRemoteId && id !== delegatedHubRemoteId ? { delegated_via: delegatedHubRemoteId } : {}),
      }))
      listings += 1
      if (dropNextListing) {
        dropNextListing = false
        return void request.socket.destroy()
      }
      if (failNextListing) {
        failNextListing = false
        return reply(500, { detail: 'registry unavailable' })
      }
      const hold = holdListing
      holdListing = null
      const delegatedHubStatus = {
        active: Boolean(delegatedHubRemoteId),
        remote_id: delegatedHubRemoteId,
        remote_name: delegatedHubRemoteId ? (remoteNames[delegatedHubRemoteId] ?? delegatedHubRemoteId) : null,
        reverse_port: delegatedHubRemoteId ? 17850 : null,
        proxy_remotes: Boolean(delegatedHubRemoteId),
        reachable: Boolean(delegatedHubRemoteId),
        hub_identity: delegatedHubRemoteId ? 'server-vm' : null,
        provider_auth_mode: delegatedHubRemoteId ? 'standalone' : null,
        delegated_remote_count: delegatedHubRemoteId ? listed.filter(item => item.id !== delegatedHubRemoteId).length : 0,
      }
      return void (hold ?? Promise.resolve()).then(() => reply(200, { servers: listed, delegated_hub: delegatedHubStatus, ...(runningJobId ? { running_job_id: runningJobId } : {}) }))
    }
    if (request.method === 'PUT' && target.path === '/api/admin/remote-servers/delegated-hub') {
      let body = ''
      request.on('data', chunk => { body += chunk })
      request.on('end', () => {
        const parsed = JSON.parse(body || '{}') as { remote_id: string; sync_auth?: boolean }
        delegatedSetRequests.push(parsed)
        delegatedHubRemoteId = parsed.remote_id
        hubRemotes = [parsed.remote_id, 'r2']
        reply(200, {
          delegated_hub: {
            active: true,
            remote_id: parsed.remote_id,
            remote_name: remoteNames[parsed.remote_id] ?? parsed.remote_id,
            reverse_port: 17850,
            proxy_remotes: true,
            reachable: true,
            hub_identity: 'server-vm',
            provider_auth_mode: 'standalone',
            delegated_remote_count: 1,
          },
          auth_sync: parsed.sync_auth ? {
            remote_id: parsed.remote_id,
            remote_name: remoteNames[parsed.remote_id] ?? parsed.remote_id,
            synced: ['claude', 'gemini', 'cursor', 'codex'],
            skipped: [],
            promoted_standalone_hub: true,
            provider_auth_mode: 'standalone',
          } : null,
        })
      })
      return
    }
    if (request.method === 'POST' && target.path === '/api/admin/remote-servers/delegated-hub/sync-auth') {
      let body = ''
      request.on('data', chunk => { body += chunk })
      request.on('end', () => {
        delegatedSyncRequests.push(JSON.parse(body || '{}'))
        reply(200, {
          remote_id: delegatedHubRemoteId ?? 'r1',
          remote_name: remoteNames[delegatedHubRemoteId ?? 'r1'] ?? (delegatedHubRemoteId ?? 'r1'),
          synced: ['claude', 'codex'],
          skipped: ['gemini', 'cursor'],
          promoted_standalone_hub: true,
          provider_auth_mode: 'standalone',
        })
      })
      return
    }
    if (request.method === 'DELETE' && target.path === '/api/admin/remote-servers/delegated-hub') {
      delegatedClearCount += 1
      delegatedHubRemoteId = null
      hubRemotes = ['r1']
      return reply(200, {
        delegated_hub: {
          active: false,
          remote_id: null,
          remote_name: null,
          reverse_port: null,
          proxy_remotes: false,
          reachable: false,
          hub_identity: null,
          provider_auth_mode: null,
          delegated_remote_count: 0,
        },
      })
    }
    if (request.method === 'DELETE' && target.path === '/api/admin/remote-servers/r1') {
      removeRequests.push(target.key)
      hubRemotes = hubRemotes?.filter(id => id !== 'r1') ?? null
      response.writeHead(204)
      return response.end()
    }
    if (request.method === 'PATCH' && target.path === '/api/admin/remote-servers/r1') {
      let body = ''
      request.on('data', chunk => { body += chunk })
      request.on('end', () => {
        const move = JSON.parse(body) as { ssh_host?: string; hidden?: boolean; name?: string }
        if (move.name !== undefined) {
          renameRequests.push(move)
          if (failNextRename) {
            failNextRename = false
            return reply(500, { detail: 'registry write failed' })
          }
          remoteNames.r1 = move.name.trim()
          return reply(200, { server: { id: 'r1', name: remoteNames.r1 }, job_id: null })
        }
        if (move.hidden !== undefined) {
          hideRequests.push(move)
          if (hubIgnoresHidden) return reply(200, { server: { id: 'r1' }, job_id: null })
          if (move.hidden) hiddenRemotes.add('r1')
          else hiddenRemotes.delete('r1')
          return reply(200, { server: { id: 'r1', hidden: hiddenRemotes.has('r1') }, job_id: null })
        }
        moveRequests.push(move)
        if (move.ssh_host) sshHosts.r1 = move.ssh_host
        reply(200, { server: null, job_id: 'job-move' })
      })
      return
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-move') {
      moveJobPolls += 1
      const done = !moveJob.hold
      return reply(200, { job_id: 'job-move', phase: done ? 'complete' : 'upload', done, error: done ? moveJob.error : null, server: null, cli_failures: moveJob.cliFailures, log: [{ phase: 'upload', message: 'Uploading to the new host' }] })
    }
    if (request.method === 'POST' && target.path === '/api/admin/remote-servers/deploy/job-move/cancel') {
      cancelRequests.push('job-move')
      moveJob = { error: 'Deployment cancelled.', hold: false }
      return reply(200, { cancelled: true })
    }
    if (request.method === 'GET' && target.path === '/api/admin/remote-servers/r1/status') {
      const active = running.r1 ?? []
      const health = healthDown.has('r1') ? null : { ok: true, active }
      return reply(200, { server: {}, tunnel: {}, health, ...(hubReportsDeployWaits ? { deploy_waits: health ? active.length > 0 || backgroundWork.has('r1') : null } : {}) })
    }
    if (request.method === 'POST' && target.path === '/api/admin/remote-servers/r1/redeploy') {
      let body = ''
      request.on('data', chunk => { body += chunk })
      request.on('end', () => {
        redeployRequests.push('r1')
        redeployForced.push((JSON.parse(body) as { force: boolean }).force)
        reply(202, { job_id: 'job-1' })
      })
      return
    }
    if (request.method === 'POST' && target.path === '/api/admin/remote-servers/update-all') {
      let body = ''
      request.on('data', chunk => { body += chunk })
      request.on('end', () => {
        const { force = false, hub_first: hubFirst = false } = JSON.parse(body || '{}') as { force?: boolean; hub_first?: boolean }
        updateAllRequests.push(force)
        updateAllHubFirst.push(hubFirst)
        const busy = [{ id: null, running: (running.hub ?? []).length }, { id: 'r1', name: 'r1', running: (running.r1 ?? []).length }]
          .filter(server => server.running !== 0 || (server.id !== null && backgroundWork.has(server.id)))
        if (!force && busy.length) return reply(200, { running: busy })
        reply(202, { job_id: hubRestartsFirst ? 'job-first' : 'job-all' })
      })
      return
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-first') {
      // The process that asked for the restart answers once, the next poll finds nothing listening, and the
      // process started then answers with the same job, continued.
      const restartLine = { phase: 'hub-restart', message: 'Restarting the hub…' }
      firstJobPolls += 1
      if (firstJobPolls === 1) return reply(200, { job_id: 'job-first', phase: 'hub-restart', done: false, error: null, server: null, restarting: false, results: {}, log: [restartLine] })
      if (firstJobPolls === 2) return void request.socket.destroy()
      if (firstJobForgotten) return reply(404, { detail: 'Unknown deployment job.' })
      return reply(200, {
        job_id: 'job-first', phase: 'cli', done: true, error: null, server: null, restarting: false, results: { hub: [], r1: [] },
        log: [restartLine, { phase: 'hub-restart', message: 'The hub restarted.' }, { phase: 'install', message: 'r1: Installing', server: 'r1' }, { phase: 'cli', message: 'hub: Codex 9.9', server: 'hub' }],
      })
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-lossy') {
      const installing = { phase: 'install', message: 'r1: Installing', server: 'r1' }
      lossyJobPolls += 1
      if (lossyJobPolls === 2) return void request.socket.destroy()
      if (lossyJobPolls === 3) return reply(502, { detail: 'Bad Gateway' })
      const done = lossyJobPolls > 3
      return reply(200, { job_id: 'job-lossy', phase: done ? 'complete' : 'install', done, error: null, server: null, log: [installing, ...(done ? [{ phase: 'complete', message: 'r1: Finished.', server: 'r1' }] : [])] })
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-silent') {
      silentJobPolls += 1
      if (silentJobPolls === 1) return reply(200, { job_id: 'job-silent', phase: 'install', done: false, error: null, server: null, log: [{ phase: 'install', message: 'r1: Installing', server: 'r1' }] })
      // A phone that was suspended: more than the two minutes have passed when its next poll is sent.
      if (silentJobPolls === 2) Date.now = () => realNow() + 500_000
      return void request.socket.destroy()
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-all') {
      // The hub restarts as the job's last step: health reports the old instance once more, then the new one.
      staleHubInstance = instances.hub
      instances.hub = `${staleHubInstance}+`
      staleHubInstanceAnswers = 1
      return reply(200, { job_id: 'job-all', phase: 'restart', done: true, error: null, server: null, restarting: true, log: [{ phase: 'redeploy', message: 'r1: Uploading' }, { phase: 'restart', message: 'Restarting the hub…' }] })
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-slow') {
      // One server's deploy that is still running at the first poll.
      slowJobPolls += 1
      const done = slowJobPolls > 1
      return reply(200, { job_id: 'job-slow', phase: done ? 'complete' : 'install', done, error: null, server: null, log: [{ phase: 'install', message: 'Waiting for running work before redeploy' }, ...(done ? [{ phase: 'complete', message: 'Reachable' }] : [])] })
    }
    if (target.path === '/api/admin/remote-servers/deploy/job-1') {
      return reply(200, { job_id: 'job-1', phase: 'complete', done: true, error: null, server: null, cli_failures: redeployCliFailures, log: [{ phase: 'upload', message: 'Uploading' }, { phase: 'complete', message: 'Reachable' }] })
    }
    if (request.method === 'POST' && target.path === '/api/admin/runtimes/codex/update') {
      return reply(200, { output: 'npm install\ncodex-cli 9.9.9', diagnostic: { available: true, version: '9.9.9' } })
    }
    if (request.method === 'POST' && target.path === '/api/admin/runtimes/cursor/update') {
      if (target.key !== 'r1') return reply(422, { detail: [{ msg: 'Input should be claude or codex' }] })
      return reply(200, { output: 'Cursor updated on r1', diagnostic: { backend: 'cursor', version: '9.9.9' } })
    }
    if (target.path === '/api/sessions') return reply(200, { sessions: [session(target.key)] })
    if (target.path === '/api/runtime/catalog') {
      catalogReads.push(request.url!)
      const model = { value: catalogModel || identities[target.key], label: 'Local model' }
      const catalog = { backends: { codex: { models: [model], efforts: [], diagnostic: { message: 'live only' } } } }
      return void (holdCatalog ?? Promise.resolve()).then(() => catalogAvailable ? reply(200, catalog) : reply(503, { detail: 'catalog unavailable' }))
    }
    if (target.path === '/api/jobs' && holdJobs) return void holdJobs.then(() => reply(200, { jobs: [] }))
    if (target.path === '/api/jobs') return reply(200, { jobs: [] })
    reply(404, { detail: `Unhandled test endpoint: ${target.path}` })
  })
}

function session(key: string): Session {
  return {
    id: `chat-${key}`,
    title: `Chat on ${identities[key]}`,
    backend: 'codex',
    archived: false,
    created_at: '2026-09-30T10:00:00Z',
    updated_at: '2026-09-30T10:00:00Z',
  }
}

async function listen(server: Server): Promise<string> {
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve))
  const address = server.address()
  assert(address && typeof address === 'object')
  return `http://127.0.0.1:${address.port}`
}

async function waitFor(condition: () => boolean, message: string): Promise<void> {
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (condition()) return
    await new Promise(resolve => setTimeout(resolve, 10))
  }
  throw new Error(message)
}

const hub = mockServer(path => {
  const remote = /^\/api\/remote\/r1(\/.*)$/.exec(path)
  return remote ? { key: 'r1', path: remote[1] } : { key: 'hub', path }
})
const direct = mockServer(path => ({ key: 'direct', path }))
const originalSetInterval = globalThis.setInterval

try {
  const [hubURL, directURL] = await Promise.all([listen(hub), listen(direct)])
  await AsyncStorage.clear()
  ;(SecureStore as typeof SecureStore & { __resetSecureStore(): void }).__resetSecureStore()
  ;(Notifications as typeof Notifications & { __resetNotifications(): void }).__resetNotifications()

  const timestamp = '2026-09-30T10:00:00.000Z'
  const profile = (id: string, serverURL: string, serverIdentity: string) => ({
    id, name: id, serverURL, serverIdentity, serverConfigured: true, credentialVersion: 1, createdAt: timestamp, updatedAt: timestamp,
  })
  const settings: StoredProfileSettings = {
    schemaVersion: 2,
    activeProfileId: 'remote',
    profiles: [
      profile('hub', hubURL, 'server-hub'),
      profile('remote', `${hubURL}/api/remote/r1`, 'remote-old'),
      profile('direct', directURL, 'direct-old'),
      // A remote whose hub is not saved on this device.
      profile('orphan', 'http://127.0.0.1:9/api/remote/r9', 'orphan-remote'),
    ],
    fontScale: 1,
  }
  await AsyncStorage.setItem('agentsdock.react.settings.v2', JSON.stringify(settings))
  const cache = await import('../storage/cache')
  for (const { id } of settings.profiles) await SecureStore.setItemAsync(cache.profileTokenKey(id, 1), 'token')
  await cache.saveCachedSessions('remote-old', [{ ...session('r1'), id: 'chat-old', title: 'Chat on the old machine' }])

  let refreshTick: (() => void) | undefined
  globalThis.setInterval = ((handler: () => void, delay?: number) => { if (delay === 60_000) refreshTick = handler; return 1 }) as unknown as typeof setInterval
  const { useAppStore } = await import('./useAppStore')
  const remoteProfile = () => useAppStore.getState().profiles.find(value => value.id === 'remote')
  const savedProfile = async (id: string) => (JSON.parse(await AsyncStorage.getItem('agentsdock.react.settings.v2') ?? '{}') as StoredProfileSettings)
    .profiles.find(value => value.id === id)
  const savedIdentity = async (id: string) => (await savedProfile(id))?.serverIdentity

  // The active remote was moved: the hub now routes r1 to a fresh install.
  identities.r1 = 'remote-new'
  let releaseJobs!: () => void
  holdJobs = new Promise(resolve => { releaseJobs = resolve })
  await useAppStore.getState().initialize()
  await waitFor(() => useAppStore.getState().sessions[0]?.title === 'Chat on remote-new', 'the active hub remote did not reconnect under its new identity')
  try {
    await waitFor(() => useAppStore.getState().runtime !== null, 'the model catalog waited for the unrelated jobs request')
  } finally { releaseJobs(); holdJobs = null }
  let state = useAppStore.getState()
  assert.equal(state.activeProfileId, 'remote')
  assert.equal(state.connected, true)
  assert.equal(remoteProfile()?.serverIdentity, 'remote-new')
  assert.equal(state.error, null)
  assert.equal(remoteProfile()?.lastConnectionError, null)
  assert.deepEqual(state.sessions.map(value => value.title), ['Chat on remote-new'])
  assert.equal(await savedIdentity('remote'), 'remote-new')

  // The saved list is picker-only. Reopening before the live reply must share the
  // initial request and a replacement machine must never see these options.
  await useAppStore.getState().switchServerProfile('hub')
  await waitFor(() => useAppStore.getState().runtime?.backends.codex.models[0].value === 'server-hub', 'hub catalog missing')
  const before = catalogReads.length
  let releaseCatalog!: () => void
  holdCatalog = new Promise(resolve => { releaseCatalog = resolve })
  try {
    await useAppStore.getState().switchServerProfile('remote')
    await waitFor(() => catalogReads.length > before, 'no remote catalog request')
    const pending = useAppStore.getState()
    assert.equal(pending.runtime, null)
    assert.equal(pending.cachedModelChoices?.backends.codex.models[0].value, 'remote-new')
    assert.equal(pending.cachedModelChoices?.backends.codex.diagnostic, undefined)
    const reads = [pending.loadModelChoices(false), pending.loadModelChoices(false)]
    releaseCatalog()
    await Promise.all(reads)
    assert.equal(catalogReads.length, before + 1)
    assert.doesNotMatch(catalogReads[before], /refresh=true/)
    assert.equal(useAppStore.getState().runtime?.backends.codex.models[0].value, 'remote-new')
  } finally { releaseCatalog(); holdCatalog = null }

  const priorReads = catalogReads.length
  catalogModel = 'old'
  holdCatalog = new Promise(resolve => { releaseCatalog = resolve })
  try {
    const reads = Array.from({ length: 5 }, () => useAppStore.getState().loadModelChoices(false))
    await waitFor(() => catalogReads.length > priorReads, 'picker did not read the partial catalog')
    holdCatalog = null
    catalogModel = 'new'
    await useAppStore.getState().loadModelChoices(true)
    releaseCatalog()
    await Promise.all(reads)
    assert.equal(useAppStore.getState().runtime?.backends.codex.models[0].value, 'new')
    assert.equal((await cache.loadCachedModelChoices('remote-new'))?.backends.codex.models[0].value, 'new')
    assert.equal(catalogReads.length, priorReads + 2)
    assert.doesNotMatch(catalogReads[priorReads], /refresh=true/)
    assert.match(catalogReads[priorReads + 1], /refresh=true/)
  } finally { releaseCatalog(); holdCatalog = null; catalogModel = '' }

  // Moved again while another profile is active: selecting it accepts the new identity too.
  assert.equal(await useAppStore.getState().switchServerProfile('hub'), true)
  await waitFor(() => useAppStore.getState().connected && useAppStore.getState().activeProfileId === 'hub', 'the hub did not connect')
  identities.r1 = 'remote-newer'
  assert.equal(await useAppStore.getState().switchServerProfile('remote'), true)
  await waitFor(() => useAppStore.getState().sessions[0]?.title === 'Chat on remote-newer', 'a selected hub remote did not reconnect under its new identity')
  state = useAppStore.getState()
  assert.equal(state.connected, true)
  assert.equal(remoteProfile()?.serverIdentity, 'remote-newer')
  assert.equal(state.cachedModelChoices, null)
  assert.equal(state.error, null)
  assert.deepEqual(state.sessions.map(value => value.title), ['Chat on remote-newer'])
  assert.equal(await savedIdentity('remote'), 'remote-newer')

  // A directly addressed server keeps its pinned identity until the user confirms the change.
  await useAppStore.getState().switchServerProfile('direct')
  await waitFor(() => /identity mismatch/i.test(useAppStore.getState().error ?? ''), 'a direct profile identity change was not refused')
  await new Promise(resolve => setTimeout(resolve, 100))
  state = useAppStore.getState()
  assert.equal(state.connected, false)
  assert.equal(state.profiles.find(value => value.id === 'direct')?.serverIdentity, 'direct-old')
  assert.equal(await savedIdentity('direct'), 'direct-old')

  // Inactive servers get a live status dot from the background probe.
  assert.equal(await useAppStore.getState().switchServerProfile('hub'), true)
  await waitFor(() => useAppStore.getState().connected && useAppStore.getState().activeProfileId === 'hub', 'the hub did not reconnect')
  await useAppStore.getState().probeInactiveProfiles()
  state = useAppStore.getState()
  assert.equal(remoteProfile()?.connectionState, 'online')
  // A changed identity is left for selection to settle, not reported as online.
  assert.equal(state.profiles.find(value => value.id === 'direct')?.connectionState, 'cached')
  direct.closeAllConnections?.()
  await new Promise<void>(resolve => direct.close(() => resolve()))
  await useAppStore.getState().probeInactiveProfiles()
  assert.equal(useAppStore.getState().profiles.find(value => value.id === 'direct')?.connectionState, 'offline')

  // Server list actions run on the right server whichever one is active: Redeploy on the hub (asking
  // first while the remote has running chats), Update CLI on the chosen server itself.
  running.r1 = ['chat-busy']
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', false, () => undefined), { redeployed: false, running: 1 })
  healthDown.add('r1')
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', false, () => undefined), { redeployed: false, running: null }, 'an unreachable remote is not assumed idle')
  healthDown.delete('r1')
  assert.deepEqual(redeployRequests, [])
  const progress: string[] = []
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', true, entry => progress.push(entry.message)), { redeployed: true, running: 0, cliFailures: undefined })
  assert.deepEqual(redeployRequests, ['r1'])
  // The user confirmed that the running chat stops; the hub's deploy does not wait for it.
  assert.deepEqual(redeployForced, [true])
  assert.deepEqual(progress, ['Uploading', 'Reachable'])
  // An idle remote is redeployed without a question, so without a confirmation.
  running.r1 = []
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', false, () => undefined), { redeployed: true, running: 0, cliFailures: undefined })
  assert.deepEqual(redeployForced, [true, false])
  // No running chat, but a background agent or shell: the hub's deploy would wait for it, so the question comes
  // first, with 0 running chats, and the confirmed redeploy carries the confirmation.
  backgroundWork.add('r1')
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', false, () => undefined), { redeployed: false, running: 0 })
  assert.deepEqual(redeployForced, [true, false], 'nothing may start before the question is answered')
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', true, () => undefined), { redeployed: true, running: 0, cliFailures: undefined })
  assert.deepEqual(redeployForced, [true, false, true])
  // Update & redeploy all gets the same answer from the hub.
  assert.deepEqual(await useAppStore.getState().updateAndRedeployAll(false, () => undefined), { running: [{ id: 'r1', name: 'r1', running: 0 }], failures: null, hubFirst: false })
  // A hub from before `deploy_waits` knows only the running chats.
  hubReportsDeployWaits = false
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', false, () => undefined), { redeployed: true, running: 0, cliFailures: undefined })
  running.r1 = ['chat-busy']
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', false, () => undefined), { redeployed: false, running: 1 })
  hubReportsDeployWaits = true
  backgroundWork.delete('r1')
  // The redeploy succeeded: the server is up. What its CLI step could not do comes back with it.
  redeployCliFailures = ['Cursor: The cursor installer exited with 22.']
  assert.deepEqual(await useAppStore.getState().redeployHubRemote('remote', true, () => undefined), { redeployed: true, running: 0, cliFailures: redeployCliFailures })
  await assert.rejects(useAppStore.getState().redeployHubRemote('direct', true, () => undefined), /Only servers the hub deployed/)
  // Update & redeploy all is one hub job. Without force it reports the servers with running chats, the hub by
  // its own name; with force it follows the job and resolves only once the hub answers as a new instance.
  running.hub = ['chat-on-hub']
  assert.deepEqual(await useAppStore.getState().updateAndRedeployAll(false, () => undefined),
    { running: [{ id: null, name: 'hub', running: 1 }, { id: 'r1', name: 'r1', running: 1 }], failures: null, hubFirst: false })
  const updateAllProgress: string[] = []
  assert.deepEqual(await useAppStore.getState().updateAndRedeployAll(true, entry => updateAllProgress.push(entry.message)), { running: [], failures: null, hubFirst: false })
  assert.deepEqual(updateAllRequests, [false, false, true])
  assert.deepEqual(updateAllProgress, ['r1: Uploading', 'Restarting the hub…'])
  assert.equal(staleHubInstanceAnswers, 0, 'the store must poll past the stopping process\'s answer')
  // A hub that restarts first in its job says so in its health: the answer to the question carries it, every
  // request asks for that order, and the job is followed under one id through the restart in its middle.
  hubRestartsFirst = true
  assert.deepEqual(await useAppStore.getState().updateAndRedeployAll(false, () => undefined),
    { running: [{ id: null, name: 'hub', running: 1 }, { id: 'r1', name: 'r1', running: 1 }], failures: null, hubFirst: true })
  const hubFirstProgress: Array<[string | undefined, string]> = []
  assert.deepEqual(await useAppStore.getState().updateAndRedeployAll(true, entry => hubFirstProgress.push([entry.server, entry.message])), { running: [], failures: null, hubFirst: true })
  assert.deepEqual(updateAllHubFirst, [true, true, true, true, true], 'an earlier hub ignores the field, so it is always sent')
  assert.deepEqual(hubFirstProgress, [[undefined, 'Restarting the hub…'], [undefined, 'The hub restarted.'], ['r1', 'r1: Installing'], ['hub', 'hub: Codex 9.9']])
  assert.equal(firstJobPolls, 3, 'the poll nothing answered must be retried under the same job id')
  // Followed only after the restart (another device started it): still an update that restarted the hub. The
  // sheet opens while the hub is in that restart, so its first question gets no answer and is asked again.
  runningJobId = 'job-first'
  dropNextListing = true
  const listingsBefore = listings
  assert.deepEqual(await useAppStore.getState().followRunningHubJob(() => undefined), { failures: null, restarted: true })
  assert.equal(listings - listingsBefore, 2, 'the question the restarting hub did not answer must be asked again')
  // An error in place of the list (a proxy in front of the restarting hub) is asked again too.
  failNextListing = true
  assert.deepEqual(await useAppStore.getState().followRunningHubJob(() => undefined), { failures: null, restarted: true })
  // A poll that is lost, and one that meets an error, while a remote installs: the job goes on, so does the follow.
  runningJobId = 'job-lossy'
  const lossy: string[] = []
  assert.deepEqual(await useAppStore.getState().followRunningHubJob(entry => lossy.push(entry.message)), { failures: null, restarted: false })
  assert.deepEqual(lossy, ['r1: Installing', 'r1: Finished.'])
  assert.equal(lossyJobPolls, 4)
  // Nothing answers any more. The five minutes (as long as the hub may take to go on with its job) end with a
  // poll sent after them: the suspended app asks once more before it gives up, and says that the job may still
  // be running.
  runningJobId = 'job-silent'
  try {
    await assert.rejects(useAppStore.getState().followRunningHubJob(() => undefined),
      /^Error: The hub has not answered for 5 minutes \(.+\)\. Its job may still be running: open Servers again to follow it\.$/)
  } finally {
    Date.now = realNow
  }
  assert.equal(silentJobPolls, 3, 'one answered poll, one unanswered before the five minutes and one after them')
  runningJobId = null
  // A hub whose health cannot be read is not asked to start anything: the question would have to guess the order.
  healthDown.add('hub')
  const requestsBefore = updateAllRequests.length
  await assert.rejects(useAppStore.getState().updateAndRedeployAll(false, () => undefined))
  assert.equal(updateAllRequests.length, requestsBefore)
  healthDown.delete('hub')
  // The restarted hub does not have the job: its 404 ends the follow.
  firstJobPolls = 0
  firstJobForgotten = true
  await assert.rejects(useAppStore.getState().updateAndRedeployAll(true, () => undefined), /Unknown deployment job/)
  assert.equal(firstJobPolls, 3)
  hubRestartsFirst = false
  // The Servers sheet opening while the hub runs a job (this app's own after the sheet closed or the app
  // restarted, or one another device started) follows it the same way, through the hub's restart.
  assert.equal(await useAppStore.getState().followRunningHubJob(() => undefined), null, 'a hub that runs no job has nothing to follow')
  runningJobId = 'job-all'
  const followed: string[] = []
  assert.deepEqual(await useAppStore.getState().followRunningHubJob(entry => followed.push(entry.message)), { failures: null, restarted: true })
  assert.deepEqual(followed, ['r1: Uploading', 'Restarting the hub…'])
  assert.equal(staleHubInstanceAnswers, 0, 'a followed job must poll past the stopping process\'s answer too')
  // One server's deploy ends without a hub restart.
  runningJobId = 'job-1'
  redeployCliFailures = undefined
  assert.deepEqual(await useAppStore.getState().followRunningHubJob(() => undefined), { failures: null, restarted: false })
  // The sheet opened again while a job is being followed: one poll loop for both, and the second caller starts
  // from the lines already read.
  runningJobId = 'job-slow'
  const first: string[] = []
  const firstFollow = useAppStore.getState().followRunningHubJob(entry => first.push(entry.message))
  await waitFor(() => first.length === 1, 'the running job\'s first line did not arrive')
  const second: string[] = []
  const secondFollow = useAppStore.getState().followRunningHubJob(entry => second.push(entry.message))
  assert.deepEqual(second, ['Waiting for running work before redeploy'])
  assert.deepEqual(await firstFollow, { failures: null, restarted: false })
  assert.deepEqual(await secondFollow, { failures: null, restarted: false })
  assert.deepEqual(first, ['Waiting for running work before redeploy', 'Reachable'])
  assert.deepEqual(second, first)
  assert.equal(slowJobPolls, 2, 'a reopened sheet must not start a second poll loop')
  runningJobId = null
  running.hub = []
  assert.equal(await useAppStore.getState().updateServerCli('hub', 'codex'), 'codex-cli 9.9.9')
  assert.equal(await useAppStore.getState().updateServerCli('remote', 'cursor'), 'Cursor updated on r1')
  await assert.rejects(useAppStore.getState().updateServerCli('hub', 'cursor'), /Update this AgentsServer/)
  identities.hub = 'server-replaced'
  await assert.rejects(useAppStore.getState().updateServerCli('hub', 'codex'), /different identity/)
  identities.hub = 'server-hub'

  // A catalog that failed at connect is loaded again by the next refresh tick; without it every
  // chat reads "Server model" and the model picker stays disabled.
  catalogAvailable = false
  assert.equal(await useAppStore.getState().switchServerProfile('remote'), true)
  await waitFor(() => useAppStore.getState().connected && useAppStore.getState().activeProfileId === 'remote', 'the remote did not reconnect')
  await new Promise(resolve => setTimeout(resolve, 50))
  assert.equal(useAppStore.getState().runtime, null)
  refreshTick!()
  await new Promise(resolve => setTimeout(resolve, 50))
  assert.equal(useAppStore.getState().error, null, 'a failed background catalog retry must not raise the error banner')
  catalogAvailable = true
  refreshTick!()
  await waitFor(() => useAppStore.getState().runtime !== null, 'a missing catalog was not loaded again')

  // While a remote is active, the inactive hub's probe mirrors its registry, as on the desktop: the remote's row
  // shows the SSH host the hub reaches it by instead of the proxy address. A failed listing raises no banner over
  // the server in use and is read again by the next probe.
  hubRemotes = ['r1']
  failNextListing = true
  await useAppStore.getState().probeInactiveProfiles()
  assert.equal(remoteProfile()?.sshHost, undefined)
  assert.equal(useAppStore.getState().error, null)
  // Edit with a new SSH host: the hub moves r1 there under the same id, so the same profile follows it. A
  // registry list the hub sent before the move must not put the old host back.
  let releaseListing!: () => void
  holdListing = new Promise(resolve => { releaseListing = resolve })
  const listedBeforeMove = listings
  const probing = useAppStore.getState().probeInactiveProfiles()
  await waitFor(() => listings > listedBeforeMove, 'the probe did not read the hub registry again')
  const moveProgress: string[] = []
  await useAppStore.getState().moveHubRemote('remote', { sshHost: 'user@new-host' }, entry => moveProgress.push(entry.message))
  assert.deepEqual(moveRequests, [{ ssh_host: 'user@new-host' }])
  assert.deepEqual(moveProgress, ['Uploading to the new host'])
  releaseListing()
  await probing
  assert.equal(remoteProfile()?.sshHost, 'user@new-host')
  assert.equal(remoteProfile()?.serverURL, `${hubURL}/api/remote/r1`)
  assert.equal((await savedProfile('remote'))?.sshHost, 'user@new-host')
  // The stale list did not count as a mirror; once one completes, unchanged ids are not read again.
  await useAppStore.getState().probeInactiveProfiles()
  const mirroredAt = listings
  await useAppStore.getState().probeInactiveProfiles()
  assert.equal(listings, mirroredAt)
  // A failed deploy has already moved the hub's entry: the profile follows, and the error points to Redeploy.
  moveJob = { error: 'Could not reach the new host.', hold: false }
  await assert.rejects(useAppStore.getState().moveHubRemote('remote', { sshHost: 'user@newer-host' }, () => undefined),
    /Could not reach the new host\. The hub already points this server at the new place/)
  assert.equal(remoteProfile()?.sshHost, 'user@newer-host')
  // Cancel reaches the hub job the move follows.
  moveJob = { error: null, hold: true }
  const polls = moveJobPolls
  const cancelled = assert.rejects(useAppStore.getState().moveHubRemote('remote', { installDir: '/data/agentsdock' }, () => undefined), /Deployment cancelled/)
  await waitFor(() => moveJobPolls > polls, 'the move did not follow its job')
  await useAppStore.getState().cancelHubDeploy()
  await cancelled
  assert.deepEqual(cancelRequests, ['job-move'])
  assert.deepEqual(moveRequests.at(-1), { install_dir: '/data/agentsdock' })
  // The move's deploy succeeded: what its CLI step could not do comes back, a cancel during the step included.
  moveJob = { error: null, hold: false, cliFailures: ['Cursor: The cursor installer exited with 22.', 'CLI update cancelled at Codex.'] }
  assert.deepEqual(await useAppStore.getState().moveHubRemote('remote', { installDir: '/data/agentsdock-2' }, () => undefined), moveJob.cliFailures)
  moveJob = { error: null, hold: false }
  await assert.rejects(useAppStore.getState().moveHubRemote('direct', { sshHost: 'elsewhere' }, () => undefined), /Only servers the hub manages/)
  // Hidden on another device: the hub's ids stay the same and only its hidden ids change, so the inactive hub's
  // probe mirrors the flag. The active remote stays in use.
  await useAppStore.getState().probeInactiveProfiles()
  hiddenRemotes.add('r1')
  await useAppStore.getState().probeInactiveProfiles()
  assert.equal(remoteProfile()?.hidden, true)
  assert.equal((await savedProfile('remote'))?.hidden, true)
  assert.equal(useAppStore.getState().activeProfileId, 'remote')
  // Shown again from this device: the hub gets only the flag, starts no job, and the profile follows.
  await useAppStore.getState().setHubRemoteHidden('remote', false)
  assert.deepEqual(hideRequests, [{ hidden: false }])
  assert.equal(remoteProfile()?.hidden, false)
  assert.ok(!(await savedProfile('remote'))?.hidden)
  await assert.rejects(useAppStore.getState().setHubRemoteHidden('direct', true), /Only servers the hub manages/)
  hubIgnoresHidden = true
  await assert.rejects(useAppStore.getState().setHubRemoteHidden('remote', true), /This hub cannot hide servers yet/)
  assert.equal(remoteProfile()?.hidden, false)
  hubIgnoresHidden = false
  // Renamed on another device: only the hub's names change, so the inactive hub's probe mirrors the name.
  await useAppStore.getState().probeInactiveProfiles()
  const listedBeforeRename = listings
  remoteNames.r1 = 'oci_dev'
  await useAppStore.getState().probeInactiveProfiles()
  assert.equal(listings, listedBeforeRename + 1)
  assert.equal(remoteProfile()?.name, 'oci_dev')
  assert.equal((await savedProfile('remote'))?.name, 'oci_dev')
  // Renamed from this device: the hub gets only the name, and the profile takes the name the hub saved.
  await useAppStore.getState().renameHubRemote('remote', ' gpu_box ')
  assert.deepEqual(renameRequests, [{ name: ' gpu_box ' }])
  assert.equal(remoteProfile()?.name, 'gpu_box')
  assert.equal((await savedProfile('remote'))?.name, 'gpu_box')
  // A rename the hub fails changes nothing here.
  failNextRename = true
  await assert.rejects(useAppStore.getState().renameHubRemote('remote', 'other'), /registry write failed/)
  assert.equal(remoteProfile()?.name, 'gpu_box')
  assert.equal((await savedProfile('remote'))?.name, 'gpu_box')
  await assert.rejects(useAppStore.getState().renameHubRemote('direct', 'other'), /Only servers the hub manages/)
  // The hub dropped the active remote: its profile stays while it is in use, and the probe keeps reading the registry.
  hubRemotes = []
  await useAppStore.getState().probeInactiveProfiles()
  assert.ok(remoteProfile())
  const keptAt = listings
  await useAppStore.getState().probeInactiveProfiles()
  assert.ok(listings > keptAt)
  hubRemotes = null

  // The hub's token was rotated on the server: the old copy the active remote holds now gets 401. A new hub
  // token entered in the app reaches the hub's remotes and the active remote reconnects with it, while a
  // directly addressed server keeps its own token.
  requiredToken = 'hub-new'
  await useAppStore.getState().updateServerProfile('hub', { accessToken: 'hub-new' })
  const storedToken = (id: string) => {
    const profile = useAppStore.getState().profiles.find(value => value.id === id)!
    return cache.loadProfileToken(profile.id, profile.credentialVersion)
  }
  assert.equal(await storedToken('remote'), 'hub-new')
  assert.equal(await storedToken('direct'), 'token')
  remoteTokens.length = 0
  await waitFor(() => useAppStore.getState().connected && useAppStore.getState().activeProfileId === 'remote' && remoteTokens.includes('hub-new'), 'the active remote did not reconnect with the new hub token')
  assert.ok(!remoteTokens.includes('token'), 'the reconnected remote still sent the old token')
  // Applying the hub's unchanged token needs no remote, even an unreachable one.
  healthDown.add('r1')
  await useAppStore.getState().updateServerProfile('hub', { accessToken: 'hub-new' })
  healthDown.delete('r1')

  // Removing the active hub remote switches to the hub, unregisters it there, then drops its profile.
  assert.equal(useAppStore.getState().activeProfileId, 'remote')
  await useAppStore.getState().removeServerProfile('remote')
  assert.deepEqual(removeRequests, ['hub'])
  assert.equal(useAppStore.getState().activeProfileId, 'hub')
  assert.ok(!useAppStore.getState().profiles.some(value => value.id === 'remote'))

  // The hub lists r1 again, so a refresh adds its profile back. A refresh that listed r1 before the
  // next removal's DELETE must not bring the removed profile back once that listing arrives.
  hubRemotes = ['r1']
  // The reconcile reads the stored health, so the first refresh only stores the capability.
  await useAppStore.getState().refreshSessions()
  await useAppStore.getState().refreshSessions()
  const listedRemote = () => useAppStore.getState().profiles.find(value => value.serverURL === `${hubURL}/api/remote/r1`)
  await waitFor(() => Boolean(listedRemote()), 'the hub reconcile did not add r1')
  let release!: () => void
  holdListing = new Promise(resolve => { release = resolve })
  const listed = listings
  await useAppStore.getState().refreshSessions()
  await waitFor(() => listings > listed, 'the refresh did not list the hub remotes')
  await useAppStore.getState().removeServerProfile(listedRemote()!.id)
  release()
  await new Promise(resolve => setTimeout(resolve, 100))
  assert.equal(listedRemote(), undefined, 'a listing from before the DELETE recreated the removed remote')
  assert.deepEqual(removeRequests, ['hub', 'hub'])

  // Always-On Delegated Hub store actions: configure with syncAuth, classify direct vs delegated sub-remotes,
  // copy auth on demand, and disable cleanly while reconciling hub profiles.
  hubRemotes = ['r1']
  await useAppStore.getState().refreshSessions()
  await useAppStore.getState().refreshSessions()
  const r1BeforeDelegate = () => useAppStore.getState().profiles.find(value => value.serverURL === `${hubURL}/api/remote/r1`)
  await waitFor(() => Boolean(r1BeforeDelegate()), 'r1 profile not reconciled before delegated hub test')
  const setRes = await useAppStore.getState().setDelegatedHub(r1BeforeDelegate()!.id, { syncAuth: true })
  assert.equal(setRes.delegated_hub.active, true)
  assert.deepEqual(setRes.auth_sync?.synced, ['claude', 'gemini', 'cursor', 'codex'])
  assert.deepEqual(delegatedSetRequests, [{ remote_id: 'r1', sync_auth: true }])
  const info = await useAppStore.getState().getDelegatedHub()
  assert.equal(info?.status.active, true)
  assert.deepEqual(info?.directRemoteIds, ['r1'])
  assert.deepEqual(info?.delegatedRemoteIds, ['r2'])
  assert.ok(useAppStore.getState().profiles.some(value => value.serverURL === `${hubURL}/api/remote/r2`), 'delegated sub-remote r2 should reconcile into profiles')
  const synced = await useAppStore.getState().syncDelegatedHubAuth()
  assert.deepEqual(synced.synced, ['claude', 'codex'])
  assert.equal(delegatedSyncRequests.length, 1)
  const cleared = await useAppStore.getState().clearDelegatedHub()
  assert.equal(cleared.active, false)
  assert.equal(delegatedClearCount, 1)
  assert.ok(!useAppStore.getState().profiles.some(value => value.serverURL === `${hubURL}/api/remote/r2`), 'disabling delegated hub should remove delegated sub-remote r2')

  // A remote whose hub is not saved here is removed from this device without a hub request.
  await useAppStore.getState().removeServerProfile('orphan')
  assert.ok(!useAppStore.getState().profiles.some(value => value.id === 'orphan'))
  assert.deepEqual(removeRequests, ['hub', 'hub'])

  console.log('hub remote identity store regressions passed')
} finally {
  globalThis.setInterval = originalSetInterval
  for (const server of [hub, direct]) {
    server.closeAllConnections?.()
    await new Promise<void>(resolve => server.close(() => resolve()))
  }
}
