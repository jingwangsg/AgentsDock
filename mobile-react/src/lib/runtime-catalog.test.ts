import assert from 'node:assert/strict'
import test from 'node:test'
import type { Health, RuntimeCatalog } from '../types'
import { runtimeChipLabel } from './runtime-chip'
import { readyChatBackends,
  cursorBackendAvailable,
  cursorBackendSupported,
  cursorBackendUnavailableReason,
  isBackendLocked,
  runtimeCatalogOptions,
  runtimeEffortAfterModelChange,
  runtimeEffortOptions,
  runtimeSelectionError,
  selectableChatBackends,
} from './runtime-catalog'

const catalog: RuntimeCatalog = {
  backends: {
    codex: {
      default_model: 'gpt-5.6-sol',
      default_effort: 'medium',
      models: [
        { value: 'gpt-5.6-sol', label: 'GPT-5.6-Sol' },
        { value: 'gpt-5.6-luna', label: 'GPT-5.6-Luna' },
      ],
      efforts: [
        { value: 'medium', label: 'Medium' },
        { value: 'high', label: 'High' },
      ],
    },
  },
}

test('server default explains why the concrete default also appears', () => {
  assert.deepEqual(runtimeCatalogOptions(catalog, 'codex', 'models'), [
    { value: '', label: 'Server default (GPT-5.6-Sol)' },
    { value: 'gpt-5.6-sol', label: 'GPT-5.6-Sol' },
    { value: 'gpt-5.6-luna', label: 'GPT-5.6-Luna' },
  ])
})

test('runtime choices preserve an advertised default without duplicate sentinels', () => {
  const advertised: RuntimeCatalog = {
    backends: {
      codex: {
        ...catalog.backends.codex,
        models: [
          { value: '', label: 'Automatic' },
          { value: 'gpt-5.6-sol', label: 'GPT-5.6-Sol' },
          { value: 'gpt-5.6-sol', label: 'Duplicate' },
        ],
      },
    },
  }
  assert.deepEqual(runtimeCatalogOptions(advertised, 'codex', 'models'), [
    { value: '', label: 'Automatic (GPT-5.6-Sol)' },
    { value: 'gpt-5.6-sol', label: 'GPT-5.6-Sol' },
  ])
})

test('a saved custom value stays visible while the catalog reloads', () => {
  assert.deepEqual(runtimeCatalogOptions(null, 'codex', 'models', 'custom-model'), [
    { value: '', label: 'Loading model choices…' },
    { value: 'custom-model', label: 'custom-model' },
  ])
})

test('model descriptions from the server pass through untouched', () => {
  const described: RuntimeCatalog = {
    backends: {
      claude: {
        default_model: 'sonnet',
        default_effort: null,
        models: [{ value: 'opus', label: 'Opus 5.5', description: 'Most capable for ambitious work' }],
        efforts: [],
      },
    },
  }
  assert.deepEqual(runtimeCatalogOptions(described, 'claude', 'models')[1],
    { value: 'opus', label: 'Opus 5.5', description: 'Most capable for ambitious work' })
})

test('locked options pass through generically for any backend', () => {
  const lockedCatalog: RuntimeCatalog = {
    backends: {
      cursor: {
        default_model: 'auto',
        default_effort: null,
        models: [
          { value: 'auto', label: 'Auto' },
          { value: 'gpt-5.2', label: 'GPT-5.2', locked: true, locked_reason: 'Requires a paid Cursor plan' },
        ],
        efforts: [],
      },
    },
  }
  const options = runtimeCatalogOptions(lockedCatalog, 'cursor', 'models')
  const locked = options.find(option => option.value === 'gpt-5.2')
  assert.equal(locked?.locked, true)
  assert.equal(locked?.locked_reason, 'Requires a paid Cursor plan')
  assert.equal(options.find(option => option.value === 'auto')?.locked, undefined)
})

const cursorCatalog: RuntimeCatalog = {
  ...catalog,
  backends: {
    ...catalog.backends,
    cursor: {
      available: true,
      default_model: 'auto',
      default_effort: null,
      models: [{ value: 'auto', label: 'Auto' }],
      efforts: [],
      diagnostic: { backend: 'cursor', status: 'ready', available: true, message: 'Ready' },
    },
  },
}

function cursorHealth(version: number): Health {
  return { ok: true, capabilities: { cursor_backend: { available: true, version } } }
}

