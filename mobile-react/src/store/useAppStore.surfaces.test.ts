import assert from 'node:assert/strict'
import { AppState as NativeAppState, Linking } from 'react-native'
import type { Health, PublicServerProfile, Session, Surface } from '../types'
import { client, useAppStore } from './useAppStore'

const timestamp = '2026-10-03T12:00:00.000Z'
const session = (id: string, patch: Partial<Session> = {}): Session => ({
  id, title: `Title ${id}`, backend: 'codex', archived: false, created_at: timestamp, updated_at: timestamp,
  latest_event_seq: 1, latest_agent_event_seq: 1, last_read_agent_event_seq: 1, manual_unread: false, ...patch,
})
const surface = (patch: Partial<Surface>): Surface => ({
  id: 'term_1', kind: 'terminal', name: null, folder: 'Research', cwd: '/work/research', url: null, page_title: null,
  created_at: timestamp, updated_at: timestamp, ...patch,
})
const profile = (id: string, serverURL: string, serverIdentity: string): PublicServerProfile => ({
  id, name: id, serverURL, serverIdentity, serverConfigured: true,
  credentialVersion: 1, createdAt: timestamp, updatedAt: timestamp,
  hasAccessToken: false, connectionState: 'online', cachedUnreadCount: 0,
})
let health: Health = { ok: true, server_identity: 'uninitialized', api_contract_version: 8, active: [], default_cwd: '/home/default', surfaces_revision: 1 }
const chats = [
  session('chat-old', { folder: 'Research', cwd: '/work/older', created_at: '2026-09-01T00:00:00Z' }),
  session('chat-new', { folder: 'Research', cwd: '/work/newer', created_at: '2026-09-02T00:00:00Z' }),
]
let stored: Surface[] = [surface({ id: 'term_1' }), surface({ id: 'browser_1', kind: 'browser', folder: 'General', cwd: null, url: 'https://docs.example', page_title: 'Docs' })]
const calls: Array<[string, unknown]> = []
let listCalls = 0

const appState = NativeAppState as typeof NativeAppState & { __emitAppState(state: string): void }
client.markValidated()
client.health = async () => health
client.sessions = async () => chats
client.listSurfaces = async () => { listCalls += 1; return stored }
client.createSurface = async input => {
  calls.push(['create', input])
  return surface({ id: `${input.kind === 'terminal' ? 'term' : 'browser'}_new`, kind: input.kind, folder: input.folder, cwd: input.cwd ?? null })
}
client.updateSurface = async (id, patch) => {
  calls.push(['update', [id, patch]])
  return { ...stored.find(item => item.id === id)!, ...patch, updated_at: '2026-10-04T00:00:00Z' }
}
client.deleteSurface = async id => { calls.push(['delete', id]) }
client.reorderSurfaces = async ids => {
  calls.push(['reorder', ids])
  const chosen = new Set(ids); const listed = ids[Symbol.iterator]()
  const previous = stored
  stored = previous.map(item => { if (!chosen.has(item.id)) return item; const next = listed.next().value; return previous.find(candidate => candidate.id === next)! })
  return stored
}
client.sessionPage = async () => { throw new Error('not needed') }
globalThis.fetch = async () => { throw new Error('Unexpected network request in surfaces regression') }

appState.__emitAppState('active')
useAppStore.setState({
  initialized: true,
  activeProfileId: 'uninitialized',
  profiles: [profile('uninitialized', 'http://127.0.0.1:7850', 'uninitialized'), profile('other', 'https://other.example', 'identity-other')],
  profileGeneration: 0,
  serverConfigured: true,
  connected: true,
  connecting: false,
  workspaceAdopting: false,
  health,
  sessions: chats,
  selectedSessionId: null,
  surfaces: [],
  selectedSurfaceId: 'term_gone',
  error: null,
  reconnect: async () => {
    client.markValidated()
    useAppStore.setState({ connected: true, connecting: false })
  },
})

// Reading the server's tabs forgets a selection that is gone.
await useAppStore.getState().refreshSurfaces()
assert.deepEqual(useAppStore.getState().surfaces.map(item => item.id), ['term_1', 'browser_1'])
assert.equal(useAppStore.getState().selectedSurfaceId, null)

