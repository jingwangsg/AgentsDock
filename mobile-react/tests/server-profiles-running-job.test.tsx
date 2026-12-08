import assert from 'node:assert/strict'
import { test } from 'node:test'
import React from 'react'
import { act, create, type ReactTestInstance } from 'react-test-renderer'
import { ServerProfilesManager, type RemoteDeployProgressEntry } from '../src/components/ServerProfiles'
import type { ServerProfileListItem } from '../src/lib/server-profile-ui'

const profile = (id: string, serverUrl: string): ServerProfileListItem => ({
  id, name: id, serverUrl, serverIdentity: null, hasAccessToken: true, serverSetupComplete: true, connectionState: 'online', cachedUnreadCount: 0,
})
const hub = profile('hub', 'http://hub.test:7850')
const remote = profile('r1', 'http://hub.test:7850/api/remote/r1')

const texts = (root: ReactTestInstance) => root.findAll(node => (node.type as unknown) === 'Text').flatMap(node => node.children.filter(child => typeof child === 'string'))
const button = (root: ReactTestInstance, label: string) => root.find(node => (node.type as unknown) === 'Pressable' && node.props.accessibilityLabel === label)
const updateAllLabel = 'Restart the hub, redeploy every remote server from it, and update the supported CLIs on each server'

type Followed = { failures: string | null; restarted: boolean } | null

async function openServers(onFollowRunningJob: (onProgress: (entry: RemoteDeployProgressEntry) => void) => Promise<Followed>) {
  let tree!: ReturnType<typeof create>
  await act(async () => {
    tree = create(<ServerProfilesManager
      profiles={[hub, remote]}
      activeProfileId="hub"
      hubAvailable
      onSwitchProfile={() => true}
      onTestConnection={async () => { throw new Error('unused') }}
      onUpdateProfile={() => undefined}
      onReorderProfiles={() => undefined}
      onRemoveProfile={() => undefined}
      onRedeployRemote={async () => ({ redeployed: true, running: 0 })}
      onMoveRemote={async () => undefined}
      onSetRemoteHidden={async () => undefined}
      onRenameRemote={async () => undefined}
      onUpdateCli={async () => ''}
      onUpdateAll={async () => ({ running: [], failures: null, hubFirst: true })}
      onFollowRunningJob={onFollowRunningJob}
    />)
  })
  return tree
}

test('the server list shows a deployment or update the hub already runs when it opens', async () => {
  let progress!: (entry: RemoteDeployProgressEntry) => void
  let finish!: (result: Followed) => void
  const tree = await openServers(onProgress => {
    progress = onProgress
    return new Promise(resolve => { finish = resolve })
  })
  const root = tree.root
  // The hub is asked; until it reports a job the list is as usual.
  assert.equal(button(root, updateAllLabel).props.disabled, false)

  // Started on another device, or by this app before the sheet closed: its lines arrive although nothing was pressed.
  await act(async () => {
    progress({ phase: 'install', message: 'r1: Uploading AgentsServer source to r1…' })
    progress({ phase: 'install', message: 'r1: Waiting for running work before redeploy' })
  })
  assert.ok(texts(root).includes('A deployment or update is running on the hub.'))
  assert.ok(texts(root).includes('r1: Waiting for running work before redeploy'))
  assert.deepEqual(button(root, updateAllLabel).props.accessibilityState, { disabled: true, busy: true })
  assert.equal(button(root, 'Redeploy r1').props.disabled, true)

  // An update-all ends with the hub's restart; what it could not do stays on the list.
  await act(async () => { finish({ failures: 'r1: Running work did not finish within 10 minutes; this server was not redeployed.', restarted: true }) })
  assert.ok(texts(root).includes('Some steps failed: r1: Running work did not finish within 10 minutes; this server was not redeployed.'))
  assert.deepEqual(button(root, updateAllLabel).props.accessibilityState, { disabled: false, busy: false })
  await act(async () => { tree.unmount() })
})