test('Cursor admission fails closed unless hardened capability v2 is advertised', () => {
  assert.equal(cursorBackendSupported(cursorHealth(1)), false)
  assert.deepEqual(selectableChatBackends(cursorHealth(1)), ['claude', 'codex'])
  assert.match(runtimeSelectionError(cursorHealth(1), cursorCatalog, 'cursor') ?? '', /hardened Cursor backend/i)
  assert.equal(cursorBackendSupported(cursorHealth(2)), true)
  assert.deepEqual(selectableChatBackends(cursorHealth(2)), ['claude', 'codex', 'cursor'])
  assert.equal(runtimeSelectionError(cursorHealth(2), cursorCatalog, 'cursor', 'auto'), null)
})

test('Cursor waits for the connection, not a server update, while the server has not answered', () => {
  assert.equal(runtimeSelectionError(null, null, 'cursor'), 'Cursor status loads once this AgentsServer is connected.')
  assert.match(runtimeSelectionError({ ok: true, capabilities: {} }, null, 'cursor') ?? '', /newer AgentsServer/)
})

test('a new chat may start on Cursor only while the host has a ready Cursor CLI', () => {
  const missingCursor: RuntimeCatalog = {
    ...cursorCatalog,
    backends: {
      ...cursorCatalog.backends,
      cursor: { ...cursorCatalog.backends.cursor!, available: false, diagnostic: { backend: 'cursor', status: 'missing', available: false, installed: false, message: 'Cursor is not installed or is not available to the agent server.' } },
    },
  }
  // The server supports Cursor on every host, so it stays selectable in settings; starting a chat needs the CLI.
  assert.deepEqual(selectableChatBackends(cursorHealth(2)), ['claude', 'codex', 'cursor'])
  assert.deepEqual(readyChatBackends(cursorHealth(2), cursorCatalog), ['claude', 'codex', 'cursor'])
  assert.deepEqual(readyChatBackends(cursorHealth(2), missingCursor), ['claude', 'codex'])
  // Before the catalog arrives, a Cursor that the health does not report as not ready is listed.
  assert.deepEqual(readyChatBackends(cursorHealth(2), null), ['claude', 'codex', 'cursor'])
  assert.deepEqual(readyChatBackends(cursorHealth(1), cursorCatalog), ['claude', 'codex'])
})

function reporting(status: 'ready' | 'unknown' | 'missing' | 'unauthenticated' | 'error', checked_at = '2026-08-30T10:01:00Z'): Health {
  return { ...cursorHealth(2), runtimes: { cursor: { backend: 'cursor', status, available: status === 'ready', message: 'Cursor CLI is missing.', checked_at } } }
}

test('Cursor follows the health status until the catalog arrives', () => {
  // Ready, not probed yet, or no status at all: Cursor can be used, with a model saved earlier.
  for (const health of [reporting('ready'), reporting('unknown'), cursorHealth(2)]) {
    assert.equal(cursorBackendAvailable(health, null), true)
    assert.equal(runtimeSelectionError(health, null, 'cursor', 'named-model'), null)
  }
  // The server reported it not ready: unavailable, with the server's reason.
  for (const status of ['missing', 'unauthenticated', 'error'] as const) {
    assert.equal(cursorBackendAvailable(reporting(status), null), false)
    assert.equal(runtimeSelectionError(reporting(status), null, 'cursor'), 'Cursor is unavailable. Cursor CLI is missing.')
  }
  assert.equal(cursorBackendAvailable({ ok: true }, null), false)
})

test('the catalog decides for Cursor while the health status is unknown after a server restart', () => {
  const held = (status: 'ready' | 'missing'): RuntimeCatalog => ({ backends: { ...cursorCatalog.backends, cursor: {
    ...cursorCatalog.backends.cursor!, available: status === 'ready',
    diagnostic: { backend: 'cursor', status, available: status === 'ready', message: 'From the catalog.', checked_at: '2026-08-30T10:00:00Z' },
  } } })
  // The restarted server has not probed Cursor yet; its health is newer than the catalog the app still holds.
  const restarted = reporting('unknown', '2026-08-30T10:05:00Z')
  assert.equal(cursorBackendAvailable(restarted, held('ready')), true)
  assert.equal(runtimeSelectionError(restarted, held('ready'), 'cursor', 'auto'), null)
  assert.equal(cursorBackendAvailable(restarted, held('missing')), false)
  // A newer status that is a verdict still wins over the catalog.
  assert.equal(cursorBackendAvailable(reporting('missing', '2026-08-30T10:05:00Z'), held('ready')), false)
})

