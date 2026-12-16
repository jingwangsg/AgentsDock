import type { Backend, CodexProvider, Health, RuntimeBackendCatalog, RuntimeCatalog, RuntimeDiagnostic, RuntimeOption, Session } from './types'
import { t } from './i18n'

/** UI identity only: the native runtime remains Codex for both choices. */
export type ChatBackendChoice = Backend | 'codex-custom'

export function chatBackendChoice(session: { backend: Backend; codex_provider?: CodexProvider }): ChatBackendChoice {
  return session.backend === 'codex' && session.codex_provider === 'custom' ? 'codex-custom' : session.backend
}

export function chatBackendSelection(choice: ChatBackendChoice): { backend: Backend; codex_provider: CodexProvider } {
  return { backend: choice === 'codex-custom' ? 'codex' : choice, codex_provider: choice === 'codex-custom' ? 'custom' : 'default' }
}

/** Compact summaries omit discovery results. A different key at the same URL can expose different models. */
export function preserveCustomProviderModels(detail: Session, incoming: Session): Session {
  const saved = detail.codex_provider_catalog
  const summary = incoming.codex_provider_catalog
  if (incoming.codex_provider !== 'custom' || detail.codex_provider !== 'custom' || !saved?.models || !summary?.configured
    || summary.models !== undefined || saved.base_url !== summary.base_url || saved.credential_id !== summary.credential_id) return incoming
  return { ...incoming, codex_provider_catalog: { ...saved, ...summary } }
}

export function codexCustomProviderSupported(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.codex_provider_v1
  return capability?.per_chat === true && capability.per_chat_models === true
}

export function codexCustomProviderAvailable(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined, customCatalog?: RuntimeBackendCatalog['custom_provider']): boolean {
  const custom = customCatalog ?? catalog?.backends?.codex?.custom_provider
  return codexCustomProviderSupported(health) && custom?.configured === true && custom.available === true
}

/** Keep endpoint discovery separate from the normal Codex account's catalog. */
export function runtimeBackendCatalogFor(catalog: RuntimeCatalog | null | undefined, backend: string, codexProvider?: CodexProvider, customCatalog?: RuntimeBackendCatalog['custom_provider']): RuntimeBackendCatalog | undefined {
  const standard = catalog?.backends[backend]
  if (backend !== 'codex' || codexProvider !== 'custom') return standard
  const custom = customCatalog ?? standard?.custom_provider
  if (!custom) return undefined
  return {
    ...custom,
    models: custom.models ?? (custom.model ? [{ value: custom.model, label: custom.model }] : []),
    efforts: custom.efforts ?? [],
    default_model: custom.default_model ?? custom.model
  }
}

export function selectableChatBackendChoices(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): ChatBackendChoice[] {
  const supported = selectableChatBackends(health, catalog)
  // Keep the new provider discoverable on old servers; runtimeSelectionError
  // still blocks admission and explains the required server upgrade.
  if (!supported.includes('opencode')) supported.push('opencode')
  return supported.flatMap(backend => backend === 'codex' ? ['codex', 'codex-custom'] as ChatBackendChoice[] : [backend])
}

// Claude and Codex are always expected on every server; Cursor is optional
// (many servers won't have it configured/authenticated yet). Keeping it out
// of this "is the catalog trustworthy" sanity gate means a server without
// Cursor still loads normally - runtimeCatalogOptions() itself already
// surfaces Cursor's models generically wherever the server does have them.
const REQUIRED_BACKENDS = ['claude', 'codex'] as const
const EFFORT_ORDER = ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'] as const

export function runtimeCatalogHasSelectableModels(catalog: RuntimeCatalog | null | undefined): catalog is RuntimeCatalog {
  if (!catalog?.backends) return false
  return REQUIRED_BACKENDS.every(backend =>
    catalog.backends[backend]?.models?.some(option => Boolean(option.value.trim()))
  )
}

export function geminiBackendSupported(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.gemini_backend
  return capability?.available === true && capability.version === 1
}

/** True when this server understands the Cursor backend contract.
 *
 * Support and readiness are deliberately separate. A current server should
 * keep Cursor discoverable while its CLI is missing, outdated, or signed out;
 * the runtime catalog remains the admission gate for actually running work,
 * except before it has arrived, when the health status decides
 * (cursorBackendAvailable).
 */