// The chat-list refresh re-reads tabs only when the server's revision moved.
listCalls = 0
await useAppStore.getState().refreshSessions()
assert.equal(listCalls, 0, 'an unchanged revision spares the fetch')
health = { ...health, surfaces_revision: 2 }
await useAppStore.getState().refreshSessions()
assert.equal(listCalls, 1, 'a moved revision re-reads the tabs')
await useAppStore.getState().refreshSessions()
assert.equal(listCalls, 1)
// Connecting and the runtime refresh store health too; a revision they saw first still loads the tabs.
health = { ...health, surfaces_revision: 3 }
useAppStore.setState({ health })
await useAppStore.getState().refreshSessions()
assert.equal(listCalls, 2, 'a revision stored by another health reader still re-reads the tabs')
// After a server switch nothing is loaded yet, whatever health already says.
useAppStore.setState({ surfaces: [], surfacesRevision: null, health })
await useAppStore.getState().refreshSessions()
assert.equal(listCalls, 3, 'the first poll on a server loads its tabs')
assert.deepEqual(useAppStore.getState().surfaces.map(item => item.id), ['term_1', 'browser_1'])

// A new terminal starts in the folder's newest chat directory and is selected.
assert.equal(await useAppStore.getState().createSurface('terminal', 'Research'), true)
assert.deepEqual(calls.at(-1), ['create', { kind: 'terminal', folder: 'Research', cwd: '/work/newer' }])
assert.equal(useAppStore.getState().selectedSurfaceId, 'term_new')
assert.equal(await useAppStore.getState().createSurface('browser', 'Ideas'), true)
assert.deepEqual(calls.at(-1), ['create', { kind: 'browser', folder: 'Ideas', cwd: null }])
assert.equal(await useAppStore.getState().createSurface('terminal', 'Ideas'), true)
assert.deepEqual(calls.at(-1), ['create', { kind: 'terminal', folder: 'Ideas', cwd: '/home/default' }])

// On a hub-proxied remote the terminal names no directory, so the shell opens at that account's home.
const directServerURL = useAppStore.getState().serverURL
useAppStore.setState({ serverURL: 'http://127.0.0.1:7850/api/remote/7a727afff743' })
assert.equal(await useAppStore.getState().createSurface('terminal', 'Research'), true)
assert.deepEqual(calls.at(-1), ['create', { kind: 'terminal', folder: 'Research', cwd: null }])
useAppStore.setState({ serverURL: directServerURL })

// A web link opens the browser tab already showing it (addresses compare parsed), else a new tab in the chat's folder.
useAppStore.setState({ surfaces: stored, selectedSurfaceId: null })
const createsBefore = calls.length
await useAppStore.getState().openLinkInBrowser('https://docs.example/', 'chat-new')
assert.equal(calls.length, createsBefore, 'the tab already showing the page is reused')
assert.equal(useAppStore.getState().selectedSurfaceId, 'browser_1')
await useAppStore.getState().openLinkInBrowser('https://example.com/page', 'chat-new')
assert.deepEqual(calls.at(-1), ['create', { kind: 'browser', folder: 'Research', cwd: null, url: 'https://example.com/page' }])
assert.equal(useAppStore.getState().selectedSurfaceId, 'browser_new')
await useAppStore.getState().openLinkInBrowser('https://example.com/other', null)
assert.deepEqual(calls.at(-1), ['create', { kind: 'browser', folder: 'General', cwd: null, url: 'https://example.com/other' }])
// When the tab cannot be created the link still opens, in the system browser.
const opened: string[] = []
Linking.openURL = async (url: string) => { opened.push(url) }
const createSurfaceBefore = client.createSurface
client.createSurface = async () => { throw new Error('refused') }
await useAppStore.getState().openLinkInBrowser('https://example.com/refused', null)
assert.deepEqual(opened, ['https://example.com/refused'])
client.createSurface = createSurfaceBefore
useAppStore.setState({ error: null })

// Renames and page records go through the server; the server's copy wins.
await useAppStore.getState().updateSurface('browser_1', { name: 'GitHub' })
assert.deepEqual(calls.at(-1), ['update', ['browser_1', { name: 'GitHub' }]])
assert.equal(useAppStore.getState().surfaces.find(item => item.id === 'browser_1')?.updated_at, '2026-10-04T00:00:00Z')

