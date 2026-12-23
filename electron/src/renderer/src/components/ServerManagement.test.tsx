import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { PublicServerProfile, ServerSetupProgress, ServerUpdateAllProgress } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { trackEvent } from '../lib/analytics'
import { ServerManagement, serverOrderAfterDrag, useMovedCliFailures } from './ServerManagement'

vi.mock('../lib/analytics', () => ({ trackEvent: vi.fn() }))

const alpha: PublicServerProfile = {
  id: 'alpha',
  name: 'Alpha',
  serverUrl: 'https://alpha.example:7850',
  serverIdentity: 'server-alpha',
  hasAccessToken: true,
  serverSetupComplete: true,
  connectionState: 'online',
  cachedUnreadCount: 0
}

const beta: PublicServerProfile = {
  id: 'beta',
  name: 'Beta',
  serverUrl: 'https://beta.example:7850',
  serverIdentity: 'server-beta',
  hasAccessToken: true,
  serverSetupComplete: true,
  connectionState: 'cached',
  cachedUnreadCount: 2
}

const gamma: PublicServerProfile = {
  ...beta,
  id: 'gamma',
  name: 'Gamma',
  serverUrl: 'https://gamma.example:7850',
  serverIdentity: 'server-gamma'
}

// The local hub and two remotes it registered; remotes are proxied through the hub URL.
const hub: PublicServerProfile = {
  id: 'hub',
  name: 'This Mac',
  serverUrl: 'http://127.0.0.1:7850',
  serverIdentity: 'server-hub',
  hasAccessToken: true,
  serverSetupComplete: true,
  connectionState: 'online',
  cachedUnreadCount: 0
}

const osmo: PublicServerProfile = {
  id: 'osmo',
  name: 'OSMO',
  serverUrl: 'http://127.0.0.1:7850/api/remote/abc123def456',
  sshHost: 'osmo_9000',
  serverIdentity: 'server-osmo',
  hasAccessToken: true,
  serverSetupComplete: true,
  connectionState: 'cached',
  cachedUnreadCount: 0
}

const gb300: PublicServerProfile = {
  ...osmo,
  id: 'gb300',
  name: 'GB300',
  serverUrl: 'http://127.0.0.1:7850/api/remote/fedcba654321',
  sshHost: 'nv_gb300',
  serverIdentity: 'server-gb300'
}