export function cursorBackendSupported(
  health: Health | null | undefined
): boolean {
  const capability = health?.capabilities?.cursor_backend
  return capability?.available === true
    && Number.isInteger(capability.version)
    && capability.version >= 2
}

/** The diagnostic that decides whether Cursor is available, and that explains it when it is not.
 *
 * A health status of "unknown" decides nothing: the server reports it for a backend it has not probed yet, in the
 * first seconds after it starts. The catalog's own entry then decides. Change the mobile copy
 * (mobile-react/src/lib/runtime-catalog.ts) too.
 */
function cursorDiagnostic(
  health: Health | null | undefined,
  catalog: RuntimeCatalog | null | undefined
): RuntimeDiagnostic | null {
  return runtimeDiagnosticFor(health?.runtimes?.cursor?.status === 'unknown' ? null : health, catalog, 'cursor')
}

/** True only when a supported Cursor backend is ready to accept work. */
export function cursorBackendAvailable(
  health: Health | null | undefined,
  catalog: RuntimeCatalog | null | undefined
): boolean {
  const backend = catalog?.backends?.cursor
  if (!cursorBackendSupported(health) || (catalog && !backend)) return false
  // Cursor is offered while no catalog has arrived: the server takes seconds to build one, and the health answer
  // comes first. Change the mobile copy (mobile-react/src/lib/runtime-catalog.ts) too.
  const diagnostic = cursorDiagnostic(health, catalog)
  return diagnostic
    ? diagnostic.status === 'ready' && diagnostic.available === true
    : !catalog || backend?.available === true
}

export function selectableChatBackends(
  health: Health | null | undefined,
  _catalog: RuntimeCatalog | null | undefined
): Backend[] {
  return ['claude', 'codex', ...(cursorBackendSupported(health) ? ['cursor' as const] : []),
    ...(opencodeBackendSupported(health) ? ['opencode' as const] : []),
    ...(geminiBackendSupported(health) ? ['gemini' as const] : [])]
}

/** Backends a chat can start on this server right now: the optional Cursor and OpenCode only while their CLI is ready. */
export function readyChatBackends(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): Backend[] {
  return selectableChatBackends(health, catalog).filter(backend => (
    backend === 'cursor' ? cursorBackendAvailable(health, catalog)
      : backend === 'gemini' ? !runtimeSelectionError(health, catalog, backend)
      : backend === 'opencode' ? opencodeBackendAvailable(health, catalog)
        : true
  ))
}

/** Server contract support is independent of the optional CLI's readiness. */
export function opencodeBackendSupported(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.opencode_backend
  return capability?.available === true && Number.isInteger(capability.version) && capability.version >= 1
}

export function opencodeBackendAvailable(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): boolean {
  const backend = catalog?.backends?.opencode
  if (!opencodeBackendSupported(health) || !backend) return false
  const diagnostic = runtimeDiagnosticFor(health, catalog, 'opencode')
  return diagnostic ? diagnostic.status === 'ready' && diagnostic.available === true : backend.available === true
}

export function opencodeBackendUnavailableReason(health: Health | null | undefined, catalog: RuntimeCatalog | null | undefined): string | null {
  if (opencodeBackendAvailable(health, catalog)) return null
  if (!opencodeBackendSupported(health)) return health ? t('opencode.unsupportedServer') : t('serverConnection.availableOnceConnected')
  const diagnostic = runtimeDiagnosticFor(health, catalog, 'opencode')
  if (!catalog?.backends?.opencode && diagnostic?.status === 'ready') return t('opencode.modelsLoading')
  if (diagnostic?.message?.trim() || diagnostic?.action?.trim()) return [t('opencode.unavailable'), diagnostic.message?.trim(), diagnostic.action?.trim()].filter(Boolean).join(' ')
  if (!catalog?.backends?.opencode) return t('opencode.statusLoading')
  return t('opencode.setupRequired')
}

