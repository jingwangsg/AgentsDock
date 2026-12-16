import type { Backend, Health, RuntimeCatalog, RuntimeDiagnostic, RuntimeOption, Session } from '../types'
import { runtimeDiagnosticFor } from './runtime'

export type SessionRuntimeCatalog = RuntimeCatalog & Pick<Session, 'codex_provider'>

// A retained chat owns its endpoint revision. Neither the current endpoint nor the account cache belongs to it.
export function sessionRuntimeCatalog(
  session: Pick<Session, 'backend' | 'codex_provider' | 'codex_provider_catalog'> | null | undefined,
  catalog: RuntimeCatalog | null,
): SessionRuntimeCatalog | null {
  if (session?.backend !== 'codex' || session.codex_provider !== 'custom') return catalog
  const custom = session.codex_provider_catalog
  const fallback = custom?.model || custom?.default_model
  return { codex_provider: 'custom', backends: { codex: {
    available: custom?.configured === true && custom.available === true,
    models: custom?.models ?? (fallback ? [{ value: fallback, label: fallback }] : []),
    default_model: custom?.default_model || custom?.model,
    model_capabilities: custom?.model_capabilities,
    model_efforts: custom?.model_efforts,
    efforts: [],
    default_effort: custom?.default_effort,
  } } }
}

/**
 * A chat's backend can only change until a provider session exists. Once the
 * agent has started (server sets `backend_locked`, or any provider session id
 * is present), switching would orphan that transcript, so the picker locks.
 */
export function isBackendLocked(session: Pick<Session, 'backend_locked' | 'session_id' | 'claude_session_id' | 'codex_thread_id' | 'cursor_session_id' | 'gemini_session_id'>): boolean {
  return Boolean(session.backend_locked || session.session_id || session.claude_session_id || session.codex_thread_id || session.gemini_session_id || session.cursor_session_id)
}
const EFFORT_ORDER = ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'] as const
export const CURSOR_BACKEND_CAPABILITY_VERSION = 2

export function geminiBackendSupported(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.gemini_backend
  return capability?.available === true && capability.version === 1
}

export function cursorBackendSupported(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.cursor_backend
  return capability?.available === true && capability.version === CURSOR_BACKEND_CAPABILITY_VERSION
}

/** The diagnostic that decides whether Cursor is available, and that explains it when it is not.
 *
 * A health status of "unknown" decides nothing: the server reports it for a backend it has not probed yet, in the
 * first seconds after it starts. The catalog's own entry then decides. Change the desktop copy
 * (electron/src/shared/runtime-catalog.ts) too.
 */
function cursorDiagnostic(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): RuntimeDiagnostic | null {
  return runtimeDiagnosticFor(health?.runtimes?.cursor?.status === 'unknown' ? null : health, catalog, 'cursor')
}

export function cursorBackendAvailable(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): boolean {
  const backend = catalog?.backends?.cursor
  if (!cursorBackendSupported(health) || (catalog && !backend)) return false
  // Cursor is offered while no catalog has arrived: the server takes seconds to build one, and the health answer
  // comes first. Change the desktop copy (electron/src/shared/runtime-catalog.ts) too.
  const diagnostic = cursorDiagnostic(health, catalog)
  return diagnostic ? diagnostic.status === 'ready' && diagnostic.available === true : !catalog || backend?.available === true
}

export function selectableChatBackends(health: Health | null | undefined): Backend[] {
  return ['claude', 'codex', ...(cursorBackendSupported(health) ? ['cursor' as const] : []),
    ...(geminiBackendSupported(health) ? ['gemini' as const] : [])]
}

/** Backends a chat can start on this server right now: the server supports Cursor everywhere, but only a host with a ready Cursor CLI can run one. */
export function readyChatBackends(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): Backend[] {
  return selectableChatBackends(health).filter(backend => backend === 'gemini' ? !runtimeSelectionError(health, catalog, backend) : backend !== 'cursor' || cursorBackendAvailable(health, catalog))
}

export function cursorBackendUnavailableReason(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): string | null {
  if (cursorBackendAvailable(health, catalog)) return null
  if (!health) return 'Cursor status loads once this AgentsServer is connected.'
  if (!cursorBackendSupported(health)) return 'Cursor requires the hardened Cursor backend in a newer AgentsServer. Update the server, then reconnect.'
  const diagnostic = cursorDiagnostic(health, catalog)
  const detail = [diagnostic?.message?.trim(), diagnostic?.action?.trim()].filter(Boolean).join(' ')
  if (detail) return `Cursor is unavailable. ${detail}`
  return catalog?.backends?.cursor
    ? 'Cursor is supported, but its CLI is not ready. Install or update Cursor, sign in, then recheck CLIs.'
    : 'Cursor status is still loading. Recheck CLIs if this does not clear.'
}

