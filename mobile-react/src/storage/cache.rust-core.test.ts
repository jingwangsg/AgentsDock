import assert from 'node:assert/strict'
import AsyncStorage from '@react-native-async-storage/async-storage'
import * as RustCore from 'agentsdock-rust-core'
import { SNAPSHOT_CACHE_VERSION } from '../lib/history'
import { CACHE_SNAPSHOT_SESSION_LIMIT } from '../lib/cache-migration'
import type { Event, Session, Snapshot } from '../types'
import {
  cleanupCacheNamespace,
  loadCachedSessions,
  loadSnapshot,
  migrateCacheNamespace,
  prepareSnapshotCacheGeneration,
  purgeCacheNamespace,
  removeSnapshot,
  saveCachedSessions,
  saveSnapshot,
} from './cache'

type RustCoreMockModule = typeof RustCore & {
  __setRustCoreMock(handlers: {
    available?: boolean
    engineDispatch?: (command: Record<string, unknown>) => Promise<{
      ok: boolean
      error?: string | null
      data?: unknown
      revision?: number
    } | null>
  }): void
  __resetRustCoreMock(): void
}

const rustMock = RustCore as RustCoreMockModule
const rustPrefs = new Map<string, string>()
let supportDeleteCommands = true
const dispatchedTypes: string[] = []

function installRustPrefStore(): void {
  rustMock.__setRustCoreMock({
    available: true,
    engineDispatch: async command => {
      const type = String(command.type ?? '')
      dispatchedTypes.push(type)
      if (type === 'get_pref') {
        const key = String(command.key ?? '')
        return { ok: true, data: { key, value: rustPrefs.get(key) ?? null } }
      }
      if (type === 'set_pref') {
        const key = String(command.key ?? '')
        const value = String(command.value ?? '')
        rustPrefs.set(key, value)
        return { ok: true, data: { saved: true, key } }
      }
      if (type === 'delete_pref') {
        if (!supportDeleteCommands) return { ok: false, error: 'unknown command: delete_pref' }
        const key = String(command.key ?? '')
        rustPrefs.delete(key)
        return { ok: true, data: { deleted: true, key } }
      }
      if (type === 'delete_pref_prefix') {
        if (!supportDeleteCommands) return { ok: false, error: 'unknown command: delete_pref_prefix' }
        const prefix = String(command.prefix ?? '')
        for (const key of [...rustPrefs.keys()]) {
          if (key.startsWith(prefix)) rustPrefs.delete(key)
        }
        return { ok: true, data: { deleted: true, prefix } }
      }
      return { ok: false, error: `unsupported ${type}` }
    },
  })
}

function makeEvent(sessionId: string, seq: number): Event {
  return {
    id: `${sessionId}-ev-${seq}`,
    session_id: sessionId,
    seq,
    type: 'assistant_text',
    ts: '2026-12-05T00:00:00Z',
    text: `Event ${seq}`,
  }
}

function makeSnapshot(sessionId: string, cacheVersion: number | undefined = SNAPSHOT_CACHE_VERSION): Snapshot {
  return {
    cacheVersion,
    session: { id: sessionId, title: sessionId, backend: 'codex' },
    events: [makeEvent(sessionId, 1)],
    queuedTurns: [],
    files: [],
    filesTotal: 0,
    hasMore: false,
    latestSeq: 1,
    cachedAt: Date.now(),
  }
}

await AsyncStorage.clear()
rustPrefs.clear()
installRustPrefStore()