export function cursorBackendUnavailableReason(
  health: Health | null | undefined,
  catalog: RuntimeCatalog | null | undefined
): string | null {
  if (cursorBackendAvailable(health, catalog)) return null
  if (!cursorBackendSupported(health)) {
    return health
      ? 'Cursor is unavailable because this AgentsServer does not support it yet. Update the server, then reconnect.'
      : t('serverConnection.availableOnceConnected')
  }
  const diagnostic = cursorDiagnostic(health, catalog)
  if (!catalog?.backends?.cursor && diagnostic?.status === 'ready') {
    return 'Cursor is unavailable while model choices are still loading. Recheck CLIs if this does not clear.'
  }
  const message = diagnostic?.message?.trim()
  const action = diagnostic?.action?.trim()
  if (message || action) return ['Cursor is unavailable.', message, action].filter(Boolean).join(' ')
  if (!catalog?.backends?.cursor) {
    return 'Cursor is unavailable while status is still loading. Recheck CLIs if this does not clear.'
  }
  return 'Cursor is unavailable. It is supported, but its CLI is not ready. Install or update Cursor, sign in, then recheck CLIs.'
}

export function runtimeCatalogOptions(
  catalog: RuntimeCatalog | null | undefined,
  backend: string,
  type: 'models' | 'efforts',
  current?: string | null,
  codexProvider?: CodexProvider,
  customCatalog?: RuntimeBackendCatalog['custom_provider']
): RuntimeOption[] {
  const backendCatalog = runtimeBackendCatalogFor(catalog, backend, codexProvider, customCatalog)
  const available = backendCatalog?.[type] ?? []
  const configuredDefault = type === 'models' ? backendCatalog?.default_model : backendCatalog?.default_effort
  const advertisedDefault = available.find(option => option.value === '')
  const defaultLabel = (backend === 'opencode' && type === 'models'
    ? configuredDefault?.trim() ? `${t('opencode.defaultModel')} (${configuredDefault.trim()})` : t('opencode.defaultModel') : '')
    || advertisedDefault?.label?.trim()
    || (configuredDefault?.trim() ? `Server default (${configuredDefault.trim()})` : '')
    || (catalog ? 'Server default' : type === 'models' ? 'Loading model choices…' : 'Loading reasoning choices…')
  const options: RuntimeOption[] = [
    { value: '', label: defaultLabel },
    ...available.filter(option => option.value !== '')
  ]
  const selected = current?.trim()
  if (selected && !options.some(option => option.value === selected)) {
    options.push({ value: selected, label: selected })
  }
  if (backend === 'codex' && codexProvider === 'custom' && type === 'models') {
    return options.map(option => {
      const model = option.value || backendCatalog?.default_model
      if (!model) return option
      const compatibility = backendCatalog?.model_capabilities?.[model]?.compatibility ?? 'unverified'
      return { ...option, label: `${option.label} · ${t(`codexProvider.compatibility.${compatibility}`)}`,
        ...(compatibility === 'unsupported' ? { locked: true, locked_reason: t('codexProvider.modelUnsupported') } : {}) }
    })
  }
  return options
}

/**
 * Return a human-readable failure when an explicit model is advertised but
 * unavailable to the current account. Unknown custom values remain a server
 * concern for providers that support them; Cursor's UI does not expose its
 * custom-model escape hatch.
 */
export function runtimeModelLockReason(
  catalog: RuntimeCatalog | null | undefined,
  backend: string,
  model?: string | null
): string | null {
  const selected = model?.trim()
  if (!selected) return null
  const option = catalog?.backends?.[backend]?.models?.find(candidate => candidate.value === selected)
  if (option?.locked !== true) return null
  return option.locked_reason?.trim()
    || `${option.label?.trim() || selected} is unavailable for this account.`
}

/**
 * Fail closed before an action is admitted when its backend contract is not
 * available or its explicit model is currently locked. One exception: before
 * the catalog has arrived a Cursor model is not checked here; a model the
 * account cannot use then fails when the turn runs.
 */