const CUSTOM_MODEL_UNSUPPORTED = 'This model did not pass the Codex compatibility check. Choose another model.'

export function runtimeModelLockReason(catalog: SessionRuntimeCatalog | null | undefined, backend: string, model?: string | null): string | null {
  const runtime = catalog?.backends?.[backend]
  const custom = catalog?.codex_provider === 'custom'
  const selected = model?.trim() || (custom && runtime?.default_model?.trim())
  if (!selected) return null
  if (custom && runtime?.model_capabilities?.[selected]?.compatibility === 'unsupported') return CUSTOM_MODEL_UNSUPPORTED
  const option = runtime?.models?.find(candidate => candidate.value === selected)
  if (option?.locked !== true) return null
  return option.locked_reason?.trim() || `${option.label?.trim() || selected} is unavailable for this account.`
}

export function runtimeSelectionError(health: Health | null | undefined, catalog: SessionRuntimeCatalog | null | undefined, backend: Backend | 'opencode', model?: string | null): string | null {
  if (backend === 'codex' && catalog?.codex_provider === 'custom') {
    const api = health?.capabilities?.codex_provider_v1
    if (api?.per_chat !== true || api.per_chat_models !== true || api.available === false) return 'This AgentsServer does not support per-chat custom Codex models.'
    if (!catalog.backends.codex.available) return 'The custom Codex endpoint for this chat is unavailable.'
  }
  if (backend === 'opencode') {
    const api = health?.capabilities?.opencode_backend
    if (api?.available !== true || !Number.isInteger(api.version) || api.version < 1) return 'Update this AgentsServer to use OpenCode.'
    const runtime = catalog?.backends.opencode
    if (!runtime) return 'OpenCode model choices are still loading.'
    const diagnostic = runtimeDiagnosticFor(health, catalog, backend)
    if (diagnostic ? diagnostic.available !== true || diagnostic.status !== 'ready' : runtime.available !== true) {
      return diagnostic?.message || 'OpenCode is unavailable on this server.'
    }
    if (model?.trim() && !runtime.models.some(option => option.value === model.trim())) return `${model} is not offered by OpenCode on this AgentsServer.`
  }
  if (backend === 'gemini') {
    if (!geminiBackendSupported(health)) return 'Update this AgentsServer to use Antigravity.'
    const runtime = catalog?.backends.gemini
    const diagnostic = runtimeDiagnosticFor(health, catalog, backend)
    if (diagnostic && diagnostic.status !== 'unknown' && (!diagnostic.available || diagnostic.status !== 'ready')) {
      return diagnostic.message || diagnostic.action || 'Antigravity is unavailable on this server.'
    }
    // Before the catalog arrives or while a cold server probe is still unknown, let the server confirm
    // live readiness at turn admission rather than blocking sends on a stale/missing client catalog.
    if (runtime) {
      const hasModels = runtime.models.some(option => option.value)
      const healthReady = health?.runtimes?.gemini?.status === 'ready' && health.runtimes.gemini.available === true
      const probePending = diagnostic?.status === 'unknown' || healthReady || (!diagnostic && !runtime.available && !hasModels)
      if (!probePending && (!runtime.available || !hasModels)) {
        return 'Antigravity model availability has not been confirmed on this server.'
      }
      if (hasModels && model?.trim() && !runtime.models.some(option => option.value === model.trim())) {
        return 'Select a Gemini model offered by this server’s NVIDIA Inference Hub account.'
      }
    }
  }
  if (backend === 'cursor' && !cursorBackendAvailable(health, catalog)) return cursorBackendUnavailableReason(health, catalog)
  const selected = model?.trim()
  // Before the catalog has arrived there is no model list: a model the account cannot use fails when the turn runs.
  if (backend === 'cursor' && selected && catalog) {
    const cursor = catalog?.backends.cursor
    // Older servers identify a partial list only by its discovery source.
    const source = cursor?.model_source ?? ''
    const partialList = source === 'Runtime refresh deadline' || / --list-models (?:failed|empty)$/.test(source)
    const complete = cursor?.model_list_complete ?? !partialList
    if (complete && !cursor?.models.some(option => option.value === selected)) {
      return `${selected} is not offered by Cursor on this AgentsServer. Choose an available model before running Cursor work.`
    }
  }
  return runtimeModelLockReason(catalog, backend, model)
}

function optionLabel(options: RuntimeOption[], value: string | null | undefined): string {
  const clean = value?.trim()
  if (!clean) return ''
  return options.find(option => option.value === clean)?.label?.trim() || clean
}

/**
 * Produces one unambiguous server-default sentinel followed by concrete
 * runtime choices. The sentinel deliberately remains a distinct empty value:
 * choosing it follows future server-default changes, while choosing the
 * concrete model pins that model for the chat.
 */