describe('ServerManagement', () => {
  const list = vi.fn()
  const update = vi.fn()
  const remove = vi.fn()
  const reorder = vi.fn()
  const remoteDeploy = vi.fn()
  const remoteCancel = vi.fn()
  const remoteRemove = vi.fn()
  const remoteMove = vi.fn()
  const remoteRedeploy = vi.fn()
  const remoteUpdateAll = vi.fn()
  const remoteFollowRunningJob = vi.fn()
  const remoteSetHidden = vi.fn()
  const remoteRename = vi.fn()
  const remoteGetDelegatedHub = vi.fn()
  const remoteSetDelegatedHub = vi.fn()
  const remoteClearDelegatedHub = vi.fn()
  const remoteSyncDelegatedHubAuth = vi.fn()
  const progressListeners = new Set<(value: ServerUpdateAllProgress) => void>()
  const runningJobListeners = new Set<(value: ServerSetupProgress) => void>()
  const pairingUrl = vi.fn()
  const copyToken = vi.fn()
  const startLocalServer = vi.fn()
  const restartLocalServer = vi.fn()
  const startMirror = vi.fn()
  const stopMirror = vi.fn()
  const switchServer = vi.fn()

  beforeEach(() => {
    vi.mocked(trackEvent).mockClear()
    useMovedCliFailures.setState({}, true)
    list.mockReset().mockResolvedValue([alpha, beta])
    update.mockReset().mockResolvedValue(alpha)
    remove.mockReset().mockResolvedValue(true)
    reorder.mockReset().mockResolvedValue([beta, alpha])
    remoteDeploy.mockReset().mockResolvedValue({ profile: gb300 })
    remoteCancel.mockReset().mockResolvedValue(undefined)
    remoteRemove.mockReset().mockResolvedValue(undefined)
    remoteMove.mockReset().mockResolvedValue([])
    remoteRedeploy.mockReset()
    remoteUpdateAll.mockReset()
    // The hub runs no job unless a test says so.
    remoteFollowRunningJob.mockReset().mockResolvedValue(null)
    remoteSetHidden.mockReset().mockResolvedValue(undefined)
    remoteRename.mockReset().mockResolvedValue(undefined)
    remoteGetDelegatedHub.mockReset().mockResolvedValue(null)
    remoteSetDelegatedHub.mockReset()
    remoteClearDelegatedHub.mockReset()
    remoteSyncDelegatedHubAuth.mockReset()
    progressListeners.clear()
    runningJobListeners.clear()
    pairingUrl.mockReset().mockResolvedValue('http://nvmac.tail46daa8.ts.net:7850')
    copyToken.mockReset().mockResolvedValue(true)
    startLocalServer.mockReset().mockResolvedValue(undefined)
    restartLocalServer.mockReset()
    startMirror.mockReset().mockResolvedValue(undefined)
    stopMirror.mockReset().mockResolvedValue(undefined)
    switchServer.mockReset().mockImplementation(async (profileId: string) => {
      useAppStore.setState(state => ({ activeProfileId: profileId, profileGeneration: state.profileGeneration + 1 }))
      return true
    })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        servers: { list, update, remove, reorder },
        remoteServers: { deploy: remoteDeploy, cancel: remoteCancel, remove: remoteRemove, move: remoteMove, redeploy: remoteRedeploy, updateAll: remoteUpdateAll, followRunningJob: remoteFollowRunningJob, setHidden: remoteSetHidden, rename: remoteRename, getDelegatedHub: remoteGetDelegatedHub, setDelegatedHub: remoteSetDelegatedHub, clearDelegatedHub: remoteClearDelegatedHub, syncDelegatedHubAuth: remoteSyncDelegatedHubAuth },
        hub: { pairingUrl, copyToken, startLocalServer, restartLocalServer, startMirror, stopMirror },
        events: { on: (name: string, listener: (value: never) => void) => {
          const listeners: Set<(value: never) => void> | null = name === 'remote-servers:update-all-progress' ? progressListeners
            : name === 'remote-servers:running-job-progress' ? runningJobListeners : null
          if (!listeners) return () => undefined
          listeners.add(listener)
          return () => listeners.delete(listener)
        } }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      profiles: [alpha],
      mirrorHubUrl: null,
      activeProfileId: alpha.id,
      profileGeneration: 1,
      switchingProfileId: null,
      switchServer
    })
  })

  afterEach(() => {
    cleanup()
    vi.restoreAllMocks()
  })

  it('deploys a remote through the local hub, refreshes the list and switches to it', async () => {
    list.mockResolvedValue([hub, osmo, gb300])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement addRequest={1} />)

    await user.type(screen.getByLabelText('SSH host'), 'nv_gb300')
    await user.click(screen.getByRole('button', { name: 'Add & switch' }))

    await waitFor(() => expect(switchServer).toHaveBeenCalledWith('gb300'))
    expect(remoteDeploy).toHaveBeenCalledWith({ sshHost: 'nv_gb300', installDir: '~/.agentsdock-server', name: undefined })
    expect(useAppStore.getState().profiles.map(profile => profile.id)).toEqual(['hub', 'osmo', 'gb300'])
    expect(trackEvent).toHaveBeenCalledWith('server_added', { success: true })
    expect(screen.queryByRole('button', { name: 'Add & switch' })).not.toBeInTheDocument()
  })

  it('sends the typed password with the deploy so the hub can install its SSH key', async () => {
    list.mockResolvedValue([hub, osmo, gb300])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement addRequest={1} />)

    await user.type(screen.getByLabelText('SSH host'), 'dev@build-host')
    await user.type(screen.getByLabelText('Password (optional)'), 'hunter2')
    await user.click(screen.getByRole('button', { name: 'Add & switch' }))

    await waitFor(() => expect(remoteDeploy).toHaveBeenCalledWith({ sshHost: 'dev@build-host', installDir: '~/.agentsdock-server', name: undefined, password: 'hunter2' }))
  })

  it('does not move a just-added remote when Save follows a failed switch', async () => {
    list.mockResolvedValue([hub, gb300])
    useAppStore.setState({ profiles: [hub], activeProfileId: hub.id })
    switchServer.mockResolvedValueOnce(false)
    const user = userEvent.setup()
    render(<ServerManagement addRequest={1} />)

    await user.type(screen.getByLabelText('SSH host'), 'nv_gb300')
    await user.click(screen.getByRole('button', { name: 'Add & switch' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('could not switch to it')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(screen.queryByRole('button', { name: 'Save' })).toBeNull())
    expect(remoteMove).not.toHaveBeenCalled()
  })

  it('cancels an in-flight deployment through the hub', async () => {
    let rejectDeploy!: (error: Error) => void
    remoteDeploy.mockImplementation(() => new Promise<PublicServerProfile>((_resolve, reject) => { rejectDeploy = reject }))
    remoteCancel.mockImplementation(async () => rejectDeploy(new Error('Deployment cancelled.')))
    useAppStore.setState({ profiles: [hub], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement addRequest={1} />)

    await user.type(screen.getByLabelText('SSH host'), 'nv_gb300')
    await user.click(screen.getByRole('button', { name: 'Add & switch' }))
    await user.click(screen.getByRole('button', { name: 'Cancel' }))

    await waitFor(() => expect(remoteCancel).toHaveBeenCalledOnce())
    expect(await screen.findByRole('alert')).toHaveTextContent('Deployment cancelled.')
    expect(trackEvent).toHaveBeenCalledWith('server_added', { success: false })
    expect(switchServer).not.toHaveBeenCalled()
  })

  it('forwards SSH for a remote under its server name and turns it off again', async () => {
    list.mockResolvedValue([hub, osmo])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    const view = render(<ServerManagement />)

    expect(screen.queryByRole('button', { name: /Forward SSH as This Mac/ })).toBeNull() // a direct server has no SSH host
    await user.click(screen.getByRole('button', { name: 'Forward SSH as OSMO' }))
    await waitFor(() => expect(update).toHaveBeenCalledWith('osmo', { sshForward: true }))

    useAppStore.setState({ profiles: [hub, { ...osmo, sshForward: true }] })
    view.rerender(<ServerManagement />)
    const on = screen.getByRole('button', { name: 'Stop forwarding SSH as OSMO' })
    expect(on).toHaveAttribute('aria-pressed', 'true')
    await user.click(on)
    await waitFor(() => expect(update).toHaveBeenCalledWith('osmo', { sshForward: false }))
  })

  it('hides a hub remote from the server switcher and shows it again, keeping its row here', async () => {
    list.mockResolvedValue([hub, { ...osmo, hidden: true }])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    const view = render(<ServerManagement />)

    expect(screen.getAllByRole('button', { name: /server switcher/ })).toHaveLength(1) // the hub row has none
    await user.click(screen.getByRole('button', { name: 'Hide OSMO from the server switcher' }))
    await waitFor(() => expect(remoteSetHidden).toHaveBeenCalledWith('osmo', true))
    await waitFor(() => expect(screen.getByText('Hidden')).toBeInTheDocument())

    remoteSetHidden.mockRejectedValueOnce(new Error('This hub cannot hide servers yet: restart it on a newer AgentsServer.'))
    await user.click(screen.getByRole('button', { name: 'Show OSMO in the server switcher' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('This hub cannot hide servers yet')
    expect(remoteSetHidden).toHaveBeenLastCalledWith('osmo', false)
    view.unmount()
  })

  it('removes a hub-managed remote through the hub and refreshes the list', async () => {
    list.mockResolvedValue([hub])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Remove OSMO' }))
    expect(remoteRemove).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: 'Remove OSMO' }))

    await waitFor(() => expect(remoteRemove).toHaveBeenCalledWith('osmo'))
    expect(remove).not.toHaveBeenCalled()
    await waitFor(() => expect(useAppStore.getState().profiles.map(profile => profile.id)).toEqual(['hub']))
  })

  it('redeploys a remote while another server is active, asking first when its chats are running', async () => {
    remoteRedeploy.mockImplementation(async (_profileId: string, force: boolean) => force ? { redeployed: true, running: 0 } : { redeployed: false, running: 2 })
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: gb300.id })
    const user = userEvent.setup()
    render(<ServerManagement />)
    expect(screen.queryByRole('button', { name: 'Redeploy This Mac' })).toBeNull()

    // A double click on the icon only checks twice; confirming is a separate button.
    await user.dblClick(screen.getByRole('button', { name: 'Redeploy OSMO' }))
    expect(await screen.findByText('2 running chats and their background work will stop.')).toBeInTheDocument()
    expect(remoteRedeploy.mock.calls.every(([, force]) => force === false)).toBe(true)
    await user.click(screen.getByRole('button', { name: 'Redeploy anyway' }))

    await waitFor(() => expect(remoteRedeploy).toHaveBeenLastCalledWith('osmo', true))
    expect(await screen.findByText('Redeployed.')).toBeInTheDocument()
  })

  it("keeps what a deploy's CLI step could not do on the server's row", async () => {
    const failures = ['Codex: The codex installer exited with 22.', 'Cursor: The cursor installer exited with 22.']
    remoteRedeploy.mockResolvedValue({ redeployed: true, running: 0, cliFailures: failures })
    remoteDeploy.mockResolvedValue({ profile: gb300, cliFailures: failures.slice(1) })
    list.mockResolvedValue([hub, osmo, gb300])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement addRequest={1} />)

    await user.click(screen.getByRole('button', { name: 'Redeploy OSMO' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(`Redeployed. ${failures.join('; ')}`)

    // Add server: the form stays open with it instead of switching, which would remount this list. The new server is listed.
    await user.type(screen.getByLabelText('SSH host'), 'nv_gb300')
    await user.click(screen.getByRole('button', { name: 'Add & switch' }))
    await waitFor(() => expect(screen.getAllByRole('alert').map(note => note.textContent)).toContain(`Deployed, and not switched to yet. ${failures[1]}`))
    expect(switchServer).not.toHaveBeenCalled()
    expect(screen.getByRole('button', { name: 'Use GB300' })).toBeInTheDocument()
  })

  it('restarts the local server from its row, asking first when its chats are running', async () => {
    let finish: () => void = () => {}
    restartLocalServer.mockImplementation(async (force: boolean) => force
      ? new Promise(resolve => { finish = () => resolve({ restarted: true, running: 0 }) })
      : { restarted: false, running: 2 })
    let finishRedeploy: () => void = () => {}
    remoteRedeploy.mockImplementation(() => new Promise(resolve => { finishRedeploy = () => resolve({ redeployed: true, running: 0 }) }))
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: osmo.id })
    const user = userEvent.setup()
    const { rerender } = render(<ServerManagement />)
    expect(screen.queryByRole('button', { name: 'Restart OSMO' })).toBeNull()

    await user.click(screen.getByRole('button', { name: 'Restart This Mac' }))
    expect(await screen.findByText('2 running chats and their background work will stop.')).toBeInTheDocument()
    expect(restartLocalServer).toHaveBeenCalledExactlyOnceWith(false)
    // A remote's redeploy is a hub job the restart would end.
    await user.click(screen.getByRole('button', { name: 'Redeploy OSMO' }))
    expect(screen.getByRole('button', { name: 'Restart anyway' })).toBeDisabled()
    act(() => finishRedeploy())
    expect(await screen.findByText('Redeployed.')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Restart anyway' }))
    await waitFor(() => expect(restartLocalServer).toHaveBeenLastCalledWith(true))

    // The restart ends hub jobs, and the hub reads offline while it is down: nothing else starts, and no Start appears.
    expect(screen.getByRole('button', { name: 'Redeploy OSMO' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeDisabled()
    act(() => useAppStore.setState({ profiles: [{ ...hub, connectionState: 'retrying' as const }, osmo] }))
    rerender(<ServerManagement />)
    expect(screen.queryByRole('button', { name: 'Start This Mac' })).toBeNull()
    expect(screen.getByRole('button', { name: 'Restart This Mac' })).toBeDisabled()

    act(() => finish())
    expect(await screen.findByText('Restarted.')).toBeInTheDocument()
  })

  it('redeploys multiple remote servers in parallel and routes progress by profileId', async () => {
    const resolvers: Record<string, () => void> = {}
    const redeployProgressListeners: Array<(value: ServerSetupProgress) => void> = []
    const origOn = window.agentsDock.events!.on
    window.agentsDock.events!.on = ((name: string, listener: (value: never) => void) => {
      if (name === 'remote-servers:redeploy-progress') {
        redeployProgressListeners.push(listener as unknown as (value: ServerSetupProgress) => void)
        return () => {
          const idx = redeployProgressListeners.indexOf(listener as unknown as (value: ServerSetupProgress) => void)
          if (idx >= 0) redeployProgressListeners.splice(idx, 1)
        }
      }
      return origOn(name as never, listener)
    }) as typeof origOn
    remoteRedeploy.mockImplementation(
      (profileId: string) => new Promise(resolve => {
        resolvers[profileId] = () => resolve({ redeployed: true, running: 0 })
      })
    )
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Redeploy OSMO' }))
    // Second remote stays enabled while OSMO redeploys, while Update & redeploy all stays blocked.
    expect(screen.getByRole('button', { name: 'Redeploy GB300' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeDisabled()

    await user.click(screen.getByRole('button', { name: 'Redeploy GB300' }))
    expect(remoteRedeploy).toHaveBeenCalledWith(osmo.id, false)
    expect(remoteRedeploy).toHaveBeenCalledWith(gb300.id, false)

    act(() => {
      redeployProgressListeners.forEach(l => l({ phase: 'install', message: 'Installing on OSMO', profileId: osmo.id }))
      redeployProgressListeners.forEach(l => l({ phase: 'download', message: 'Uploading to GB300', profileId: gb300.id }))
    })
    expect(screen.getByText('Installing on OSMO')).toBeInTheDocument()
    expect(screen.getByText('Uploading to GB300')).toBeInTheDocument()

    act(() => resolvers[osmo.id]())
    expect(await screen.findByText('Redeployed.')).toBeInTheDocument()
    // GB300 is still showing its own progress until resolved.
    expect(screen.getByText('Uploading to GB300')).toBeInTheDocument()
    act(() => resolvers[gb300.id]())
    await waitFor(() => expect(screen.getAllByText('Redeployed.')).toHaveLength(2))
  })

  it('updates and redeploys all servers after confirming their running chats, showing each server\'s step', async () => {
    let finish: () => void = () => {}
    const emit = (value: ServerUpdateAllProgress) => act(() => progressListeners.forEach(listener => listener(value)))
    remoteUpdateAll.mockImplementation(async (force: boolean) => force
      ? new Promise(resolve => { finish = () => resolve([]) })
      : [{ name: 'This Mac', running: 2 }, { name: 'OSMO', running: null }, { name: 'GB300', running: 0 }])
    remoteRedeploy.mockResolvedValue({ redeployed: false, running: 1 })
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: osmo.id })
    const user = userEvent.setup()
    const { unmount } = render(<ServerManagement />)
    await user.click(screen.getByRole('button', { name: 'Redeploy GB300' }))
    expect(await screen.findByRole('button', { name: 'Redeploy anyway' })).toBeInTheDocument()

    // A row's earlier confirmation goes, so it cannot start a redeploy during the run.
    await user.click(screen.getByRole('button', { name: 'Update & redeploy all' }))
    expect(screen.queryByRole('button', { name: 'Redeploy anyway' })).toBeNull()
    // GB300 has no running chat, but background work the redeploy would stop.
    // The question names what happens first.
    expect(await screen.findByText("Running chats and background work will stop on: This Mac (2), OSMO (couldn't check), GB300 (background work). The hub restarts first, then the remote servers are redeployed.")).toBeInTheDocument()
    expect(remoteUpdateAll).toHaveBeenCalledExactlyOnceWith(false)
    await user.click(screen.getByRole('button', { name: 'Update anyway' }))
    await waitFor(() => expect(remoteUpdateAll).toHaveBeenLastCalledWith(true))
    expect(screen.queryByText(/will stop on/)).toBeNull()

    emit({ profileId: 'hub', step: 'restart' })
    expect(screen.getByText('Restarting…')).toBeInTheDocument()
    // Nothing else may start a redeploy or CLI update meanwhile.
    expect(screen.getByRole('button', { name: 'Redeploy GB300' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Update a CLI on OSMO' })).toBeDisabled()
    emit({ profileId: 'hub', step: 'codex' })
    emit({ profileId: 'osmo', step: 'redeploy', message: 'Uploading AgentsServer source to osmo_9000…' })
    emit({ profileId: 'gb300', step: 'done', failed: true, message: 'ssh: connect to host nv_gb300: Connection refused' })
    expect(screen.getByText('Updating Codex…')).toBeInTheDocument()
    expect(screen.getByText('Uploading AgentsServer source to osmo_9000…')).toBeInTheDocument()
    expect(screen.getByRole('alert')).toHaveTextContent('ssh: connect to host nv_gb300: Connection refused')

    emit({ profileId: 'hub', step: 'done', failed: false, message: '2.1.300 (Claude Code) · codex-cli 0.161.0' })
    // The call's result can arrive before the last rows' notes, which were sent before it: a row still on its
    // step keeps the actions disabled until its note arrives.
    await act(async () => finish())
    expect(screen.getByText('Uploading AgentsServer source to osmo_9000…')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeDisabled()
    emit({ profileId: 'osmo', step: 'done', failed: false, message: '2.1.300 (Claude Code) · codex-cli 0.161.0' })
    expect(screen.getAllByText('2.1.300 (Claude Code) · codex-cli 0.161.0')).toHaveLength(2)
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeEnabled()
    // The listener goes with the list.
    expect(progressListeners.size).toBe(1)
    unmount()
    expect(progressListeners.size).toBe(0)
  })

  it('ends the rows\' steps when Update & redeploy all fails as a whole', async () => {
    let fail: (error: Error) => void = () => {}
    remoteUpdateAll.mockImplementation(() => new Promise((_resolve, reject) => { fail = reject }))
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: osmo.id })
    const user = userEvent.setup()
    render(<ServerManagement />)
    await user.click(screen.getByRole('button', { name: 'Update & redeploy all' }))
    act(() => progressListeners.forEach(listener => listener({ profileId: 'osmo', step: 'redeploy', message: 'Uploading AgentsServer source to osmo_9000…' })))
    expect(screen.getByText('Uploading AgentsServer source to osmo_9000…')).toBeInTheDocument()

    // The hub stopped answering: a row left on its step would keep every action disabled.
    await act(async () => fail(new Error('The hub did not come back within 2 minutes of its restart.')))
    expect(screen.getByRole('alert')).toHaveTextContent('The hub did not come back within 2 minutes of its restart.')
    expect(screen.queryByText('Uploading AgentsServer source to osmo_9000…')).toBeNull()
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Redeploy OSMO' })).toBeEnabled()
    // And a line that arrives after the failure does not put a row back on a step.
    expect(progressListeners.size).toBe(0)
  })

  it('shows a deployment or update the hub already runs when the list opens, and keeps Update & redeploy all busy', async () => {
    let finish: (result: { failures: string | null }) => void = () => {}
    remoteFollowRunningJob.mockImplementation(() => new Promise(resolve => { finish = resolve }))
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: osmo.id })
    const { unmount } = render(<ServerManagement />)
    expect(remoteFollowRunningJob).toHaveBeenCalledOnce()
    // The hub is asked; until it reports a job the list is as usual.
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeEnabled()

    // Started on a phone: its lines arrive although nothing was pressed here.
    act(() => runningJobListeners.forEach(listener => listener({ phase: 'install', message: 'OSMO: Uploading AgentsServer source to osmo_9000…' })))
    act(() => runningJobListeners.forEach(listener => listener({ phase: 'install', message: 'GB300: Waiting for running work before redeploy' })))
    expect(screen.getByText('A deployment or update is running on the hub: GB300: Waiting for running work before redeploy')).toBeInTheDocument()
    expect(screen.queryByText(/Uploading AgentsServer source/)).toBeNull()
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Redeploy GB300' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Add server' })).toBeDisabled()
    // An update that redeploys remotes at once names each line's server: the line shows on that row, beside
    // the other servers' lines, and a server that has ended shows its result while the others go on.
    act(() => runningJobListeners.forEach(listener => listener({ phase: 'install', message: 'Installing AgentsServer on osmo_9000…', profileId: 'osmo' })))
    act(() => runningJobListeners.forEach(listener => listener({ phase: 'install', message: 'Updating Codex…', profileId: 'gb300' })))
    expect(screen.getByText('Installing AgentsServer on osmo_9000…')).toBeInTheDocument()
    expect(screen.getByText('Updating Codex…')).toBeInTheDocument()
    act(() => runningJobListeners.forEach(listener => listener({ phase: 'complete', message: 'ssh: connect to host nv_gb300: Connection refused', profileId: 'gb300', finished: { failed: true } })))
    expect(screen.getByRole('alert')).toHaveTextContent('ssh: connect to host nv_gb300: Connection refused')
    expect(screen.getByText('Installing AgentsServer on osmo_9000…')).toBeInTheDocument()

    // What the job could not do stays, on its row too; a row still on a step loses it, and the actions are
    // usable again. A row's result that arrives after the call's result still shows.
    await act(async () => finish({ failures: 'GB300: ssh: connect to host nv_gb300: Connection refused' }))
    expect(screen.getAllByRole('alert').map(alert => alert.textContent)).toEqual(['GB300: ssh: connect to host nv_gb300: Connection refused', 'ssh: connect to host nv_gb300: Connection refused'])
    expect(screen.queryByText('Installing AgentsServer on osmo_9000…')).toBeNull()
    act(() => runningJobListeners.forEach(listener => listener({ phase: 'complete', message: 'Codex 9.9', profileId: 'osmo', finished: { failed: false } })))
    expect(screen.getByText('Codex 9.9')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Update & redeploy all' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Redeploy GB300' })).toBeEnabled()
    // The listener goes with the list.
    expect(runningJobListeners.size).toBe(1)
    unmount()
    expect(runningJobListeners.size).toBe(0)
  })

  it('asks before redeploying a remote that has background work but no running chat, and redeploys once confirmed', async () => {
    remoteRedeploy.mockImplementation(async (_profileId: string, force: boolean) => force ? { redeployed: true, running: 0 } : { redeployed: false, running: 0 })
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Redeploy OSMO' }))
    expect(await screen.findByText('No chat is running, but background work on this server will stop.')).toBeInTheDocument()
    expect(remoteRedeploy).toHaveBeenCalledExactlyOnceWith('osmo', false)
    await user.click(screen.getByRole('button', { name: 'Redeploy anyway' }))
    await waitFor(() => expect(remoteRedeploy).toHaveBeenLastCalledWith('osmo', true))
    expect(await screen.findByText('Redeployed.')).toBeInTheDocument()
  })

  it('asks before redeploying a remote whose running chats could not be checked', async () => {
    remoteRedeploy.mockResolvedValue({ redeployed: false, running: null })
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Redeploy OSMO' }))
    expect(await screen.findByText("Couldn't check this server for running chats.")).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Cancel' }))
    expect(screen.queryByText("Couldn't check this server for running chats.")).toBeNull()
    expect(remoteRedeploy).toHaveBeenCalledOnce()
  })

  it('shows remotes by SSH host, never offers to delete the hub, and adds remotes from any server', () => {
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: hub.id })
    render(<ServerManagement />)

    expect(screen.getByText('osmo_9000')).toBeInTheDocument()
    expect(screen.getByText('nv_gb300')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /Remove This Mac|Cannot remove active server This Mac/ })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Add server' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Remove OSMO' })).toBeEnabled()

    act(() => useAppStore.setState({ activeProfileId: osmo.id }))

    expect(screen.getByRole('button', { name: 'Add server' })).toBeEnabled()
    // Removing goes through the hub from any server; the active remote after switching to the hub.
    expect(screen.getByRole('button', { name: 'Remove GB300' })).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Remove OSMO' })).toHaveAttribute('title', 'Switch to This Mac and remove this server')
    expect(screen.queryByRole('button', { name: /Remove This Mac|Cannot remove active server This Mac/ })).not.toBeInTheDocument()
  })

  it('cannot add a remote without the local server that keeps its connection', () => {
    useAppStore.setState({ profiles: [osmo], activeProfileId: osmo.id })
    render(<ServerManagement />)

    expect(screen.queryByRole('button', { name: 'Update & redeploy all' })).toBeNull()
    expect(screen.getByRole('button', { name: 'Add server' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Add server' })).toHaveAttribute('title', 'Remote servers are added through the local server; add it first.')
  })

  it('removes the active remote after switching to the hub', async () => {
    list.mockResolvedValue([hub])
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: osmo.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Remove OSMO' }))
    await user.click(screen.getByRole('button', { name: 'Remove OSMO' }))

    await waitFor(() => expect(remoteRemove).toHaveBeenCalledWith('osmo'))
    expect(switchServer).toHaveBeenCalledWith('hub')
    expect(switchServer.mock.invocationCallOrder[0]).toBeLessThan(remoteRemove.mock.invocationCallOrder[0])
  })

  it('shows the phone pairing address and copies the hub token from the main process', async () => {
    useAppStore.setState({ profiles: [hub], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    expect(screen.getByText('Pair a phone')).toBeInTheDocument()
    expect(await screen.findByText('http://nvmac.tail46daa8.ts.net:7850')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Copy token' }))

    await waitFor(() => expect(copyToken).toHaveBeenCalledOnce())
    expect(await screen.findByRole('button', { name: 'Copied' })).toBeInTheDocument()
  })

  it('offers Start only while the local server is down and Restart only while it is up, and shows why a start failed', async () => {
    const down = { ...hub, connectionState: 'offline' as const, lastConnectionError: 'fetch failed' }
    useAppStore.setState({ profiles: [down, osmo], activeProfileId: hub.id })
    startLocalServer.mockRejectedValueOnce(new Error('No AgentsServer LaunchAgent in /Users/me/Library/LaunchAgents'))
    const user = userEvent.setup()
    const { rerender } = render(<ServerManagement />)

    expect(screen.queryByRole('button', { name: 'Start OSMO' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Restart This Mac' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Start This Mac' }))
    expect(await screen.findByText('No AgentsServer LaunchAgent in /Users/me/Library/LaunchAgents')).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: 'Start This Mac' }))
    await waitFor(() => expect(startLocalServer).toHaveBeenCalledTimes(2))
    expect(await screen.findByText('fetch failed')).toBeInTheDocument()

    act(() => useAppStore.setState({ profiles: [hub, osmo] }))
    rerender(<ServerManagement />)
    expect(screen.queryByRole('button', { name: 'Start This Mac' })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Restart This Mac' })).toBeInTheDocument()
  })

  it('mirrors another Mac with its address and token, keeping the form after a refusal', async () => {
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    startMirror.mockRejectedValueOnce(new Error("Error invoking remote method 'hub:start-mirror': Error: That address is this Mac's own server."))
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Mirror another Mac…' }))
    expect(screen.getByRole('button', { name: 'Mirror and restart' })).toBeDisabled()
    await user.type(screen.getByLabelText('Hub address'), ' http://mac-a.tailnet.ts.net:7850 ')
    await user.type(screen.getByLabelText('Access token'), 'mac-a-token')
    await user.click(screen.getByRole('button', { name: 'Mirror and restart' }))

    expect(await screen.findByRole('alert')).toHaveTextContent("That address is this Mac's own server.")
    expect(startMirror).toHaveBeenLastCalledWith({ hubUrl: 'http://mac-a.tailnet.ts.net:7850', accessToken: 'mac-a-token' })
    await user.click(screen.getByRole('button', { name: 'Mirror and restart' }))
    // AgentsDock quits before the call returns; the form waits for it.
    expect(await screen.findByRole('button', { name: "Switching to that Mac's hub…" })).toBeDisabled()
    expect(startMirror).toHaveBeenCalledTimes(2)
  })

  it('in mirror mode treats the other Mac\'s hub as the local server, never starts it, and stops mirroring', async () => {
    const mirrored = 'http://mac-a.tailnet.ts.net:7850'
    const macA = { ...hub, name: 'local', serverUrl: mirrored, connectionState: 'offline' as const, lastConnectionError: 'fetch failed' }
    const macARemote = { ...osmo, serverUrl: `${mirrored}/api/remote/abc123def456` }
    useAppStore.setState({ profiles: [macARemote, macA], mirrorHubUrl: mirrored, activeProfileId: macA.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    // The hub row comes first and cannot be removed; the remote is the hub's, so it can be redeployed.
    expect(screen.getAllByRole('button', { name: /^Use / }).map(button => button.getAttribute('aria-label'))).toEqual(['Use OSMO'])
    expect(screen.queryByRole('button', { name: /Remove local/ })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Redeploy OSMO' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Add server' })).toBeEnabled()
    // This Mac cannot start the other Mac's server.
    expect(screen.queryByRole('button', { name: 'Start local' })).not.toBeInTheDocument()
    expect(screen.getByText("Mirroring mac-a.tailnet.ts.net:7850: chats, terminals and paths here are that Mac's.")).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Stop mirroring and restart' }))

    await waitFor(() => expect(stopMirror).toHaveBeenCalledOnce())
    expect(screen.getByRole('button', { name: 'Restarting AgentsDock…' })).toBeDisabled()
  })

  it('reveals and focuses the editor when Add server is clicked directly', async () => {
    const scrollIntoView = vi.fn()
    Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', {
      configurable: true,
      value: scrollIntoView
    })
    useAppStore.setState({ profiles: [hub], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Add server' }))

    expect(screen.getByLabelText('SSH host')).toHaveFocus()
    expect(scrollIntoView).toHaveBeenCalledWith({ block: 'nearest' })
  })

  it('protects the active profile and requires confirmation before removing another profile', async () => {
    // Another host's /api/remote/ path is a plain saved server, not one of this hub's remotes.
    useAppStore.setState({ profiles: [alpha, hub, { ...beta, serverUrl: 'https://beta.example:7850/api/remote/b1' }] })
    list.mockResolvedValue([alpha])
    const user = userEvent.setup()
    render(<ServerManagement />)

    expect(screen.getByRole('button', { name: 'Cannot remove active server Alpha' })).toBeDisabled()
    await user.click(screen.getByRole('button', { name: 'Remove Beta' }))
    expect(remove).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: 'Remove Beta' }))

    await waitFor(() => expect(remove).toHaveBeenCalledWith('beta'))
    expect(remoteRemove).not.toHaveBeenCalled()
    expect(useAppStore.getState().activeProfileId).toBe('alpha')
    expect(useAppStore.getState().profiles.map(profile => profile.id)).toEqual(['alpha'])
  })

  it('gives every server activation action a target-specific accessible name', () => {
    useAppStore.setState({ profiles: [alpha, beta, gamma] })

    render(<ServerManagement />)

    expect(screen.getByRole('button', { name: 'Use Beta' })).toHaveTextContent('Use')
    expect(screen.getByRole('button', { name: 'Use Gamma' })).toHaveTextContent('Use')
    expect(screen.queryByRole('button', { name: 'Use Alpha' })).not.toBeInTheDocument()
  })

  it('shows switching progress and closes Settings after the requested server is active', async () => {
    let finishSwitch!: () => void
    switchServer.mockImplementationOnce(() => new Promise<boolean>(resolve => {
      finishSwitch = () => {
        useAppStore.setState(state => ({ activeProfileId: beta.id, profileGeneration: state.profileGeneration + 1 }))
        resolve(true)
      }
    }))
    useAppStore.setState(state => ({
      profiles: [alpha, beta],
      modals: { ...state.modals, settings: true }
    }))
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Use Beta' }))
    expect(screen.getByRole('button', { name: 'Switching to Beta' })).toHaveTextContent('Switching…')
    expect(useAppStore.getState().modals.settings).toBe(true)

    finishSwitch()
    await waitFor(() => expect(useAppStore.getState().modals.settings).toBe(false))
    expect(useAppStore.getState().activeProfileId).toBe(beta.id)
  })

  it('keeps Settings open and explains a failed server activation inline', async () => {
    switchServer.mockRejectedValueOnce(new Error('Server did not answer'))
    useAppStore.setState(state => ({
      profiles: [alpha, beta],
      modals: { ...state.modals, settings: true }
    }))
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Use Beta' }))

    expect(await screen.findByText('Server did not answer')).toHaveClass('server-management-error')
    expect(useAppStore.getState().modals.settings).toBe(true)
    expect(screen.getByRole('button', { name: 'Use Beta' })).toBeEnabled()
  })

  it('shows reachability independently from the single active selection', () => {
    useAppStore.setState({
      profiles: [alpha, { ...beta, connectionState: 'online' }],
      activeProfileId: alpha.id
    })

    render(<ServerManagement />)

    expect(screen.getAllByRole('img', { name: 'Online' })).toHaveLength(2)
    expect(screen.getAllByText('Active')).toHaveLength(1)
    expect(screen.getByRole('button', { name: 'Use Beta' })).toBeEnabled()
  })

  it('shows an inactive degraded server and its tmux warning in amber', () => {
    const message = 'tmux is missing; terminal sessions and detached updates are unavailable.'
    useAppStore.setState({
      profiles: [alpha, { ...beta, connectionState: 'degraded', lastConnectionError: message }],
      activeProfileId: alpha.id
    })

    render(<ServerManagement />)

    expect(screen.getByRole('img', { name: `Degraded: ${message}` })).toHaveClass('degraded')
    expect(screen.getByText(message)).toHaveClass('server-management-warning')
    expect(screen.getAllByText('Active')).toHaveLength(1)
  })

  it('shows the last known server version with the canonical identity', () => {
    useAppStore.setState({ profiles: [{ ...alpha, serverVersion: '1.4.2' }] })

    render(<ServerManagement />)

    expect(screen.getByText('Identity: server-alpha · AgentsServer 1.4.2')).toBeInTheDocument()
  })

  it('offers a drag grip on every server but the pinned local one, and no arrows', () => {
    useAppStore.setState({ profiles: [alpha, hub, beta] })
    render(<ServerManagement />)

    expect(screen.queryByRole('button', { name: /Move .* (up|down)/ })).toBeNull()
    const grips = screen.getAllByRole('button', { name: /Drag .* to reorder/ })
    expect(grips.map(grip => grip.getAttribute('aria-label'))).toEqual(['Drag This Mac to reorder', 'Drag Alpha to reorder', 'Drag Beta to reorder'])
    expect(grips[0]).toHaveClass('pinned')
    expect(grips[0]).toBeDisabled()
    expect(grips[1]).toBeEnabled()
  })

  it('computes the saved order after a drag with the local server kept first', () => {
    const profiles = [hub, alpha, beta, gamma]
    expect(serverOrderAfterDrag(profiles, hub.id, 'gamma', 'alpha')).toEqual(['hub', 'gamma', 'alpha', 'beta'])
    expect(serverOrderAfterDrag(profiles, hub.id, 'alpha', 'gamma')).toEqual(['hub', 'beta', 'gamma', 'alpha'])
    // Dropping onto the local server or onto itself changes nothing.
    expect(serverOrderAfterDrag(profiles, hub.id, 'beta', 'hub')).toBeNull()
    expect(serverOrderAfterDrag(profiles, hub.id, 'beta', 'beta')).toBeNull()
    expect(serverOrderAfterDrag([alpha, beta], null, 'beta', 'alpha')).toEqual(['beta', 'alpha'])
  })

  it('does not reconnect the active server for a name-only edit', async () => {
    list.mockResolvedValue([{ ...alpha, name: 'Renamed Alpha' }])
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit Alpha' }))
    await user.clear(screen.getByLabelText('Name on this Mac'))
    await user.type(screen.getByLabelText('Name on this Mac'), 'Renamed Alpha')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(update).toHaveBeenCalledWith('alpha', { name: 'Renamed Alpha' }))
    expect(switchServer).not.toHaveBeenCalled()
  })

  it('moves a hub remote only when its edit form gets a new SSH host or install directory', async () => {
    useAppStore.setState({ profiles: [hub, gb300], activeProfileId: hub.id })
    list.mockResolvedValue([hub, gb300])
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit GB300' }))
    expect(screen.getByLabelText('SSH host')).toHaveValue('nv_gb300')
    await user.click(screen.getByRole('button', { name: 'Save' }))
    // Nothing moved: the remote stays where it is.
    await waitFor(() => expect(screen.queryByLabelText('SSH host')).toBeNull())
    expect(remoteMove).not.toHaveBeenCalled()

    await user.click(screen.getByRole('button', { name: 'Edit GB300' }))
    await user.clear(screen.getByLabelText('SSH host'))
    await user.type(screen.getByLabelText('SSH host'), 'oci@new-cluster')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(remoteMove).toHaveBeenCalledExactlyOnceWith('gb300', { sshHost: 'oci@new-cluster', installDir: undefined }))
    await waitFor(() => expect(screen.queryByLabelText('SSH host')).toBeNull())
    expect(update).not.toHaveBeenCalled()
  })

  it("keeps what the CLI step of a move's deploy could not do on the moved server's row", async () => {
    // A failed CLI, and a cancel that arrived during the step: the server is deployed at the new place either way.
    const failures = ['Cursor: The cursor installer exited with 22.', 'CLI update cancelled at Codex.']
    remoteMove.mockResolvedValue(failures)
    list.mockResolvedValue([hub, { ...gb300, sshHost: 'oci@new-cluster' }])
    useAppStore.setState({ profiles: [hub, gb300], activeProfileId: hub.id })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit GB300' }))
    await user.clear(screen.getByLabelText('SSH host'))
    await user.type(screen.getByLabelText('SSH host'), 'oci@new-cluster')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    // The form closes over the deploy's log.
    await waitFor(() => expect(screen.queryByLabelText('SSH host')).toBeNull())
    expect(screen.getByRole('alert')).toHaveTextContent(`Deployed. ${failures.join('; ')}`)
    // A move of the server in use: the app adopts the new install's identity and remounts this list, after the deploy ends...
    cleanup()
    render(<ServerManagement />)
    expect(await screen.findByRole('alert')).toHaveTextContent(`Deployed. ${failures.join('; ')}`)

    // ...or before it does, and the list may be open again by then. The note of the earlier move goes when this one starts.
    let finishMove: (value: string[]) => void = () => {}
    remoteMove.mockImplementation(() => new Promise<string[]>(resolve => { finishMove = resolve }))
    await user.click(screen.getByRole('button', { name: 'Edit GB300' }))
    await user.clear(screen.getByLabelText('SSH host'))
    await user.type(screen.getByLabelText('SSH host'), 'oci@other-cluster')
    await user.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(remoteMove).toHaveBeenCalledTimes(2))
    cleanup()
    render(<ServerManagement />)
    await screen.findByRole('button', { name: 'Redeploy GB300' })
    expect(screen.queryByRole('alert')).toBeNull()
    await act(async () => { finishMove(['Codex: The codex installer exited with 1.']) })
    expect(await screen.findByRole('alert')).toHaveTextContent('Deployed. Codex: The codex installer exited with 1.')

    // The row's next note replaces it, for a later list too.
    remoteRedeploy.mockResolvedValue({ redeployed: true, running: 0 })
    await user.click(screen.getByRole('button', { name: 'Redeploy GB300' }))
    expect(await screen.findByText('Redeployed.')).toBeInTheDocument()
    cleanup()
    render(<ServerManagement />)
    await screen.findByRole('button', { name: 'Redeploy GB300' })
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('renames a hub remote through the hub instead of this Mac\'s profile, and keeps the editor open when the hub fails', async () => {
    useAppStore.setState({ profiles: [hub, gb300], activeProfileId: hub.id })
    list.mockResolvedValue([hub, { ...gb300, name: 'gb300_dev' }])
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit GB300' }))
    expect(screen.queryByLabelText('Name on this Mac')).toBeNull()
    expect(screen.getByLabelText('Name')).toHaveAttribute('title', 'Saved on the local server: every device that uses it shows this name.')
    await user.clear(screen.getByLabelText('Name'))
    await user.type(screen.getByLabelText('Name'), 'gb300_dev')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(remoteRename).toHaveBeenCalledExactlyOnceWith('gb300', 'gb300_dev'))
    await waitFor(() => expect(screen.queryByLabelText('Name')).toBeNull())
    expect(useAppStore.getState().profiles.find(profile => profile.id === 'gb300')?.name).toBe('gb300_dev')
    expect(update).not.toHaveBeenCalled()
    expect(remoteMove).not.toHaveBeenCalled()

    remoteRename.mockRejectedValueOnce(new Error('AgentsServer request failed (503)'))
    await user.click(screen.getByRole('button', { name: 'Edit gb300_dev' }))
    await user.clear(screen.getByLabelText('Name'))
    await user.type(screen.getByLabelText('Name'), 'gb300')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    expect(await screen.findByRole('alert')).toHaveTextContent('AgentsServer request failed (503)')
    expect(screen.getByLabelText('Name')).toHaveValue('gb300')
    expect(useAppStore.getState().profiles.find(profile => profile.id === 'gb300')?.name).toBe('gb300_dev')
    expect(update).not.toHaveBeenCalled()
  })

  it('labels the add form\'s name as saved on the local server', async () => {
    useAppStore.setState({ profiles: [hub], activeProfileId: hub.id })
    render(<ServerManagement addRequest={1} />)
    expect(screen.queryByLabelText('Name on this Mac')).toBeNull()
    expect(screen.getByLabelText('Name')).toHaveAttribute('title', 'Saved on the local server: every device that uses it shows this name.')
  })

  it('does not send back the old name of a remote renamed on another device while its editor was open', async () => {
    useAppStore.setState({ profiles: [hub, gb300], activeProfileId: hub.id })
    list.mockResolvedValue([hub, { ...gb300, name: 'gb300_dev', sshHost: 'oci@new-cluster' }])
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit GB300' }))
    act(() => useAppStore.setState({ profiles: [hub, { ...gb300, name: 'gb300_dev' }] }))
    await user.clear(screen.getByLabelText('SSH host'))
    await user.type(screen.getByLabelText('SSH host'), 'oci@new-cluster')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(remoteMove).toHaveBeenCalledExactlyOnceWith('gb300', { sshHost: 'oci@new-cluster', installDir: undefined }))
    expect(remoteRename).not.toHaveBeenCalled()
  })

  it('shows no SSH host or install directory when editing the local server, and lets users edit Server URL and Access token', async () => {
    useAppStore.setState({ profiles: [hub, gb300], activeProfileId: hub.id })
    switchServer.mockImplementationOnce(async () => {
      useAppStore.setState(state => ({ profileGeneration: state.profileGeneration + 1 }))
      return true
    })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit This Mac' }))
    expect(screen.getByLabelText('Name on this Mac')).toHaveValue('This Mac')
    expect(screen.getByLabelText('Server URL')).toHaveValue(hub.serverUrl)
    expect(screen.queryByLabelText('SSH host')).toBeNull()

    const urlInput = screen.getByLabelText('Server URL')
    await user.clear(urlInput)
    await user.click(urlInput)
    await user.paste('http://127.0.0.1:7860')
    const tokenInput = screen.getByLabelText('Access token')
    await user.click(tokenInput)
    await user.paste('tok-edited-123')
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(switchServer).toHaveBeenCalledWith(hub.id, true, {
      serverUrl: 'http://127.0.0.1:7860',
      accessToken: 'tok-edited-123'
    }))
  })

  it('keeps an active identity reset pending until the guarded store switch completes', async () => {
    const changed = { ...alpha, lastConnectionError: 'Server identity changed from server-alpha to server-new.' }
    useAppStore.setState({ profiles: [changed] })
    list.mockResolvedValue([{ ...changed, serverIdentity: null, lastConnectionError: null }])
    let releaseSwitch!: () => void
    switchServer.mockImplementationOnce(() => new Promise<boolean>(resolve => {
      releaseSwitch = () => {
        useAppStore.setState(state => ({ profileGeneration: state.profileGeneration + 1 }))
        resolve(true)
      }
    }))
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit Alpha' }))
    await user.click(screen.getByLabelText(/I confirm this URL may establish a new server identity/))
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(switchServer).toHaveBeenCalledWith('alpha', true, { resetServerIdentity: true }))
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled()
    expect(update).not.toHaveBeenCalled()
    releaseSwitch()
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Save' })).not.toBeInTheDocument())
  })

  it('requires explicit confirmation before clearing a changed canonical identity', async () => {
    const changed = { ...alpha, lastConnectionError: 'Server identity changed from server-alpha to server-new.' }
    useAppStore.setState({ profiles: [changed] })
    list.mockResolvedValue([{ ...changed, serverIdentity: null, lastConnectionError: null }])
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Edit Alpha' }))
    const confirmation = screen.getByLabelText(/I confirm this URL may establish a new server identity/)
    expect(confirmation).not.toBeChecked()
    await user.click(confirmation)
    await user.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(switchServer).toHaveBeenCalledWith('alpha', true, { resetServerIdentity: true }))
    expect(update).not.toHaveBeenCalled()
  })

  it('tracks a successful server switch from the Use button', async () => {
    useAppStore.setState({ profiles: [alpha, beta] })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Use Beta' }))

    await waitFor(() => expect(trackEvent).toHaveBeenCalledWith('server_switched', { success: true }))
  })

  it('tracks a failed server switch when activation does not take effect', async () => {
    switchServer.mockResolvedValueOnce(false)
    useAppStore.setState({ profiles: [alpha, beta] })
    const user = userEvent.setup()
    render(<ServerManagement />)

    await user.click(screen.getByRole('button', { name: 'Use Beta' }))

    await waitFor(() => expect(trackEvent).toHaveBeenCalledWith('server_switched', { success: false }))
  })

  it('configures an Always-On Hub with one-click auth copy, badges delegated sub-remotes, and supports sync/disable', async () => {
    const inactiveInfo = {
      status: {
        active: false,
        remote_id: null,
        remote_name: null,
        reverse_port: null,
        proxy_remotes: false,
        reachable: false,
        hub_identity: null,
        provider_auth_mode: null,
        delegated_remote_count: 0
      },
      directRemoteIds: ['abc123def456'],
      delegatedRemoteIds: []
    }
    const activeOnlineInfo = {
      status: {
        active: true,
        remote_id: 'abc123def456',
        remote_name: 'OSMO',
        reverse_port: 17850,
        proxy_remotes: true,
        reachable: true,
        hub_identity: 'server-osmo',
        provider_auth_mode: 'standalone',
        delegated_remote_count: 1
      },
      directRemoteIds: ['abc123def456'],
      delegatedRemoteIds: ['fedcba654321']
    }
    remoteGetDelegatedHub
      .mockResolvedValueOnce(inactiveInfo)
      .mockResolvedValueOnce(activeOnlineInfo)
      .mockResolvedValueOnce(activeOnlineInfo)
      .mockResolvedValueOnce(inactiveInfo)
    remoteSetDelegatedHub.mockResolvedValueOnce({
      delegated_hub: activeOnlineInfo.status,
      auth_sync: {
        remote_id: 'abc123def456',
        remote_name: 'OSMO',
        synced: ['claude', 'gemini', 'cursor', 'codex'],
        skipped: [],
        promoted_standalone_hub: true,
        provider_auth_mode: 'standalone'
      }
    })
    remoteSyncDelegatedHubAuth.mockResolvedValueOnce({
      remote_id: 'abc123def456',
      remote_name: 'OSMO',
      synced: ['claude', 'codex'],
      skipped: ['gemini', 'cursor'],
      promoted_standalone_hub: true,
      provider_auth_mode: 'standalone'
    })
    remoteClearDelegatedHub.mockResolvedValueOnce(inactiveInfo.status)
    const listGroups = vi.fn().mockResolvedValueOnce({ groups: [{ id: 'on-vm' }], revision: 1 })
      .mockResolvedValueOnce({ groups: [], revision: 1 })
    const unsubscribe = vi.fn().mockResolvedValue(undefined)
    Object.assign(window.agentsDock, { groupChats: { list: listGroups, unsubscribe } })
    list.mockResolvedValue([hub, osmo, gb300])
    useAppStore.setState({ profiles: [hub, osmo, gb300], activeProfileId: hub.id })

    const user = userEvent.setup()
    render(<ServerManagement />)

    // Direct remote OSMO offers "Set OSMO as Always-On Hub", while delegated sub-remote GB300 will not once active.
    const setBtn = await screen.findByRole('button', { name: 'Set OSMO as Always-On Hub' })
    await user.click(setBtn)

    expect(screen.getByRole('button', { name: 'Set & copy all auth' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Set without copying auth' })).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Set & copy all auth' }))

    await waitFor(() => expect(remoteSetDelegatedHub).toHaveBeenCalledWith('osmo', { syncAuth: true }))
    expect(await screen.findByText('Always-On Hub')).toBeInTheDocument()
    expect(screen.getByText('via OSMO')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Set GB300 as Always-On Hub' })).not.toBeInTheDocument()
    expect(screen.getByText(/Always-On Hub: OSMO · Online \(reverse :17850\)/)).toBeInTheDocument()
    expect(screen.getByText(/Copied auth to OSMO: claude, gemini, cursor, codex/)).toBeInTheDocument()
    await waitFor(() => expect(useAppStore.getState().groupChats.map(g => g.id)).toEqual(['on-vm']))
    act(() => useAppStore.setState({ selectedGroupChatId: 'on-vm' }))

    // One-click "Copy all auth to hub" on the active status bar.
    await user.click(screen.getByRole('button', { name: 'Copy all auth to hub' }))
    await waitFor(() => expect(remoteSyncDelegatedHubAuth).toHaveBeenCalledOnce())
    expect(await screen.findByText(/Copied auth to OSMO: claude, codex/)).toBeInTheDocument()

    // Disabling clears the Always-On Hub bar.
    await user.click(screen.getByRole('button', { name: 'Disable' }))
    await waitFor(() => expect(remoteClearDelegatedHub).toHaveBeenCalledOnce())
    await waitFor(() => expect(useAppStore.getState().groupChats).toEqual([]))
    expect(unsubscribe).toHaveBeenCalledWith('on-vm')
    expect(listGroups).toHaveBeenCalledTimes(2)
    await waitFor(() => expect(screen.queryByText(/Always-On Hub: OSMO/)).not.toBeInTheDocument())
  })

  it('shows offline status in the Always-On Hub bar when the hub is unreachable', async () => {
    remoteGetDelegatedHub.mockResolvedValue({
      status: {
        active: true,
        remote_id: 'abc123def456',
        remote_name: 'OSMO',
        reverse_port: 17850,
        proxy_remotes: true,
        reachable: false,
        hub_identity: 'server-osmo',
        provider_auth_mode: 'standalone',
        delegated_remote_count: 1
      },
      directRemoteIds: ['abc123def456'],
      delegatedRemoteIds: ['fedcba654321']
    })
    useAppStore.setState({ profiles: [hub, osmo], activeProfileId: hub.id })
    render(<ServerManagement />)

    expect(await screen.findByText(/Always-On Hub: OSMO · Offline \(local Mac chats remain usable\)/)).toBeInTheDocument()
  })
})