export function runtimeSelectionError(
  health: Health | null | undefined,
  catalog: RuntimeCatalog | null | undefined,
  backend: Backend,
  model?: string | null,
  codexProvider?: CodexProvider,
  customCatalog?: RuntimeBackendCatalog['custom_provider']
): string | null {
  if (backend === 'gemini') {
    if (!geminiBackendSupported(health)) return t('gemini.unsupportedServer')
    const runtime = catalog?.backends.gemini
    const diagnostic = runtimeDiagnosticFor(health, catalog, backend)
    if (diagnostic && diagnostic.status !== 'unknown' && (!diagnostic.available || diagnostic.status !== 'ready')) {
      return diagnostic.message || diagnostic.action || t('gemini.notReady')
    }
    // Before the catalog arrives or while a cold server probe is still unknown, let the server confirm
    // live readiness at turn admission rather than blocking sends on a stale/missing client catalog.
    if (runtime) {
      const hasModels = runtime.models.some(option => option.value)
      const healthReady = health?.runtimes?.gemini?.status === 'ready' && health.runtimes.gemini.available === true
      const probePending = diagnostic?.status === 'unknown' || healthReady || (!diagnostic && !runtime.available && !hasModels)
      if (!probePending && (!runtime.available || !hasModels)) return t('gemini.notReady')
      if (hasModels && model?.trim() && !runtime.models.some(option => option.value === model.trim())) return t('gemini.modelUnavailable')
    }
  }
  if (backend === 'codex' && codexProvider === 'custom') {
    if (!codexCustomProviderSupported(health)) return health ? t('codexProvider.update') : t('serverConnection.availableOnceConnected')
    if (!codexCustomProviderAvailable(health, catalog, customCatalog)) return t('codexProvider.unavailable')
    const custom = runtimeBackendCatalogFor(catalog, backend, codexProvider, customCatalog)
    const selected = model?.trim() || custom?.default_model?.trim()
    if (selected && custom?.model_capabilities?.[selected]?.compatibility === 'unsupported') return t('codexProvider.modelUnsupported')
    return null
  }
  if (backend === 'cursor' && !cursorBackendAvailable(health, catalog)) {
    return cursorBackendUnavailableReason(health, catalog)
  }
  if (backend === 'opencode' && !opencodeBackendAvailable(health, catalog)) return opencodeBackendUnavailableReason(health, catalog)
  const selected = model?.trim()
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
  if (backend === 'opencode' && selected && !catalog?.backends.opencode?.models.some(option => option.value === selected)) {
    return t('opencode.modelUnavailable', { model: selected })
  }
  return runtimeModelLockReason(catalog, backend, model)
}

function modelEfforts(
  catalog: RuntimeCatalog | null | undefined,
  backend: string,
  model?: string | null,
  codexProvider?: CodexProvider,
  customCatalog?: RuntimeBackendCatalog['custom_provider']
): RuntimeOption[] | null {
  const backendCatalog = runtimeBackendCatalogFor(catalog, backend, codexProvider, customCatalog)
  const selectedModel = model?.trim() || backendCatalog?.default_model?.trim()
  const custom = backend === 'codex' && codexProvider === 'custom'
  if (!backendCatalog || !selectedModel) return custom ? [] : null
  const indexed = backendCatalog.model_efforts?.[selectedModel]
  if (indexed !== undefined) return indexed
  if (custom) return []
  const embedded = backendCatalog.models.find(option => option.value === selectedModel)?.efforts
  return embedded ?? null
}

export function runtimeEffortOptions(
  catalog: RuntimeCatalog | null | undefined,
  backend: string,
  model?: string | null,
  current?: string | null,
  codexProvider?: CodexProvider,
  customCatalog?: RuntimeBackendCatalog['custom_provider']
): RuntimeOption[] {
  const scoped = modelEfforts(catalog, backend, model, codexProvider, customCatalog)
  if (backend === 'gemini' && !scoped?.length) {
    return current?.trim() ? [{ value: '', label: 'Server default' }] : []
  }
  if (!scoped) return runtimeCatalogOptions(catalog, backend, 'efforts', current, codexProvider, customCatalog)
  const backendCatalog = runtimeBackendCatalogFor(catalog, backend, codexProvider, customCatalog)
  const configuredDefault = backendCatalog?.default_effort?.trim()
  const defaultLabel = configuredDefault && scoped.some(option => option.value === configuredDefault)
    ? `Server default (${configuredDefault})`
    : 'Server default'
  return [
    { value: '', label: defaultLabel },
    ...scoped.filter(option => option.value !== '')
  ]
}