export function runtimeCatalogOptions(
  catalog: SessionRuntimeCatalog | null | undefined,
  backend: string,
  type: 'models' | 'efforts',
  current?: string | null,
): RuntimeOption[] {
  const backendCatalog = catalog?.backends[backend]
  const available = backendCatalog?.[type] ?? []
  const configuredDefault = type === 'models' ? backendCatalog?.default_model : backendCatalog?.default_effort
  const advertisedDefault = available.find(option => option.value === '')?.label?.trim()
  const concreteDefault = optionLabel(available, configuredDefault)
  const baseDefaultLabel = advertisedDefault
    || (catalog ? 'Server default' : type === 'models' ? 'Loading model choices…' : 'Loading reasoning choices…')
  const defaultLabel = concreteDefault && !baseDefaultLabel.toLowerCase().includes(concreteDefault.toLowerCase())
    ? `${baseDefaultLabel} (${concreteDefault})`
    : baseDefaultLabel
  const seen = new Set<string>([''])
  const options: RuntimeOption[] = [{ value: '', label: defaultLabel }]
  for (const option of available) {
    if (!option.value || seen.has(option.value)) continue
    seen.add(option.value)
    options.push(option)
  }
  const selected = current?.trim()
  if (selected && !seen.has(selected)) options.push({ value: selected, label: selected })
  if (type === 'models' && catalog?.codex_provider === 'custom') {
    return options.map(option => {
      const reason = !option.value ? runtimeModelLockReason(catalog, backend)
        : backendCatalog?.model_capabilities?.[option.value]?.compatibility === 'unsupported' ? CUSTOM_MODEL_UNSUPPORTED : null
      return reason ? { ...option, locked: true, locked_reason: reason } : option
    })
  }
  return options
}

function modelEfforts(catalog: SessionRuntimeCatalog | null | undefined, backend: string, model?: string | null): RuntimeOption[] | null {
  const backendCatalog = catalog?.backends[backend]
  const selected = model?.trim() || backendCatalog?.default_model?.trim()
  if (catalog?.codex_provider === 'custom') return selected ? backendCatalog?.model_efforts?.[selected] ?? [] : []
  if (!backendCatalog || !selected) return null
  const indexed = backendCatalog.model_efforts?.[selected]
  if (indexed?.length) return indexed
  const embedded = backendCatalog.models.find(option => option.value === selected)?.efforts
  return embedded?.length ? embedded : null
}

export function runtimeCurrentEffort(catalog: SessionRuntimeCatalog | null | undefined, backend: string, model?: string | null, effort?: string | null) {
  if (backend === 'opencode') return null
  if (catalog?.codex_provider !== 'custom') return effort
  return modelEfforts(catalog, backend, model)?.find(option => option.value === effort && !option.locked)?.value ?? null
}

export function runtimeEffortOptions(catalog: SessionRuntimeCatalog | null | undefined, backend: string, model?: string | null, current?: string | null): RuntimeOption[] {
  if (backend === 'opencode') return []
  const scoped = modelEfforts(catalog, backend, model)
  if (backend === 'gemini' && !scoped?.length) {
    return current?.trim() ? [{ value: '', label: 'Server default' }] : []
  }
  if (!scoped) return runtimeCatalogOptions(catalog, backend, 'efforts', current)
  const configuredDefault = catalog?.backends[backend]?.default_effort?.trim()
  return [
    { value: '', label: configuredDefault && scoped.some(option => option.value === configuredDefault) ? `Server default (${configuredDefault})` : 'Server default' },
    ...scoped.filter(option => option.value !== ''),
  ]
}

export function runtimeEffortAfterModelChange(catalog: SessionRuntimeCatalog | null | undefined, backend: string, model: string | null, current?: string | null): string | null {
  if (backend === 'cursor' || backend === 'opencode') return null
  const selected = current?.trim() || ''
  const scoped = modelEfforts(catalog, backend, model)
  if (backend === 'gemini') return selected && scoped?.some(option => option.value === selected) ? selected : null
  if (scoped === null || !selected) return selected || null
  if (!scoped.length) return null
  const supported = scoped.map(option => option.value).filter(Boolean)
  if (supported.includes(selected)) return selected
  const rank = EFFORT_ORDER.indexOf(selected as (typeof EFFORT_ORDER)[number])
  if (rank >= 0) {
    const closest = supported.map(value => ({ value, rank: EFFORT_ORDER.indexOf(value as (typeof EFFORT_ORDER)[number]) }))
      .filter(candidate => candidate.rank >= 0 && candidate.rank <= rank)
      .sort((a, b) => b.rank - a.rank)[0]
    if (closest) return closest.value
  }
  const configuredDefault = catalog?.backends[backend]?.default_effort?.trim()
  return configuredDefault && supported.includes(configuredDefault) ? configuredDefault : supported[0] || null
}
