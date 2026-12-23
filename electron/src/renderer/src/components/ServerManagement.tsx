// Localized display strings use semantic catalog keys.
import { t, getLocale } from '@shared/i18n'
import { useLocale } from '../lib/i18n'
import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import * as DropdownMenu from '@radix-ui/react-dropdown-menu'
import { DndContext, KeyboardSensor, PointerSensor, closestCenter, useSensor, useSensors, type DragEndEvent } from '@dnd-kit/core'
import { SortableContext, arrayMove, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from '@dnd-kit/sortable'
import { CSS } from '@dnd-kit/utilities'
import { create } from 'zustand'
import { Cable, Check, Clock3, Cloud, Download, Eye, EyeOff, GripVertical, KeyRound, LoaderCircle, Pencil, Plus, RefreshCw, RotateCw, Server, Trash2, Wifi } from 'lucide-react'
import type { DelegatedHubInfo, PublicServerProfile, ServerRunningChats, ServerSetupProgress } from '@shared/types'
import { DEFAULT_SERVER_URL } from '@shared/server-url'
import { SSH_HOST_ALIAS_PATTERN } from '@shared/ssh-host-alias'
import { trackEvent } from '../lib/analytics'
import { useAppStore } from '../store/app-store'
import { cleanIPCError } from '../lib/file-actions'

interface ServerDraft {
  profileId: string | null
  name: string
  /** The profile's name when the editor opened: a rename another device made meanwhile is not sent back. */
  openedName: string
  serverUrl: string
  accessToken: string
  sshHost: string
  installDir: string
  /** Only for adding: the hub installs its SSH key with it once and keeps nothing. */
  password: string
  resetServerIdentity: boolean
}

const emptyDraft = (): ServerDraft => ({
  profileId: null,
  name: '',
  openedName: '',
  serverUrl: '',
  accessToken: '',
  sshHost: '',
  installDir: '~/.agentsdock-server',
  password: '',
  resetServerIdentity: false
})

interface RowWork { kind: 'redeploy' | 'cli' | 'ssh' | 'visibility' | 'delegated-hub'; text: string; working?: boolean; failed?: boolean; confirm?: boolean }
// What a move's CLI step could not do, per profile. Outside the list's state because a move of the server in use
// remounts the list (the new install has another identity), before or after the deploy ends; the row's next note drops it.
// Exported for the tests, which empty it between cases.
export const useMovedCliFailures = create<Record<string, RowWork>>(() => ({}))
const cliProgressMessages = {
  claude: 'updateAll.updatingClaude',
  codex: 'updateAll.updatingCodex',
  cursor: 'updateAll.updatingCursor',
  gemini: 'updateAll.updatingGemini',
}

/** The saved order after dragging one server onto another's place; the local server stays first. */
export function serverOrderAfterDrag(profiles: PublicServerProfile[], hubId: string | null, activeId: string, overId: string): string[] | null {
  const movable = profiles.filter(profile => profile.id !== hubId)
  const from = movable.findIndex(profile => profile.id === activeId)
  const to = movable.findIndex(profile => profile.id === overId)
  if (from < 0 || to < 0 || from === to) return null
  return [...(hubId ? [hubId] : []), ...arrayMove(movable, from, to).map(profile => profile.id)]
}

/** A server row that can be dragged among the others; the local server is pinned and shows no grip. */
function SortableServerRow({ profile, pinned, disabled, className, children }: { profile: PublicServerProfile; pinned: boolean; disabled: boolean; className: string; children: ReactNode }) {
  useLocale()
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({ id: profile.id, disabled: pinned || disabled })
  return <div ref={setNodeRef} className={`${className}${isDragging ? ' dragging' : ''}`} style={{ transform: CSS.Transform.toString(transform), transition }}>
    <button ref={setActivatorNodeRef} type="button" className={`server-management-grip${pinned ? ' pinned' : ''}`} aria-label={t('ui.ServerManagement.drag_to_reorder', { server: profile.name })} disabled={pinned || disabled} {...attributes} {...listeners}><GripVertical size={13} /></button>
    {children}
  </div>
}

export function ServerManagement({ addRequest = 0, manageRequest = 0 }: { addRequest?: number; manageRequest?: number }) {
  useLocale()
  const profiles = useAppStore(state => state.profiles)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const switchServer = useAppStore(state => state.switchServer)
  const mirrorHubUrl = useAppStore(state => state.mirrorHubUrl)
  const [draft, setDraft] = useState<ServerDraft | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [editorError, setEditorError] = useState<string | null>(null)
  const [activationError, setActivationError] = useState<{ profileId: string; message: string } | null>(null)
  const [confirmRemoveId, setConfirmRemoveId] = useState<string | null>(null)
  // Per row, so a CLI update (minutes) or a redeploy leaves the other rows usable.
  const [rowWork, setRowWork] = useState<Record<string, RowWork>>({})
  const movedCliFailures = useMovedCliFailures()
  const [updateAllConfirm, setUpdateAllConfirm] = useState<ServerRunningChats[] | null>(null)
  const editorRef = useRef<HTMLDivElement | null>(null)
  const nameInputRef = useRef<HTMLInputElement | null>(null)
  const revealEditor = useRef(false)

  // Mirror mode: another Mac's hub stands in for this Mac's server, which is neither shown nor started.
  const hubUrl = mirrorHubUrl ?? DEFAULT_SERVER_URL
  const hub = profiles.find(profile => profile.serverUrl === hubUrl) ?? null
  /** Remote profiles are proxied through the hub as `${hubUrl}/api/remote/<id>`; that path on another host is a plain saved server. */
  const isHubRemote = (url: string) => url.startsWith(`${hubUrl}/api/remote/`)
  const remoteIdOf = (url: string) => isHubRemote(url) ? url.slice(`${hubUrl}/api/remote/`.length) : null
  const ordered = hub ? [hub, ...profiles.filter(profile => profile.id !== hub.id)] : profiles

  const openEditor = (next: ServerDraft) => {
    revealEditor.current = true
    setEditorError(null)
    setDeployProgress([])
    setDraft(next)
  }

  const editedProfile = useMemo(
    () => profiles.find(profile => profile.id === draft?.profileId) ?? null,
    [draft?.profileId, profiles, getLocale()]
  )
  // A remote the hub manages: the hub keeps its name and can move it to another host or install dir. The hub's own
  // profile has a fixed address and a name on this Mac only.
  const hubRemote = Boolean(hub && editedProfile && isHubRemote(editedProfile.serverUrl))

  useEffect(() => {
    if (addRequest > 0) {
      setBusy(null)
      openEditor(emptyDraft())
    }
  }, [addRequest])
  useEffect(() => {
    if (manageRequest > 0) {
      setBusy(null)
      setDraft(null)
      setEditorError(null)
    }
  }, [manageRequest])
  useEffect(() => {
    if (!draft || !revealEditor.current) return
    revealEditor.current = false
    editorRef.current?.scrollIntoView?.({ block: 'nearest' })
    nameInputRef.current?.focus({ preventScroll: true })
  }, [draft])

  const beginEdit = (profile: PublicServerProfile) => {
    openEditor({ profileId: profile.id, name: profile.name, openedName: profile.name, serverUrl: profile.serverUrl, accessToken: '', sshHost: profile.sshHost ?? '', installDir: '', password: '', resetServerIdentity: false })
    setConfirmRemoveId(null)
  }

  const refreshProfiles = async () => {
    const next = await window.agentsDock.servers.list()
    useAppStore.setState({ profiles: next })
    return next
  }

  const updateDraft = (patch: Partial<ServerDraft>) => {
    setDraft(current => current ? { ...current, ...patch } : current)
  }

  const [deployProgress, setDeployProgress] = useState<ServerSetupProgress[]>([])
  useEffect(() => window.agentsDock.events?.on?.('server:setup-progress', value => {
    setDeployProgress(current => [...current.slice(-49), value])
  }), [])

  // One-field add: the hub deploys the server on the SSH host, keeps the tunnel and
  // registers the remote; the main process copies the registry into profiles.
  const deploy = async () => {
    const host = draft?.sshHost.trim()
    if (!draft || !host || busy) return
    setEditorError(null)
    setBusy('deploy')
    setDeployProgress([])
    let added = false
    try {
      // The password goes untrimmed: spaces can be part of it.
      const input = { sshHost: host, installDir: draft.installDir.trim() || undefined, name: draft.name.trim() || undefined, password: draft.password || undefined }
      const { profile, cliFailures } = await window.agentsDock.remoteServers.deploy(input)
      added = true
      trackEvent('server_added', { success: true })
      await refreshProfiles()
      // The profile now exists: if the switch below fails, a retry must edit or
      // switch to it, not redeploy and add a second profile for the same host.
      // The add form's install dir would read as a move in the edit form.
      setDraft(current => current ? { ...current, profileId: profile.id, openedName: profile.name, installDir: '' } : current)
      // What the deploy's CLI step could not do stays in the form, which then stays open: the switch remounts
      // this list and clears the app's notice. The new server is in the list, where Use switches to it.
      if (cliFailures?.length) {
        setEditorError(t('hub.deployedCliFailures', { failures: cliFailures.join('; ') }))
        return
      }
      const switched = await switchServer(profile.id)
      if (!switched || useAppStore.getState().activeProfileId !== profile.id) throw new Error(`“${profile.name}” was saved, but AgentsDock could not switch to it.`)
      setDraft(null)
    } catch (error) {
      if (!added) trackEvent('server_added', { success: false })
      setEditorError(errorMessage(error))
    } finally {
      setBusy(null)
    }
  }

  const save = async () => {
    if (!draft?.profileId) return
    setBusy('save')
    setEditorError(null)
    try {
      if (!editedProfile) throw new Error('This server profile no longer exists.')
      const name = draft.name.trim() || editedProfile.name
      const renamed = name !== draft.openedName
      const serverUrl = draft.serverUrl.trim()
      const urlChanged = !hubRemote && Boolean(serverUrl) && serverUrl !== editedProfile.serverUrl
      const accessToken = draft.accessToken.trim()
      const tokenChanged = !hubRemote && Boolean(accessToken)
      // A hub remote is renamed on the hub, not in this Mac's profile: the profile then takes the name the hub saved.
      const patch = {
        ...(renamed && !hubRemote ? { name } : {}),
        ...(urlChanged ? { serverUrl } : {}),
        ...(tokenChanged ? { accessToken } : {}),
        ...(draft.resetServerIdentity ? { resetServerIdentity: true } : {})
      }
      const current = useAppStore.getState()
      if (current.switchingProfileId) throw new Error('Wait for the current server switch to finish, then save again.')
      if (renamed && hubRemote) await window.agentsDock.remoteServers.rename(draft.profileId, name)
      if (draft.profileId === current.activeProfileId && (patch.resetServerIdentity || patch.serverUrl || patch.accessToken)) {
        const generation = current.profileGeneration
        const switched = await switchServer(draft.profileId, true, patch)
        const reopened = useAppStore.getState()
        if (!switched || reopened.activeProfileId !== draft.profileId || reopened.profileGeneration <= generation) {
          throw new Error('The updated server could not be reopened safely.')
        }
      } else {
        if (Object.keys(patch).length) await window.agentsDock.servers.update(draft.profileId, patch)
        await refreshProfiles()
      }
      const sshHost = draft.sshHost.trim()
      const installDir = draft.installDir.trim() || undefined
      if (hubRemote && (sshHost !== editedProfile.sshHost || installDir)) {
        // 'deploy' makes Cancel stop the hub's job, as in the add form.
        setBusy('deploy')
        setDeployProgress([])
        // The row's note is about the install this move leaves.
        noteRow(draft.profileId, null)
        const cliFailures = await window.agentsDock.remoteServers.move(draft.profileId, { sshHost, installDir })
        // The form closes over the deploy's log, so the moved server's row keeps what its CLI step could not do.
        if (cliFailures?.length) useMovedCliFailures.setState({ [draft.profileId]: { kind: 'redeploy', failed: true, text: t('hub.movedCliFailures', { failures: cliFailures.join('; ') }) } })
        await refreshProfiles()
      }
      setDraft(null)
    } catch (error) {
      const detail = errorMessage(error)
      setEditorError(detail)
      useAppStore.getState().setError(detail)
    } finally {
      setBusy(null)
    }
  }

  const sensors = useSensors(useSensor(PointerSensor, { activationConstraint: { distance: 5 } }), useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }))
  const onDragEnd = async ({ active, over }: DragEndEvent) => {
    const order = over ? serverOrderAfterDrag(profiles, hub?.id ?? null, String(active.id), String(over.id)) : null
    if (!order) return
    setBusy(`move:${active.id}`)
    try {
      const next = await window.agentsDock.servers.reorder(order)
      useAppStore.setState({ profiles: next })
    } catch (error) {
      useAppStore.getState().setError(errorMessage(error))
    } finally {
      setBusy(null)
    }
  }

  const activate = async (profileId: string) => {
    if (profileId === activeProfileId || switchingProfileId) return
    setActivationError(null)
    setBusy(`switch:${profileId}`)
    try {
      const switched = await switchServer(profileId)
      if (!switched || useAppStore.getState().activeProfileId !== profileId) throw new Error('The requested server was not activated.')
      trackEvent('server_switched', { success: true })
      useAppStore.getState().setModal('settings', false)
      useAppStore.getState().setModal('appSettings', false)
    } catch (error) {
      trackEvent('server_switched', { success: false })
      const detail = errorMessage(error)
      setActivationError({ profileId, message: detail })
      useAppStore.getState().setError(detail)
    } finally {
      setBusy(null)
    }
  }

  // The hub is down (e.g. launchd has not started it yet after login): start its LaunchAgent in place.
  const startHub = async (profileId: string) => {
    setActivationError(null)
    setBusy(`start:${profileId}`)
    try {
      await window.agentsDock.hub.startLocalServer()
    } catch (error) {
      setActivationError({ profileId, message: errorMessage(error) })
    } finally {
      setBusy(null)
    }
  }

  const remove = async (profile: PublicServerProfile) => {
    if (confirmRemoveId !== profile.id) {
      setConfirmRemoveId(profile.id)
      return
    }
    setBusy(`remove:${profile.id}`)
    try {
      if (hub && isHubRemote(profile.serverUrl)) {
        // The active remote is removed after switching to the hub.
        if (profile.id === useAppStore.getState().activeProfileId && !await switchServer(hub.id)) return
        await window.agentsDock.remoteServers.remove(profile.id)
      } else {
        // Legacy profile that is neither the hub nor one of its remotes.
        await window.agentsDock.servers.remove(profile.id)
      }
      await refreshProfiles()
      if (draft?.profileId === profile.id) setDraft(null)
      setConfirmRemoveId(null)
    } catch (error) {
      useAppStore.getState().setError(errorMessage(error))
    } finally {
      setBusy(null)
    }
  }

  // Works whichever server is active: the main process talks to the hub (redeploy) or to that server (CLI).
  const noteRow = (profileId: string, work: RowWork | null) => {
    useMovedCliFailures.setState(({ [profileId]: _moved, ...rest }) => rest, true)
    setRowWork(({ [profileId]: _previous, ...rest }) => work ? { ...rest, [profileId]: work } : rest)
  }
  // Forward SSH keeps a local SSH host named after the server (like SkyPilot's cluster aliases), so
  // `ssh <name>` and Zed reach it; the main process writes the alias from the host's resolved options.
  const toggleSshForward = async (profile: PublicServerProfile) => {
    if (!profile.sshForward && !SSH_HOST_ALIAS_PATTERN.test(profile.name)) {
      noteRow(profile.id, { kind: 'ssh', failed: true, text: t('sshForward.invalidName', { host: profile.name }) })
      return
    }
    noteRow(profile.id, { kind: 'ssh', working: true, text: profile.sshForward ? t('sshForward.disable', { host: profile.name }) : t('sshForward.enable', { host: profile.name }) })
    try {
      await window.agentsDock.servers.update(profile.id, { sshForward: !profile.sshForward })
      await refreshProfiles()
      noteRow(profile.id, null)
    } catch (error) {
      noteRow(profile.id, { kind: 'ssh', failed: true, text: cleanIPCError(errorMessage(error)) })
    }
  }
  // The hub keeps the flag, so the switcher and pickers on every client follow it; the row stays here to show it again.
  const toggleHidden = async (profile: PublicServerProfile) => {
    noteRow(profile.id, { kind: 'visibility', working: true, text: t(profile.hidden ? 'serverVisibility.show' : 'serverVisibility.hide', { server: profile.name }) })
    try {
      await window.agentsDock.remoteServers.setHidden(profile.id, !profile.hidden)
      await refreshProfiles()
      noteRow(profile.id, null)
    } catch (error) {
      noteRow(profile.id, { kind: 'visibility', failed: true, text: cleanIPCError(errorMessage(error)) })
    }
  }
  const hubRestarting = Boolean(hub && rowWork[hub.id]?.kind === 'redeploy' && rowWork[hub.id]?.working)
  const redeploy = async (profile: PublicServerProfile, force: boolean) => {
    noteRow(profile.id, { kind: 'redeploy', working: true, text: t('hub.redeploying') })
    const stop = window.agentsDock.events?.on?.('remote-servers:redeploy-progress', value => {
      if (value.profileId && value.profileId !== profile.id) return
      noteRow(profile.id, { kind: 'redeploy', working: true, text: value.message })
    })
    try {
      const { redeployed, running, cliFailures } = await window.agentsDock.remoteServers.redeploy(profile.id, force)
      noteRow(profile.id, redeployed
        ? cliFailures?.length
          ? { kind: 'redeploy', failed: true, text: t('hub.redeployedCliFailures', { failures: cliFailures.join('; ') }) }
          : { kind: 'redeploy', text: t('hub.redeployed') }
        : { kind: 'redeploy', confirm: true, text: running === null ? t('hub.redeployUnchecked') : running === 0 ? t('hub.redeployBackground') : t('hub.redeployRunning', { count: running }) })
    } catch (error) {
      noteRow(profile.id, { kind: 'redeploy', failed: true, text: cleanIPCError(errorMessage(error)) })
    } finally {
      stop?.()
    }
  }
  // The hub row's Restart. Its work is kind 'redeploy', like Update & redeploy all's restart step, so remote
  // Redeploys stay disabled while the hub restarts; `busy` disables the other row actions, as for Start.
  const restartHub = async (profile: PublicServerProfile, force: boolean) => {
    noteRow(profile.id, { kind: 'redeploy', working: true, text: t('updateAll.restarting') })
    setBusy(`restart:${profile.id}`)
    try {
      const { restarted, running } = await window.agentsDock.hub.restartLocalServer(force)
      noteRow(profile.id, restarted
        ? { kind: 'redeploy', text: t('hub.restarted') }
        : { kind: 'redeploy', confirm: true, text: running === null ? t('hub.redeployUnchecked') : t('hub.redeployRunning', { count: running }) })
    } catch (error) {
      noteRow(profile.id, { kind: 'redeploy', failed: true, text: cleanIPCError(errorMessage(error)) })
    } finally {
      setBusy(null)
    }
  }
  const updateCli = async (profile: PublicServerProfile, backend: 'claude' | 'codex' | 'cursor' | 'gemini') => {
    noteRow(profile.id, { kind: 'cli', working: true, text: t('runtimeUpdate.updating') })
    try {
      const { output, diagnostic } = await window.agentsDock.servers.updateCli(profile.id, backend)
      if (profile.id === useAppStore.getState().activeProfileId) {
        useAppStore.setState(state => ({ health: state.health && { ...state.health, runtimes: { ...state.health.runtimes, [backend]: diagnostic } } }))
      }
      noteRow(profile.id, { kind: 'cli', text: output.split('\n').at(-1) || t('runtimeUpdate.done') })
    } catch (error) {
      noteRow(profile.id, { kind: 'cli', failed: true, text: cleanIPCError(errorMessage(error)) })
    }
  }

  // A row action running beside the hub restart or a redeploy would collide with it: `busy` disables them during a run.
  const updateAllBlocked = Boolean(busy) || Object.values(rowWork).some(work => work.working)
  // A run that ends without a last note for a row (it failed as a whole, or this app only followed it) must not
  // leave that row showing a step: a working row keeps every action disabled.
  const endRowSteps = () => setRowWork(current => Object.fromEntries(Object.entries(current).filter(([, work]) => !work.working)))
  // The progress listener of the last Update & redeploy all. It stays after the call resolves, until the next
  // run or until this list closes: the rows' last notes are sent right before the call's result, and the
  // result can reach this window first. Measured with Electron 43.1.1, six events sent before the result: in
  // 1013 of 3000 calls the result arrived before all six had, mostly after the first. With the listener
  // removed at the result, those rows kept showing a step and every action stayed disabled.
  const stopUpdateAllProgress = useRef<(() => void) | undefined>(undefined)
  useEffect(() => () => stopUpdateAllProgress.current?.(), [])
  const updateAll = async (force: boolean) => {
    setUpdateAllConfirm(null)
    // Each row shows its own step; notes left from earlier row actions (such as Redeploy anyway) go.
    useMovedCliFailures.setState({}, true)
    setRowWork({})
    setBusy('update-all')
    stopUpdateAllProgress.current?.()
    stopUpdateAllProgress.current = window.agentsDock.events?.on?.('remote-servers:update-all-progress', progress => {
      if (progress.step === 'restart') noteRow(progress.profileId, { kind: 'redeploy', working: true, text: t('updateAll.restarting') })
      else if (progress.step === 'redeploy') noteRow(progress.profileId, { kind: 'redeploy', working: true, text: progress.message })
      else if (progress.step === 'done') noteRow(progress.profileId, { kind: 'cli', failed: progress.failed, text: progress.message })
      else noteRow(progress.profileId, { kind: 'cli', working: true, text: t(cliProgressMessages[progress.step]) })
    })
    try {
      const running = await window.agentsDock.remoteServers.updateAll(force)
      if (running.length) setUpdateAllConfirm(running)
    } catch (error) {
      // The run failed as a whole: a line that arrives now must not put a row back on a step.
      stopUpdateAllProgress.current?.()
      endRowSteps()
      if (hub) noteRow(hub.id, { kind: 'redeploy', failed: true, text: cleanIPCError(errorMessage(error)) })
    } finally {
      setBusy(null)
    }
  }

  // A deploy or Update & redeploy all the hub already runs when this list opens: one a phone started, or this app
  // before its window reloaded. Its latest line shows under the heading, and `busy` keeps the actions that would
  // collide with it disabled, as during a run started here.
  const [hubJob, setHubJob] = useState<{ text: string; failed?: boolean } | null>(null)
  const hubId = hub?.id
  useEffect(() => {
    if (!hubId) return
    let open = true
    let following = false
    let ended = false
    const stop = window.agentsDock.events?.on?.('remote-servers:running-job-progress', value => {
      // The listener stays until the list closes: a row's result sent right before the call's result can arrive
      // after it (see stopUpdateAllProgress). Such a late result still shows; nothing else does, and the list
      // stays free.
      if (!open || (ended && !value.finished)) return
      if (!ended) {
        following = true
        setBusy('update-all')
      }
      // Update & redeploy all redeploys remotes at once: a line about one server shows on that server's row, and
      // the row ends with the server's result as soon as the hub has it.
      if (!value.profileId) setHubJob({ text: t('updateAll.hubJob', { message: value.message }) })
      else if (value.finished) noteRow(value.profileId, { kind: 'cli', failed: value.finished.failed, text: value.message })
      else noteRow(value.profileId, { kind: 'redeploy', working: true, text: value.message })
    })
    void window.agentsDock.remoteServers.followRunningJob().then(
      result => { if (open && result) setHubJob(result.failures ? { failed: true, text: result.failures } : null) },
      error => { if (open) setHubJob({ failed: true, text: cleanIPCError(errorMessage(error)) }) }
    ).finally(() => {
      ended = true
      // Only a `busy` this effect set: a run the user started meanwhile owns its own.
      if (open && following) {
        setBusy(null)
        endRowSteps()
      }
    })
    return () => { open = false; stop?.() }
  }, [hubId])

  // Phones connect to the same hub over Tailscale; the token stays in the main process.
  const [pairingUrl, setPairingUrl] = useState<string | null>(null)
  const [tokenCopied, setTokenCopied] = useState(false)
  const tokenCopyTimerRef = useRef<number | null>(null)
  useEffect(() => () => {
    if (tokenCopyTimerRef.current !== null) window.clearTimeout(tokenCopyTimerRef.current)
  }, [])
  const hubHasToken = Boolean(hub?.hasAccessToken)
  useEffect(() => {
    if (!hubHasToken) return
    let active = true
    void window.agentsDock.hub.pairingUrl().then(url => { if (active) setPairingUrl(url) })
    return () => { active = false }
  }, [hubHasToken])
  const copyToken = async () => {
    if (!await window.agentsDock.hub.copyToken()) return
    if (tokenCopyTimerRef.current !== null) window.clearTimeout(tokenCopyTimerRef.current)
    setTokenCopied(true)
    tokenCopyTimerRef.current = window.setTimeout(() => {
      tokenCopyTimerRef.current = null
      setTokenCopied(false)
    }, 2_000)
  }

  const [mirrorDraft, setMirrorDraft] = useState<{ hubUrl: string; accessToken: string } | null>(null)
  const [mirrorError, setMirrorError] = useState<string | null>(null)
  const [delegatedHubInfo, setDelegatedHubInfo] = useState<DelegatedHubInfo | null>(null)
  const [delegatedHubNote, setDelegatedHubNote] = useState<{ text: string; failed?: boolean } | null>(null)
  const refreshDelegatedHub = async () => {
    const loader = window.agentsDock.remoteServers?.getDelegatedHub
    if (!hub || !loader) {
      setDelegatedHubInfo(null)
      return
    }
    try {
      setDelegatedHubInfo(await loader())
    } catch {
      setDelegatedHubInfo(null)
    }
  }
  useEffect(() => {
    if (!hub?.id) {
      setDelegatedHubInfo(null)
      return
    }
    let active = true
    const loader = window.agentsDock.remoteServers?.getDelegatedHub
    if (!loader) return
    void loader().then(info => { if (active) setDelegatedHubInfo(info) }, () => { if (active) setDelegatedHubInfo(null) })
    return () => { active = false }
  }, [hub?.id, profiles.length])

  const refreshAfterDelegationChange = async () => {
    // Both hubs can report the same revision for completely different groups.
    const app = useAppStore.getState()
    await app.selectGroupChat(null)
    useAppStore.setState({ groupChats: [], groupChatEvents: {}, groupChatHasMore: {}, groupChatsRevision: undefined })
    await Promise.all([refreshProfiles(), refreshDelegatedHub(), app.refreshGroupChats()])
  }

  const setAsDelegatedHub = async (profile: PublicServerProfile, syncAuth: boolean) => {
    setDelegatedHubNote(null)
    noteRow(profile.id, { kind: 'delegated-hub', working: true, text: t('delegatedHub.setting') })
    setBusy(`delegate:${profile.id}`)
    try {
      const result = await window.agentsDock.remoteServers.setDelegatedHub(profile.id, { syncAuth })
      await refreshAfterDelegationChange()
      noteRow(profile.id, null)
      if (result.auth_sync) {
        setDelegatedHubNote({
          text: result.auth_sync.synced.length
            ? t('delegatedHub.syncedAuth', { server: result.auth_sync.remote_name, providers: result.auth_sync.synced.join(', ') })
            : t('delegatedHub.syncedAuthNone', { server: result.auth_sync.remote_name })
        })
      }
    } catch (error) {
      noteRow(profile.id, { kind: 'delegated-hub', failed: true, text: cleanIPCError(errorMessage(error)) })
    } finally {
      setBusy(null)
    }
  }

  const syncDelegatedHubAuth = async () => {
    setDelegatedHubNote(null)
    setBusy('delegate-sync-auth')
    try {
      const result = await window.agentsDock.remoteServers.syncDelegatedHubAuth()
      await refreshDelegatedHub()
      setDelegatedHubNote({
        text: result.synced.length
          ? t('delegatedHub.syncedAuth', { server: result.remote_name, providers: result.synced.join(', ') })
          : t('delegatedHub.syncedAuthNone', { server: result.remote_name })
      })
    } catch (error) {
      setDelegatedHubNote({ failed: true, text: cleanIPCError(errorMessage(error)) })
    } finally {
      setBusy(null)
    }
  }

  const disableDelegatedHub = async () => {
    setDelegatedHubNote(null)
    setBusy('delegate-clear')
    try {
      await window.agentsDock.remoteServers.clearDelegatedHub()
      await refreshAfterDelegationChange()
    } catch (error) {
      setDelegatedHubNote({ failed: true, text: cleanIPCError(errorMessage(error)) })
    } finally {
      setBusy(null)
    }
  }
  const delegatedStatus = delegatedHubInfo?.status ?? null
  const directRemoteIdSet = useMemo(() => new Set(delegatedHubInfo?.directRemoteIds ?? []), [delegatedHubInfo])
  const delegatedRemoteIdSet = useMemo(() => new Set(delegatedHubInfo?.delegatedRemoteIds ?? []), [delegatedHubInfo])
  // On success AgentsDock quits before either call returns, so `busy` stays set; they settle only when they fail.
  const startMirror = async () => {
    if (!mirrorDraft || busy) return
    setMirrorError(null)
    setBusy('mirror-start')
    try {
      await window.agentsDock.hub.startMirror({ hubUrl: mirrorDraft.hubUrl.trim(), accessToken: mirrorDraft.accessToken })
    } catch (error) {
      setMirrorError(cleanIPCError(errorMessage(error)))
      setBusy(null)
    }
  }
  const stopMirror = async () => {
    setBusy('mirror-stop')
    try {
      await window.agentsDock.hub.stopMirror()
    } catch (error) {
      useAppStore.getState().setError(cleanIPCError(errorMessage(error)))
      setBusy(null)
    }
  }

  return <section className="server-management" aria-label={t("ui.ServerManagement.ServerManagement.saved_servers_4bf0848")}>
    <div className="server-management-heading">
      <div>
        <strong>{t("ui.ServerManagement.ServerManagement.servers_68d7beb")}</strong><small>{t("ui.ServerManagement.ServerManagement.each_server_keeps_its_own_chats_drafts_fil_35087b7")}</small>
        {updateAllConfirm && <div className="server-management-work">
          <small role="status">{t('updateAll.running', {
            servers: updateAllConfirm.map(server => server.running === null
              ? t('updateAll.unchecked', { server: server.name })
              : server.running === 0
                ? t('updateAll.background', { server: server.name })
                : t('updateAll.count', { server: server.name, count: server.running })).join(', ')
          })}</small>
          <button type="button" className="danger-button compact" disabled={updateAllBlocked} onClick={() => void updateAll(true)}>{t('updateAll.anyway')}</button>
          <button type="button" className="quiet-button" onClick={() => setUpdateAllConfirm(null)}>{t('editor.cancel')}</button>
        </div>}
        {hubJob && <div className="server-management-work">
          <small className={hubJob.failed ? 'server-management-error' : ''} role={hubJob.failed ? 'alert' : 'status'}>{hubJob.text}</small>
        </div>}
      </div>
      {hub && <button type="button" className="quiet-button" disabled={updateAllBlocked} title={t('updateAll.title')} onClick={() => void updateAll(false)}>
        {busy === 'update-all' ? <LoaderCircle className="spin" size={13} /> : <RefreshCw size={13} />}{' '}{t('updateAll.label')}
      </button>}
      <button type="button" className="quiet-button" disabled={Boolean(busy) || !hub} title={hub ? undefined : t('hub.localServerRequired')} onClick={() => openEditor(emptyDraft())}><Plus size={13} />{" "}{t("ui.ServerManagement.ServerManagement.add_server_1099b2a")}</button>
    </div>
    <div className="server-management-list">
      <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={event => void onDragEnd(event)}>
      <SortableContext items={ordered.filter(profile => profile.id !== hub?.id).map(profile => profile.id)} strategy={verticalListSortingStrategy}>
      {ordered.map(profile => {
        const current = profile.id === activeProfileId
        const working = busy === `switch:${profile.id}` || switchingProfileId === profile.id
        const rowActivationError = activationError?.profileId === profile.id ? activationError.message : null
        const details = [profile.serverIdentity ? t("ui.ServerManagement.identity_96fbbb0", { "id": String(profile.serverIdentity) }) : '', profile.serverVersion ? `AgentsServer ${profile.serverVersion}` : ''].filter(Boolean).join(' · ')
        const removableActive = current && hub !== null && isHubRemote(profile.serverUrl)
        const starting = busy === `start:${profile.id}`
        // The row reads offline while the restarting hub is down; it keeps Restart's spinner instead of offering Start.
        const restarting = busy === `restart:${profile.id}`
        const hubDown = profile.id === hub?.id && (profile.connectionState === 'offline' || profile.connectionState === 'retrying')
        const work = movedCliFailures[profile.id] ?? rowWork[profile.id]
        const remoteId = remoteIdOf(profile.serverUrl)
        const isActiveDelegatedHub = Boolean(delegatedStatus?.active && remoteId && delegatedStatus.remote_id === remoteId)
        const isDelegatedSubRemote = Boolean(remoteId && delegatedRemoteIdSet.has(remoteId))
        const canSetDelegatedHub = Boolean(hub && !mirrorHubUrl && remoteId && !isActiveDelegatedHub && !isDelegatedSubRemote && (directRemoteIdSet.size === 0 || directRemoteIdSet.has(remoteId)) && window.agentsDock.remoteServers?.setDelegatedHub)
        return <SortableServerRow key={profile.id} profile={profile} pinned={profile.id === hub?.id} disabled={Boolean(busy)} className={`server-management-row${current ? ' active' : ''}`}>
          <span className={`server-connection-dot ${profile.connectionState}`} title={connectionLabel(profile)} role="img" aria-label={connectionLabel(profile)} />
          <div className="server-management-copy">
            <strong>
              {profile.name}
              {current && <span>{t("ui.ServerManagement.active_9234069")}</span>}
              {isActiveDelegatedHub && <span className="server-delegated-hub-badge">{t('delegatedHub.badge')}</span>}
              {isDelegatedSubRemote && <span className="server-hidden-badge">{t('delegatedHub.viaBadge', { server: delegatedStatus?.remote_name || 'Hub' })}</span>}
              {profile.hidden && <span className="server-hidden-badge">{t('serverVisibility.hidden')}</span>}
            </strong>
            <small>{profile.sshHost || profile.serverUrl}</small>
            {(details || profile.lastConnectionError || rowActivationError) && <small className={rowActivationError || profile.lastConnectionError ? profile.connectionState === 'degraded' && !rowActivationError ? 'server-management-warning' : 'server-management-error' : ''}>
              {rowActivationError || profile.lastConnectionError || details}
            </small>}
            {work && <div className="server-management-work">
              <small className={work.failed ? 'server-management-error' : ''} role={work.failed ? 'alert' : 'status'}>{work.text}</small>
              {/* Apart from the Redeploy and Restart icons, so a double click there cannot confirm. */}
              {work.confirm && <>
                {work.kind === 'delegated-hub'
                  ? <>
                    <button type="button" className="primary-button compact" disabled={Boolean(busy)} onClick={() => void setAsDelegatedHub(profile, true)}>{t('delegatedHub.setAndSync')}</button>
                    <button type="button" className="quiet-button" disabled={Boolean(busy)} onClick={() => void setAsDelegatedHub(profile, false)}>{t('delegatedHub.setOnly')}</button>
                  </>
                  : profile.id === hub?.id
                    ? <button type="button" className="danger-button compact" disabled={updateAllBlocked} onClick={() => void restartHub(profile, true)}>{t('hub.restartAnyway')}</button>
                    : <button type="button" className="danger-button compact" disabled={Boolean(busy) || hubRestarting || work?.working} onClick={() => void redeploy(profile, true)}>{t('hub.redeployAnyway')}</button>}
                <button type="button" className="quiet-button" onClick={() => noteRow(profile.id, null)}>{t('editor.cancel')}</button>
              </>}
            </div>}
          </div>
          <div className="server-management-actions">
            {!mirrorHubUrl && (hubDown || starting) && !restarting && <button type="button" className="quiet-button" aria-label={t('hub.startLabel', { server: profile.name })} disabled={Boolean(busy)} onClick={() => void startHub(profile.id)}>{starting && <LoaderCircle className="spin" size={12} />} {starting ? t('hub.starting') : t('hub.start')}</button>}
            {!current && <button type="button" className="quiet-button" aria-label={working ? t("ui.ServerManagement.switching_to_e7437c0", { "server": String(profile.name) }) : t("ui.ServerManagement.use_367b9be", { "server": String(profile.name) })} disabled={Boolean(busy) || Boolean(switchingProfileId)} onClick={() => void activate(profile.id)}>{working && <LoaderCircle className="spin" size={12} />} {working ? t("ui.ServerManagement.switching_b7b9fbf") : t("ui.ServerManagement.use_c36d819")}</button>}
            <button type="button" className="icon-button" aria-label={t("ui.ServerManagement.edit_966e044", { "server": String(profile.name) })} disabled={Boolean(busy)} onClick={() => beginEdit(profile)}><Pencil size={13} /></button>
            <DropdownMenu.Root>
              <DropdownMenu.Trigger className="icon-button" aria-label={t('runtimeUpdate.menuLabel', { server: profile.name })} title={t('runtimeUpdate.update')} disabled={Boolean(busy) || work?.working}>
                {work?.kind === 'cli' && work.working ? <LoaderCircle className="spin" size={12} /> : <Download size={13} />}
              </DropdownMenu.Trigger>
              <DropdownMenu.Portal>
                <DropdownMenu.Content className="menu-content" align="end" sideOffset={4}>
                  <DropdownMenu.Item className="menu-item" onSelect={() => void updateCli(profile, 'claude')}>{t('runtimeUpdate.claude')}</DropdownMenu.Item>
                  <DropdownMenu.Item className="menu-item" onSelect={() => void updateCli(profile, 'codex')}>{t('runtimeUpdate.codex')}</DropdownMenu.Item>
                  <DropdownMenu.Item className="menu-item" onSelect={() => void updateCli(profile, 'cursor')}>{t('runtimeUpdate.cursor')}</DropdownMenu.Item>
                  <DropdownMenu.Item className="menu-item" onSelect={() => void updateCli(profile, 'gemini')}>{t('runtimeUpdate.gemini')}</DropdownMenu.Item>
                </DropdownMenu.Content>
              </DropdownMenu.Portal>
            </DropdownMenu.Root>
            {canSetDelegatedHub && <button
              type="button"
              className="icon-button"
              aria-label={t('delegatedHub.setLabel', { server: profile.name })}
              title={t('delegatedHub.setTitle')}
              disabled={Boolean(busy) || work?.working}
              onClick={() => noteRow(profile.id, { kind: 'delegated-hub', confirm: true, text: t('delegatedHub.confirm', { server: profile.name }) })}
            >{work?.kind === 'delegated-hub' && work.working ? <LoaderCircle className="spin" size={12} /> : <Cloud size={13} />}</button>}
            {hub && isHubRemote(profile.serverUrl) && <button
              type="button"
              className="icon-button"
              aria-label={t('hub.redeployLabel', { server: profile.name })}
              title={t('hub.redeployTitle')}
              disabled={Boolean(busy) || hubRestarting || work?.working}
              onClick={() => void redeploy(profile, false)}
            >{work?.kind === 'redeploy' && work.working ? <LoaderCircle className="spin" size={12} /> : <RotateCw size={13} />}</button>}
            {profile.id === hub?.id && (!hubDown || restarting) && <button
              type="button"
              className="icon-button"
              aria-label={t('hub.restartLabel', { server: profile.name })}
              title={t('hub.restartTitle')}
              disabled={updateAllBlocked}
              onClick={() => void restartHub(profile, false)}
            >{work?.kind === 'redeploy' && work.working ? <LoaderCircle className="spin" size={12} /> : <RotateCw size={13} />}</button>}
            {profile.sshHost && <button
              type="button"
              className={`icon-button${profile.sshForward ? ' active' : ''}`}
              aria-pressed={Boolean(profile.sshForward)}
              aria-label={profile.sshForward ? t('sshForward.disable', { host: profile.name }) : t('sshForward.enable', { host: profile.name })}
              title={t('sshForward.title', { host: profile.name, target: profile.sshHost })}
              disabled={Boolean(busy) || work?.working}
              onClick={() => void toggleSshForward(profile)}
            >{work?.kind === 'ssh' && work.working ? <LoaderCircle className="spin" size={12} /> : <Cable size={13} />}</button>}
            {hub && isHubRemote(profile.serverUrl) && <button
              type="button"
              className="icon-button"
              aria-label={t(profile.hidden ? 'serverVisibility.show' : 'serverVisibility.hide', { server: profile.name })}
              title={t(profile.hidden ? 'serverVisibility.showTitle' : 'serverVisibility.hideTitle', { server: profile.name })}
              disabled={Boolean(busy) || work?.working}
              onClick={() => void toggleHidden(profile)}
            >{work?.kind === 'visibility' && work.working ? <LoaderCircle className="spin" size={12} /> : profile.hidden ? <EyeOff size={13} /> : <Eye size={13} />}</button>}
            {profile.id !== hub?.id && <button
              type="button"
              className={confirmRemoveId === profile.id ? 'danger-button compact' : 'icon-button'}
              aria-label={current && !removableActive ? t("ui.ServerManagement.cannot_remove_active_server_b699625", { "server": String(profile.name) }) : t("ui.ServerManagement.remove_6f8460e", { "filename": String(profile.name) })}
              title={removableActive ? t('hub.removeActiveRemote', { hub: hub.name }) : current ? t("ui.ServerManagement.switch_to_another_server_before_removing_t_1ed6f7e") : t('hub.removeServer')}
              disabled={(current && !removableActive) || Boolean(busy)}
              onClick={() => void remove(profile)}
            >{working ? <LoaderCircle className="spin" size={12} /> : confirmRemoveId === profile.id ? 'Confirm' : <Trash2 size={13} />}</button>}
          </div>
        </SortableServerRow>
      })}
      </SortableContext>
      </DndContext>
    </div>
    {delegatedStatus?.active && <div className="server-management-mirror">
      <small>
        {delegatedStatus.reachable
          ? t('delegatedHub.activeOnline', { server: delegatedStatus.remote_name || delegatedStatus.remote_id || 'Hub', port: delegatedStatus.reverse_port ?? 17850 })
          : t('delegatedHub.activeOffline', { server: delegatedStatus.remote_name || delegatedStatus.remote_id || 'Hub' })}
        {delegatedHubNote && <> · <span className={delegatedHubNote.failed ? 'server-management-error' : ''}>{delegatedHubNote.text}</span></>}
      </small>
      <button type="button" className="quiet-button" disabled={Boolean(busy)} onClick={() => void syncDelegatedHubAuth()}>
        {busy === 'delegate-sync-auth' ? <LoaderCircle className="spin" size={12} /> : <KeyRound size={12} />}{' '}
        {busy === 'delegate-sync-auth' ? t('delegatedHub.syncingAuth') : t('delegatedHub.syncAuth')}
      </button>
      <button type="button" className="quiet-button" disabled={Boolean(busy)} onClick={() => void disableDelegatedHub()}>
        {busy === 'delegate-clear' ? t('delegatedHub.disabling') : t('delegatedHub.disable')}
      </button>
    </div>}
    {hubHasToken && <div className="server-management-pairing">
      <small>{t('hub.pairing.title')}</small>
      <code>{pairingUrl ?? t('hub.pairing.unavailable')}</code>
      <button type="button" className="quiet-button" onClick={() => void copyToken()}>{tokenCopied ? t('hub.pairing.copied') : t('hub.pairing.copyToken')}</button>
    </div>}
    {mirrorHubUrl
      ? <div className="server-management-mirror">
        <small>{t('mirror.active', { host: new URL(mirrorHubUrl).host })}</small>
        <button type="button" className="quiet-button" disabled={Boolean(busy)} onClick={() => void stopMirror()}>{busy === 'mirror-stop' ? t('mirror.restarting') : t('mirror.stop')}</button>
      </div>
      : mirrorDraft
        ? <div className="server-management-editor">
          <div className="server-management-editor-heading"><div><strong>{t('mirror.title')}</strong><small>{t('mirror.hint')}</small></div></div>
          <label><span>{t('mirror.address')}</span><input value={mirrorDraft.hubUrl} disabled={busy === 'mirror-start'} onChange={event => setMirrorDraft({ ...mirrorDraft, hubUrl: event.target.value })} placeholder="http://mac-name.tailnet.ts.net:7850" autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false} /></label>
          <p className="field-hint">{t('mirror.addressHint')}</p>
          <label><span>{t('mirror.token')}</span><input type="password" value={mirrorDraft.accessToken} disabled={busy === 'mirror-start'} onChange={event => setMirrorDraft({ ...mirrorDraft, accessToken: event.target.value })} onKeyDown={event => { if (event.key === 'Enter') { event.preventDefault(); void startMirror() } }} autoComplete="off" /></label>
          <p className="field-hint">{t('mirror.tokenHint')}</p>
          {mirrorError && <div className="server-management-test error" role="alert"><Wifi size={14} /><span>{mirrorError}</span></div>}
          <footer>
            <span className="dialog-spacer" />
            <button type="button" className="quiet-button" disabled={busy === 'mirror-start'} onClick={() => { setMirrorDraft(null); setMirrorError(null) }}>{t('ui.ServerManagement.ServerManagement.cancel_19766ed')}</button>
            <button type="button" className="primary-button" disabled={Boolean(busy) || !mirrorDraft.hubUrl.trim() || !mirrorDraft.accessToken.trim()} onClick={() => void startMirror()}>{busy === 'mirror-start' && <LoaderCircle className="spin" size={13} />} {t(busy === 'mirror-start' ? 'mirror.switching' : 'mirror.start')}</button>
          </footer>
        </div>
        : <div className="server-management-mirror">
          <small>{t('mirror.title')}</small>
          <button type="button" className="quiet-button" disabled={Boolean(busy)} onClick={() => setMirrorDraft({ hubUrl: '', accessToken: '' })}>{t('mirror.open')}</button>
        </div>}
    {draft && <div ref={editorRef} className="server-management-editor">
      <div className="server-management-editor-heading">
        <div><strong>{draft.profileId ? t("ui.ServerManagement.ServerManagement.edit_966e044", { "server": String(editedProfile?.name || 'server') }) : t("ui.ServerManagement.ServerManagement.add_server_1099b2a")}</strong><small>{t("ui.ServerManagement.ServerManagement.connection_credentials_stay_in_this_mac_s__d4f7858")}</small></div>
        <button type="button" className="icon-button" aria-label={t("ui.ServerManagement.ServerManagement.close_server_editor_0b6523b")} disabled={Boolean(busy)} onClick={() => setDraft(null)}><XIcon /></button>
      </div>
      {draft.profileId ? <>
        <label><span>{t(hubRemote ? 'ui.ServerManagement.ServerManagement.name_dcd1d52' : 'serverProfile.nameOnThisMac')}</span><input ref={nameInputRef} value={draft.name} onChange={event => updateDraft({ name: event.target.value })} placeholder={t("ui.ServerManagement.ServerManagement.production_home_mac_lab_b241246")} title={t(hubRemote ? 'serverProfile.hubNameHint' : 'serverProfile.localNameHint')} /></label>
        {!hubRemote && <>
          <label><span>Server URL</span><input value={draft.serverUrl} disabled={Boolean(busy)} onChange={event => updateDraft({ serverUrl: event.target.value })} placeholder={DEFAULT_SERVER_URL} autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false} /></label>
          <label><span>Access token</span><input type="password" value={draft.accessToken} disabled={Boolean(busy)} onChange={event => updateDraft({ accessToken: event.target.value })} placeholder={editedProfile?.hasAccessToken ? 'Leave blank to keep current token' : 'Optional access token'} autoComplete="off" /></label>
        </>}
        {hubRemote && <>
          <label><span>{t('sshTunnel.host')}</span><div className="input-with-icon"><Server size={14} /><input value={draft.sshHost} disabled={Boolean(busy)} onChange={event => updateDraft({ sshHost: event.target.value })} placeholder="osmo_9000 or user@host" autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false} /></div></label>
          <label><span>{t('sshTunnel.installDir')}</span><input value={draft.installDir} disabled={Boolean(busy)} onChange={event => updateDraft({ installDir: event.target.value })} placeholder={t('serverProfile.installDirUnchanged')} title={t('sshTunnel.installDirHint')} autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false} /></label>
          <p className="field-hint">{t('serverProfile.moveHint')}</p>
        </>}
        {editedProfile?.serverIdentity && editedProfile.lastConnectionError?.includes('Server identity changed') && <label className="checkbox-row server-identity-confirm"><input type="checkbox" checked={draft.resetServerIdentity} onChange={event => updateDraft({ resetServerIdentity: event.target.checked })} />{t("ui.ServerManagement.ServerManagement.i_confirm_this_url_may_establish_a_new_ser_9c3f4d1")}</label>}
      </> : <>
        <label><span>{t('sshTunnel.host')}</span><div className="input-with-icon"><Server size={14} /><input ref={nameInputRef} value={draft.sshHost} disabled={busy === 'deploy'} onChange={event => updateDraft({ sshHost: event.target.value })} onKeyDown={event => { if (event.key === 'Enter') { event.preventDefault(); void deploy() } }} placeholder="osmo_9000 or user@host" autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false} /></div></label>
        <p className="field-hint">{t('sshTunnel.hostHint')}</p>
        <label><span>{t('sshTunnel.password')}</span><input type="password" value={draft.password} disabled={busy === 'deploy'} onChange={event => updateDraft({ password: event.target.value })} autoComplete="off" /></label>
        <p className="field-hint">{t('sshTunnel.passwordHint')}</p>
        <label><span>{t('sshTunnel.installDir')}</span><input value={draft.installDir} disabled={busy === 'deploy'} onChange={event => updateDraft({ installDir: event.target.value })} title={t('sshTunnel.installDirHint')} autoCapitalize="none" autoCorrect="off" autoComplete="off" spellCheck={false} /></label>
        <label><span>{t('ui.ServerManagement.ServerManagement.name_dcd1d52')}</span><input value={draft.name} disabled={busy === 'deploy'} onChange={event => updateDraft({ name: event.target.value })} placeholder={draft.sshHost.trim() || t("ui.ServerManagement.ServerManagement.production_home_mac_lab_b241246")} title={t('serverProfile.hubNameHint')} /></label>
      </>}
      {deployProgress.length > 0 && <div className="server-setup-progress" role="log">
        {deployProgress.slice(-12).map((item, index, visible) => <div key={`${item.phase}-${deployProgress.length - visible.length + index}`} className={item.phase === 'complete' ? 'complete' : ''}>{item.phase === 'complete' || index < visible.length - 1 ? <Check size={13} /> : busy === 'deploy' ? <LoaderCircle className="spin" size={13} /> : <Clock3 size={13} />}<span>{item.message}</span></div>)}
      </div>}
      {editorError && <div className="server-management-test error" role="alert"><Wifi size={14} /><span>{editorError}</span></div>}
      <footer>
        <span className="dialog-spacer" />
        <button type="button" className="quiet-button" disabled={Boolean(busy) && busy !== 'deploy'} onClick={() => { if (busy === 'deploy') void window.agentsDock.remoteServers.cancel(); else setDraft(null) }}>{t("ui.ServerManagement.ServerManagement.cancel_19766ed")}</button>
        {draft.profileId
          ? <button type="button" className="primary-button" disabled={Boolean(busy) || (hubRemote && !draft.sshHost.trim())} onClick={() => void save()}>{(busy === 'save' || busy === 'deploy') && <LoaderCircle className="spin" size={13} />} {t(busy === 'deploy' ? 'sshTunnel.deploying' : "ui.ServerManagement.ServerManagement.save_1509f56")}</button>
          : <button type="button" className="primary-button" disabled={Boolean(busy) || !draft.sshHost.trim()} onClick={() => void deploy()}>{busy === 'deploy' ? <><LoaderCircle className="spin" size={13} />{' '}{t('sshTunnel.deploying')}</> : t("ui.ServerManagement.ServerManagement.add_switch_90143f7")}</button>}
      </footer>
    </div>}
  </section>
}

function XIcon() {
  useLocale()
  return <span aria-hidden="true">×</span>
}

function connectionLabel(profile: PublicServerProfile): string {
  if (profile.lastConnectionError && /\b(?:401|403|unauthori[sz]ed|forbidden|authentication|access token|bad token|invalid token)\b/i.test(profile.lastConnectionError)) {
    return t("ui.ServerManagement.connectionLabel.authentication_required_097678f", { "detail": String(profile.lastConnectionError) })
  }
  const label = profile.connectionState.charAt(0).toUpperCase() + profile.connectionState.slice(1)
  return profile.lastConnectionError ? `${label}: ${profile.lastConnectionError}` : label
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}