export function runtimeEffortAfterModelChange(
  catalog: RuntimeCatalog | null | undefined,
  backend: string,
  model: string | null,
  current?: string | null,
  codexProvider?: CodexProvider,
  customCatalog?: RuntimeBackendCatalog['custom_provider']
): string | null {
  if (backend === 'cursor' || backend === 'opencode') return null
  const selected = current?.trim() || ''
  const scoped = modelEfforts(catalog, backend, model, codexProvider, customCatalog)
  if (backend === 'gemini') return selected && scoped?.some(option => option.value === selected) ? selected : null
  if (scoped === null || !selected) return selected || null
  if (!scoped.length) return null
  const supported = scoped.map(option => option.value).filter(Boolean)
  if (supported.includes(selected)) return selected

  const selectedRank = EFFORT_ORDER.indexOf(selected as (typeof EFFORT_ORDER)[number])
  if (selectedRank >= 0) {
    const closest = supported
      .map(value => ({ value, rank: EFFORT_ORDER.indexOf(value as (typeof EFFORT_ORDER)[number]) }))
      .filter(candidate => candidate.rank >= 0 && candidate.rank <= selectedRank)
      .sort((left, right) => right.rank - left.rank)[0]
    if (closest) return closest.value
  }

  const configuredDefault = runtimeBackendCatalogFor(catalog, backend, codexProvider, customCatalog)?.default_effort?.trim()
  if (configuredDefault && supported.includes(configuredDefault)) return configuredDefault
  return supported[0] || null
}

export function runtimeDiagnosticFor(
  health: Health | null | undefined,
  catalog: RuntimeCatalog | null | undefined,
  backend: Backend,
  codexProvider?: CodexProvider,
  customCatalog?: RuntimeBackendCatalog['custom_provider']
): RuntimeDiagnostic | null {
  if (backend === 'codex' && codexProvider === 'custom') {
    const available = codexCustomProviderAvailable(health, catalog, customCatalog)
    return { backend, available, status: available ? 'ready' : 'error', message: available ? '' : t('codexProvider.unavailable') }
  }
  const fromHealth = health?.runtimes?.[backend] ?? null
  const fromCatalog = catalog?.backends?.[backend]?.diagnostic ?? null
  if (!fromHealth) return fromCatalog
  if (!fromCatalog) return fromHealth
  // A shallow unprobed /api/health "unknown" snapshot must never override a concrete catalog verdict.
  if (fromHealth.status === 'unknown' && fromCatalog.status !== 'unknown') return fromCatalog
  if (fromCatalog.status === 'unknown' && fromHealth.status === 'ready') return fromHealth
  const healthTime = Date.parse(fromHealth.checked_at ?? '')
  const catalogTime = Date.parse(fromCatalog.checked_at ?? '')
  return Number.isFinite(catalogTime) && (!Number.isFinite(healthTime) || catalogTime > healthTime) ? fromCatalog : fromHealth
}

export function runtimeDiagnosticNeedsAttention(diagnostic: RuntimeDiagnostic | null | undefined): boolean {
  return Boolean(diagnostic && (diagnostic.status !== 'ready' || runtimeDiagnosticCurrentError(diagnostic)))
}

export function runtimeDiagnosticLabel(diagnostic: RuntimeDiagnostic | null | undefined): string {
  if (!diagnostic) return 'Not checked'
  if (diagnostic.status === 'ready' && runtimeDiagnosticCurrentError(diagnostic)) return 'Latest run failed'
  if (diagnostic.status === 'ready') return 'Ready'
  if (diagnostic.status === 'missing') return 'Not installed'
  if (diagnostic.status === 'unauthenticated') return 'Sign-in required'
  if (diagnostic.status === 'error') return 'Check failed'
  return 'Not checked'
}

export function runtimeDiagnosticTone(diagnostic: RuntimeDiagnostic | null | undefined): 'ready' | 'warning' | 'error' | 'unknown' {
  if (!diagnostic || diagnostic.status === 'unknown') return 'unknown'
  if (diagnostic.status === 'ready') return runtimeDiagnosticCurrentError(diagnostic) ? 'warning' : 'ready'
  return diagnostic.status === 'error' ? 'warning' : 'error'
}

export function runtimeDiagnosticCurrentError(diagnostic: RuntimeDiagnostic | null | undefined): string {
  if (!diagnostic?.last_error) return ''
  const failureAt = Date.parse(diagnostic.last_error_at ?? '')
  const checkedAt = Date.parse(diagnostic.checked_at ?? '')
  if (Number.isFinite(failureAt) && Number.isFinite(checkedAt) && failureAt < checkedAt) return ''
  return diagnostic.last_error
}