test('a followed job that ends well reports the restart of an update-all and clears after one server\'s deploy', async () => {
  for (const [restarted, shown] of [[true, true], [false, false]] as const) {
    let progress!: (entry: RemoteDeployProgressEntry) => void
    let finish!: (result: Followed) => void
    const tree = await openServers(onProgress => {
      progress = onProgress
      return new Promise(resolve => { finish = resolve })
    })
    await act(async () => { progress({ phase: 'health', message: 'Waiting for the server behind the tunnel…' }) })
    await act(async () => { finish({ failures: null, restarted }) })
    assert.equal(texts(tree.root).includes('Updated and restarted.'), shown)
    // An update-all keeps its last lines beside "Updated and restarted."; one server's deploy that ended well leaves
    // nothing under the button.
    assert.equal(texts(tree.root).includes('Waiting for the server behind the tunnel…'), shown)
    assert.equal(texts(tree.root).includes('A deployment or update is running on the hub.'), false)
    assert.equal(button(tree.root, updateAllLabel).props.disabled, false)
    await act(async () => { tree.unmount() })
  }
})

test('an update that redeploys the remotes at once shows one line per server, its latest', async () => {
  let progress!: (entry: RemoteDeployProgressEntry) => void
  const tree = await openServers(onProgress => {
    progress = onProgress
    return new Promise(() => undefined)
  })
  await act(async () => {
    progress({ phase: 'hub-restart', message: 'Restarting the hub…' })
    progress({ phase: 'hub-restart', message: 'The hub restarted.' })
    progress({ phase: 'connect', message: 'r1: Probing r1…', server: 'r1' })
    progress({ phase: 'connect', message: 'r2: Probing r2…', server: 'r2' })
    progress({ phase: 'cli', message: 'hub: Updating Claude Code…', server: 'hub' })
    // r1 writes many lines while r2 waits: r2's line and the hub's stay.
    for (let step = 1; step <= 8; step += 1) progress({ phase: 'install', message: `r1: setup step ${step}`, server: 'r1' })
    progress({ phase: 'cli', message: 'hub: Claude Code 9.9', server: 'hub' })
    // The hub's last line for a server that has ended, while r1 is still at work.
    progress({ phase: 'failed', message: 'r2: Failed: Permission denied (publickey).', server: 'r2' })
    progress({ phase: 'complete', message: 'hub: Finished.', server: 'hub' })
  })
  const shown = texts(tree.root).filter(text => typeof text === 'string' && /^(r1|r2|hub): |hub…$|restarted\.$/.test(text))
  assert.deepEqual(shown, ['Restarting the hub…', 'The hub restarted.', 'r1: setup step 8', 'r2: Failed: Permission denied (publickey).', 'hub: Finished.'])
  // The server that failed stands out from the ones that are at work or have finished.
  const color = (text: string) => [tree.root.find(node => (node.type as unknown) === 'Text' && node.children.includes(text)).props.style].flat(3).find(style => style?.color)?.color
  assert.notEqual(color('r2: Failed: Permission denied (publickey).'), color('hub: Finished.'))
  assert.equal(color('r1: setup step 8'), color('hub: Finished.'))
  await act(async () => { tree.unmount() })
})

test('a pre-restart hub build line stays below Restarting the hub and The hub restarted', async () => {
  let progress!: (entry: RemoteDeployProgressEntry) => void
  const tree = await openServers(onProgress => {
    progress = onProgress
    return new Promise(() => undefined)
  })
  await act(async () => {
    progress({ phase: 'hub-restart', message: 'hub: Rust darwin-arm64 binary is up to date; skipping rebuild.', server: 'hub' })
    progress({ phase: 'hub-restart', message: 'Restarting the hub…' })
    progress({ phase: 'hub-restart', message: 'The hub restarted.' })
    progress({ phase: 'connect', message: 'r1: Probing r1…', server: 'r1' })
    progress({ phase: 'cli', message: 'hub: Updating Claude Code…', server: 'hub' })
  })
  const shown = texts(tree.root).filter(text => typeof text === 'string' && /^(r1|hub): |hub…$|restarted\.$/.test(text))
  assert.deepEqual(shown, ['Restarting the hub…', 'The hub restarted.', 'hub: Updating Claude Code…', 'r1: Probing r1…'])
  await act(async () => { tree.unmount() })
})

test('a hub that runs no job leaves the list as it is', async () => {
  const tree = await openServers(async () => null)
  assert.equal(texts(tree.root).includes('A deployment or update is running on the hub.'), false)
  assert.deepEqual(button(tree.root, updateAllLabel).props.accessibilityState, { disabled: false, busy: false })
  await act(async () => { tree.unmount() })
})