// Selecting a tab, then a chat, leaves the tab.
useAppStore.getState().selectSurface('browser_1')
assert.equal(useAppStore.getState().selectedSurfaceId, 'browser_1')
useAppStore.getState().selectSurface('nope')
assert.equal(useAppStore.getState().selectedSurfaceId, null)
useAppStore.getState().selectSurface('browser_1')
const initialSelect = useAppStore.getState().selectSession('chat-new').catch(() => undefined)
assert.equal(useAppStore.getState().selectedSessionId, 'chat-new')
assert.equal(useAppStore.getState().selectedSurfaceId, null)
await initialSelect

// Closing removes locally first and clears its selection.
useAppStore.getState().selectSurface('term_1')
await useAppStore.getState().removeSurface('term_1')
assert.deepEqual(calls.at(-1), ['delete', 'term_1'])
assert.equal(useAppStore.getState().surfaces.some(item => item.id === 'term_1'), false)
assert.equal(useAppStore.getState().selectedSurfaceId, null)

// Reordering tabs: the listed tabs take their current slots in the new order, first locally, then from the server.
stored = [surface({ id: 'term_a', folder: 'Research' }), surface({ id: 'browser_g', kind: 'browser', folder: 'General', cwd: null }), surface({ id: 'term_b', folder: 'Research' })]
useAppStore.setState({ surfaces: stored, selectedSurfaceId: null })
const reordering = useAppStore.getState().reorderSurfaces(['term_b', 'term_a'])
assert.deepEqual(useAppStore.getState().surfaces.map(item => item.id), ['term_b', 'browser_g', 'term_a'], 'the reorder shows before the server answers')
await reordering
assert.deepEqual(calls.at(-1), ['reorder', ['term_b', 'term_a']])
assert.deepEqual(useAppStore.getState().surfaces.map(item => item.id), ['term_b', 'browser_g', 'term_a'])
// An id the store does not know is ignored without a request.
const before = calls.length
await useAppStore.getState().reorderSurfaces(['term_b', 'term_unknown'])
assert.equal(calls.length, before)

// A server without the tabs route leaves the list alone and raises no error.
stored = useAppStore.getState().surfaces
client.listSurfaces = async () => { throw new Error('Not Found') }
await useAppStore.getState().refreshSurfaces()
assert.deepEqual(useAppStore.getState().surfaces, stored)
assert.equal(useAppStore.getState().error, null)

// Background session selection and deleting either the selected or a non-selected chat preserve the active surface tab.
useAppStore.setState({ surfaces: [surface({ id: 'term_keep' }), surface({ id: 'browser_keep', kind: 'browser' })], selectedSurfaceId: 'term_keep', sessions: chats, selectedSessionId: 'chat-old', syncStatus: 'live' })
client.deleteSession = async () => ({ deleted: true }) as never
// Deleting a non-selected session leaves both the selected chat's sync state and the open surface tab untouched.
let sessionPageCalls = 0
const originalSessionPage = client.sessionPage
client.sessionPage = async (...args) => { sessionPageCalls += 1; return originalSessionPage.apply(client, args) }
await useAppStore.getState().deleteSession('chat-new')
assert.equal(useAppStore.getState().selectedSessionId, 'chat-old')
assert.equal(useAppStore.getState().selectedSurfaceId, 'term_keep')
assert.equal(useAppStore.getState().syncStatus, 'live')
assert.equal(sessionPageCalls, 0, 'deleting a non-selected chat must not re-select or re-sync the selected chat')
client.sessionPage = originalSessionPage

useAppStore.setState({ sessions: chats, selectedSessionId: 'chat-old', selectedSurfaceId: 'term_keep' })
void useAppStore.getState().selectSession('chat-new', undefined, { preserveSurface: true }).catch(() => undefined)
assert.equal(useAppStore.getState().selectedSessionId, 'chat-new')
assert.equal(useAppStore.getState().selectedSurfaceId, 'term_keep')

await useAppStore.getState().deleteSession('chat-new')
assert.equal(useAppStore.getState().selectedSessionId, 'chat-old')
assert.equal(useAppStore.getState().selectedSurfaceId, 'term_keep')

// A stale refreshSurfaces response does not overwrite a newer local mutation.
let resolveStaleRefresh!: (items: Surface[]) => void
client.listSurfaces = () => new Promise<Surface[]>(resolve => { resolveStaleRefresh = resolve })
const staleRefresh = useAppStore.getState().refreshSurfaces()
await useAppStore.getState().removeSurface('term_keep')
assert.equal(useAppStore.getState().surfaces.some(item => item.id === 'term_keep'), false)
resolveStaleRefresh([surface({ id: 'term_keep' }), surface({ id: 'browser_keep', kind: 'browser' })])
await staleRefresh
assert.equal(useAppStore.getState().surfaces.some(item => item.id === 'term_keep'), false, 'stale refresh must not resurrect deleted surface')