// What a restarted server reports for a Cursor it has not probed yet, newer than the catalog the app still holds.
const notChecked: Health = { ...cursorHealth(2), runtimes: { cursor: {
  backend: 'cursor', status: 'unknown', available: false, message: 'Cursor has not been checked yet.', checked_at: '2026-08-30T10:05:00Z',
} } }

test('the catalog\'s reason explains an unavailable Cursor while the health status is unknown', () => {
  const notInstalled: RuntimeCatalog = { backends: { ...cursorCatalog.backends, cursor: {
    ...cursorCatalog.backends.cursor!, available: false,
    diagnostic: { backend: 'cursor', status: 'missing', available: false, message: 'Cursor is not installed.', action: 'Install Cursor, then recheck CLIs.', checked_at: '2026-08-30T10:00:00Z' },
  } } }
  assert.equal(cursorBackendUnavailableReason(notChecked, notInstalled), 'Cursor is unavailable. Cursor is not installed. Install Cursor, then recheck CLIs.')
})

test('the Cursor status is loading while the health status is unknown and the catalog has no Cursor entry', () => {
  assert.equal(cursorBackendUnavailableReason(notChecked, catalog), 'Cursor status is still loading. Recheck CLIs if this does not clear.')
})

test('a chat backend is switchable only before a provider session exists', () => {
  assert.equal(isBackendLocked({ backend_locked: null, session_id: null, claude_session_id: null, codex_thread_id: null, cursor_session_id: null }), false)
  assert.equal(isBackendLocked({ backend_locked: true }), true)
  assert.equal(isBackendLocked({ codex_thread_id: 'thread-123' }), true)
  assert.equal(isBackendLocked({ claude_session_id: 'sess-abc' }), true)
  assert.equal(isBackendLocked({ cursor_session_id: 'cur-1' }), true)
  assert.equal(isBackendLocked({ session_id: 'legacy-1' }), true)
})

test('a temporary Cursor listing failure cannot rule out a saved model', () => {
  const backend = { available: true, models: [{ value: 'auto', label: 'Auto' }], efforts: [] }
  for (const model_source of ['cursor-agent --list-models failed', 'agent --list-models empty', 'Runtime refresh deadline']) {
    const backends = { cursor: { ...backend, model_source } }
    assert.equal(runtimeSelectionError(cursorHealth(2), { backends }, 'cursor', 'gemini-4-argon-high'), null)
    assert.match(runtimeSelectionError(cursorHealth(2), { backends: { cursor: { ...backends.cursor, model_list_complete: true } } }, 'cursor', 'gemini-4-argon-high') ?? '', /not offered/)
  }
})

test('locked and unknown Cursor models cannot be admitted', () => {
  const locked: RuntimeCatalog = {
    ...cursorCatalog,
    backends: {
      ...cursorCatalog.backends,
      cursor: {
        ...cursorCatalog.backends.cursor,
        models: [{ value: 'auto', label: 'Auto' }, { value: 'pro', label: 'Pro', locked: true, locked_reason: 'Upgrade Cursor' }],
      },
    },
  }
  assert.equal(runtimeSelectionError(cursorHealth(2), locked, 'cursor', 'pro'), 'Upgrade Cursor')
  assert.match(runtimeSelectionError(cursorHealth(2), locked, 'cursor', 'missing') ?? '', /not offered/i)
})

test('reasoning options follow the selected model and downgrade an incompatible effort', () => {
  const scoped: RuntimeCatalog = {
    backends: {
      codex: {
        ...catalog.backends.codex,
        model_efforts: {
          'gpt-5.6-sol': [{ value: 'medium', label: 'Medium' }, { value: 'high', label: 'High' }],
          'gpt-5.6-luna': [{ value: 'low', label: 'Low' }, { value: 'medium', label: 'Medium' }],
        },
      },
    },
  }
  assert.deepEqual(runtimeEffortOptions(scoped, 'codex', 'gpt-5.6-luna').map(option => option.value), ['', 'low', 'medium'])
  assert.equal(runtimeEffortAfterModelChange(scoped, 'codex', 'gpt-5.6-luna', 'high'), 'medium')
})