try {
  // 1. prepareSnapshotCacheGeneration clears old-generation Rust SQLite snapshot keys while keeping sessions
  rustPrefs.set('snapshot:gen-ns:old-chat', JSON.stringify(makeSnapshot('old-chat', 1)))
  rustPrefs.set('sessions:gen-ns', JSON.stringify([{ id: 'keep-me', title: 'Keep', backend: 'codex' } satisfies Session]))
  await AsyncStorage.setItem('agentsdock.react.snapshot.gen-ns.old-chat', 'legacy-raw')
  await prepareSnapshotCacheGeneration()
  assert.equal(rustPrefs.has('snapshot:gen-ns:old-chat'), false, 'old-generation Rust snapshot must be purged')
  assert.equal(rustPrefs.has('sessions:gen-ns'), true, 'sessions pref must survive snapshot generation reset')
  assert.ok(dispatchedTypes.includes('delete_pref_prefix'))

  // 2. loadSnapshot on !trusted deletes from Rust SQLite as well as AsyncStorage
  rustPrefs.set('snapshot:trust-ns:bad-snap', JSON.stringify(makeSnapshot('bad-snap', SNAPSHOT_CACHE_VERSION - 1)))
  await AsyncStorage.setItem('agentsdock.react.snapshot.trust-ns.bad-snap', JSON.stringify(makeSnapshot('bad-snap', SNAPSHOT_CACHE_VERSION - 1)))
  assert.equal(await loadSnapshot('trust-ns', 'bad-snap'), null)
  assert.equal(rustPrefs.has('snapshot:trust-ns:bad-snap'), false, 'untrusted snapshot must be removed from Rust SQLite')
  assert.equal(await AsyncStorage.getItem('agentsdock.react.snapshot.trust-ns.bad-snap'), null)

  // 3. writeSnapshot LRU eviction beyond CACHE_SNAPSHOT_SESSION_LIMIT evicts from Rust SQLite too
  const lruTotal = CACHE_SNAPSHOT_SESSION_LIMIT + 3
  for (let i = 0; i < lruTotal; i += 1) {
    await saveSnapshot('lru-ns', makeSnapshot(`lru-${i}`))
  }
  for (let i = 0; i < 3; i += 1) {
    assert.equal(rustPrefs.has(`snapshot:lru-ns:lru-${i}`), false, `evicted snapshot lru-${i} must be removed from Rust SQLite`)
    assert.equal(await loadSnapshot('lru-ns', `lru-${i}`), null)
  }
  assert.equal(rustPrefs.has(`snapshot:lru-ns:lru-${lruTotal - 1}`), true)

  // 4. deleteSnapshot deletes via delete_pref, and gracefully falls back to empty set_pref on older native binaries
  await saveSnapshot('del-ns', makeSnapshot('del-1'))
  assert.equal(rustPrefs.has('snapshot:del-ns:del-1'), true)
  await removeSnapshot('del-ns', 'del-1')
  assert.equal(rustPrefs.has('snapshot:del-ns:del-1'), false, 'deleteSnapshot must remove Rust SQLite key via delete_pref')

  supportDeleteCommands = false
  await saveSnapshot('del-ns', makeSnapshot('del-legacy'))
  await removeSnapshot('del-ns', 'del-legacy')
  assert.equal(rustPrefs.get('snapshot:del-ns:del-legacy'), '', 'older binary fallback must clear key cleanly')
  assert.equal(await loadSnapshot('del-ns', 'del-legacy'), null)
  supportDeleteCommands = true

  // 5. performCacheNamespaceMigration / readNamespacePayload reads Rust-only source, writes target Rust SQLite, deletes source on cleanup
  const rustOnlySession: Session = { id: 'rust-only-chat', title: 'Rust Only', backend: 'codex' }
  rustPrefs.set('sessions:src-rust', JSON.stringify([rustOnlySession]))
  rustPrefs.set('snapshot:src-rust:rust-only-chat', JSON.stringify(makeSnapshot('rust-only-chat')))
  const staged = await migrateCacheNamespace('src-rust', 'dst-rust')
  assert.equal(staged.migrated, true)
  assert.equal(staged.sourceSessionCount, 1)
  assert.equal(rustPrefs.has('sessions:dst-rust'), true, 'migrated sessions must be written to target Rust SQLite')
  assert.equal(rustPrefs.has('snapshot:dst-rust:rust-only-chat'), true, 'migrated snapshot must be written to target Rust SQLite')
  assert.equal((await loadCachedSessions('dst-rust'))[0]?.id, 'rust-only-chat')
  assert.equal((await loadSnapshot('dst-rust', 'rust-only-chat'))?.session.id, 'rust-only-chat')
  // Source stays until cleanup
  assert.equal(rustPrefs.has('sessions:src-rust'), true)

  const cleaned = await cleanupCacheNamespace('src-rust', 'dst-rust')
  assert.equal(cleaned.sourceCleaned, true)
  assert.equal(rustPrefs.has('sessions:src-rust'), false, 'cleanupCacheNamespace must remove source sessions from Rust SQLite')
  assert.equal(rustPrefs.has('snapshot:src-rust:rust-only-chat'), false, 'cleanupCacheNamespace must remove source snapshot from Rust SQLite')

  // 6. purgeCacheNamespace purges verified Rust SQLite keys without touching target or malformed rows
  await saveCachedSessions('purge-src', [{ id: 'purge-chat', title: 'Purge Me', backend: 'codex' }])
  await saveSnapshot('purge-src', makeSnapshot('purge-chat'))
  await AsyncStorage.setItem('agentsdock.react.snapshot.purge-src.corrupt', 'not-json')
  const migratedForPurge = await migrateCacheNamespace('purge-src', 'purge-dst')
  const removedCount = await purgeCacheNamespace('purge-src', migratedForPurge.verifiedSourceKeys)
  assert.ok(removedCount > 0)
  assert.equal(rustPrefs.has('sessions:purge-src'), false, 'purgeCacheNamespace must purge source sessions from Rust SQLite')
  assert.equal(rustPrefs.has('snapshot:purge-src:purge-chat'), false, 'purgeCacheNamespace must purge source snapshot from Rust SQLite')
  assert.equal(await AsyncStorage.getItem('agentsdock.react.snapshot.purge-src.corrupt'), 'not-json')
  assert.equal((await loadCachedSessions('purge-dst'))[0]?.id, 'purge-chat')

  console.log('mobile cache Rust SQLite synchronization tests passed')
} finally {
  rustMock.__resetRustCoreMock()
}