// Another server's tabs are not this one's: switching profiles starts with none.
useAppStore.getState().selectSurface('browser_keep')
assert.equal(await useAppStore.getState().switchServerProfile('other'), true)
assert.deepEqual(useAppStore.getState().surfaces, [])
assert.equal(useAppStore.getState().selectedSurfaceId, null)

// Concurrent updateSurface calls merge per-field so an older folder write does not clobber a newer URL edit,
// and reorderSurfaces preserves concurrent field mutations instead of overwriting them with stale server snapshots.
client.markValidated()
const gen = useAppStore.getState().profileGeneration
useAppStore.setState({
  connected: true,
  connecting: false,
  workspaceAdopting: false,
  surfaces: [
    surface({ id: 'browser_race', kind: 'browser', folder: 'Research', url: 'https://initial.example', page_title: 'Initial' }),
    surface({ id: 'term_race', kind: 'terminal', folder: 'Research' }),
  ],
  surfacesRevision: 4,
  selectedSurfaceId: 'browser_race',
  error: null,
})
let resolveFolderPatch!: (value: Surface) => void
let resolveReorder!: (value: Surface[]) => void
client.updateSurface = async (id, patch) => {
  if ('folder' in patch) return new Promise<Surface>(resolve => { resolveFolderPatch = resolve })
  return surface({ id, kind: 'browser', folder: 'Research', url: patch.url ?? 'https://initial.example', page_title: 'Navigated', updated_at: '2026-10-05T00:00:00Z' })
}
client.reorderSurfaces = async () => new Promise<Surface[]>(resolve => { resolveReorder = resolve })
const folderUpdate = useAppStore.getState().updateSurface('browser_race', { folder: 'General' }, gen)
const urlOk = await useAppStore.getState().updateSurface('browser_race', { url: 'https://navigated.example' }, gen)
assert.equal(urlOk, true)
resolveFolderPatch(surface({ id: 'browser_race', kind: 'browser', folder: 'General', url: 'https://initial.example', updated_at: '2026-10-04T00:00:00Z' }))
assert.equal(await folderUpdate, true)
assert.equal(useAppStore.getState().surfaces.find(item => item.id === 'browser_race')?.folder, 'General')
assert.equal(useAppStore.getState().surfaces.find(item => item.id === 'browser_race')?.url, 'https://navigated.example')

// Reorder concurrent with an edit keeps the new order AND the concurrent URL edit.
const reorderInFlight = useAppStore.getState().reorderSurfaces(['term_race', 'browser_race'], gen)
await useAppStore.getState().updateSurface('browser_race', { url: 'https://after-reorder.example' }, gen)
resolveReorder([
  surface({ id: 'term_race', kind: 'terminal', folder: 'Research' }),
  surface({ id: 'browser_race', kind: 'browser', folder: 'General', url: 'https://stale-before-edit.example' }),
])
await reorderInFlight
assert.deepEqual(useAppStore.getState().surfaces.map(item => item.id), ['term_race', 'browser_race'])
assert.equal(useAppStore.getState().surfaces.find(item => item.id === 'browser_race')?.url, 'https://after-reorder.example')

// A failed updateSurface resets surfacesRevision to null and returns false.
client.updateSurface = async () => { throw new Error('server rejected') }
client.listSurfaces = async () => { throw new Error('offline') }
assert.equal(await useAppStore.getState().updateSurface('browser_race', { name: 'Bad' }, gen), false)
assert.equal(useAppStore.getState().surfacesRevision, null)
useAppStore.setState({ error: null })

// openLinkInBrowser does NOT fall back to the system browser if the user switched profiles mid-flight.
opened.length = 0
let rejectCreate!: (error: Error) => void
client.createSurface = () => new Promise<Surface>((_resolve, reject) => { rejectCreate = reject })
const openingLink = useAppStore.getState().openLinkInBrowser('https://switched-away.example', null)
useAppStore.setState({ activeProfileId: 'uninitialized', profileGeneration: gen + 1 })
rejectCreate(new Error('stale profile'))
await openingLink
assert.deepEqual(opened, [])

console.log('useAppStore surfaces ok')