test('model-scoped Ultra remains an explicit selectable reasoning option', () => {
  const scoped: RuntimeCatalog = {
    backends: {
      codex: {
        ...catalog.backends.codex,
        model_efforts: {
          'gpt-5.6-sol': [
            { value: 'medium', label: 'Medium' },
            { value: 'high', label: 'High' },
            { value: 'ultra', label: 'Ultra' },
          ],
        },
      },
    },
  }
  assert.deepEqual(runtimeEffortOptions(scoped, 'codex', 'gpt-5.6-sol').map(option => option.value), ['', 'medium', 'high', 'ultra'])
  assert.equal(runtimeEffortAfterModelChange(scoped, 'codex', 'gpt-5.6-sol', 'ultra'), 'ultra')
})

test('gates Gemini independently of other CLIs and admits only this server’s models', () => {
  const health: Health = { ok: true, capabilities: { gemini_backend: { available: true, version: 1, native_resume: true } } }
  const runtime: RuntimeCatalog = { backends: { gemini: { available: true, models: [{ value: 'gcp/google/gemini', label: 'Gemini' }], efforts: [] } } }
  assert.equal(readyChatBackends(health, runtime).includes('gemini'), true)
  assert.equal(readyChatBackends({ ok: true }, runtime).includes('gemini'), false)
  assert.equal(runtimeSelectionError(health, runtime, 'gemini', 'gcp/google/gemini'), null)
  assert.equal(Boolean(runtimeSelectionError(health, runtime, 'gemini', 'gemini-through-cursor')), true)
  assert.equal(runtimeEffortAfterModelChange(runtime, 'gemini', 'gcp/google/gemini', 'high'), null)

  // Missing or still-probing catalog must not block sending when health reports Gemini supported and healthy/unknown.
  assert.equal(runtimeSelectionError(health, null, 'gemini'), null)
  const readyHealth: Health = { ...health, runtimes: { gemini: { backend: 'gemini', status: 'ready', available: true } } }
  const emptyCatalog: RuntimeCatalog = { backends: { gemini: { available: false, models: [], efforts: [] } } }
  assert.equal(runtimeSelectionError(readyHealth, emptyCatalog, 'gemini'), null)
  const unknownCatalog: RuntimeCatalog = { backends: { gemini: { available: false, models: [], efforts: [], diagnostic: { backend: 'gemini', status: 'unknown', available: false } } } }
  assert.equal(runtimeSelectionError(health, unknownCatalog, 'gemini'), null)
  const failedHealth: Health = { ...health, runtimes: { gemini: { backend: 'gemini', status: 'error', available: false, message: 'CLI broken' } } }
  assert.equal(runtimeSelectionError(failedHealth, null, 'gemini'), 'CLI broken')
})

test('Gemini reasoning and chip follow the capabilities of the selected or default model', () => {
  const argon = 'gcp/google/gemini-4-argon'
  const flash = 'gcp/google/gemini-3.8-flash'
  const levels = [{ value: 'low', label: 'Low' }, { value: 'medium', label: 'Medium' }, { value: 'high', label: 'High' }]
  const runtime: RuntimeCatalog = { backends: { gemini: {
    models: [{ value: argon, label: 'Argon' }, { value: flash, label: 'Flash' }],
    default_model: argon, efforts: [], model_efforts: { [argon]: levels },
  } } }
  for (const model of [null, argon]) {
    assert.deepEqual(runtimeEffortOptions(runtime, 'gemini', model, 'xhigh'), [{ value: '', label: 'Server default' }, ...levels])
    for (const { value, label } of levels) {
      assert.equal(runtimeEffortAfterModelChange(runtime, 'gemini', model, value), value)
      assert.equal(runtimeChipLabel(runtime, 'gemini', model, value), `Argon · ${label}`)
    }
    assert.equal(runtimeEffortAfterModelChange(runtime, 'gemini', model, 'xhigh'), null)
    assert.equal(runtimeChipLabel(runtime, 'gemini', model, null), 'Argon')
  }
  assert.deepEqual(runtimeEffortOptions(runtime, 'gemini', flash, 'high'), [{ value: '', label: 'Server default' }])
  assert.deepEqual(runtimeEffortOptions(runtime, 'gemini', flash, null), [])
  assert.equal(runtimeEffortAfterModelChange(runtime, 'gemini', flash, 'high'), null)
  assert.equal(runtimeChipLabel(runtime, 'gemini', flash, 'high'), 'Flash')
})
