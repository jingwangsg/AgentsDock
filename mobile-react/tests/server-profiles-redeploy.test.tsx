import assert from 'node:assert/strict'
import { test } from 'node:test'
import React from 'react'
import { act, create, type ReactTestInstance } from 'react-test-renderer'
import { ServerProfilesManager } from '../src/components/ServerProfiles'
import type { ServerProfileListItem } from '../src/lib/server-profile-ui'
import { Alert } from './component-mocks/react-native'

const profile = (id: string, serverUrl: string): ServerProfileListItem => ({
  id, name: id, serverUrl, serverIdentity: null, hasAccessToken: true, serverSetupComplete: true, connectionState: 'online', cachedUnreadCount: 0,
})
const hub = profile('hub', 'http://hub.test:7850')
const remote = profile('r1', 'http://hub.test:7850/api/remote/r1')

const texts = (root: ReactTestInstance) => root.findAll(node => (node.type as unknown) === 'Text').flatMap(node => node.children.filter(child => typeof child === 'string'))
const press = (root: ReactTestInstance, label: string) => root.find(node => (node.type as unknown) === 'Pressable' && node.props.accessibilityLabel === label).props.onPress()
const answer = (text: string) => Alert.__calls.at(-1)!.buttons!.find(button => button.text === text)!.onPress!()

type Running = Array<{ id: string | null; name: string; running: number | null }>

async function openServers(redeploy: (force: boolean) => { redeployed: boolean; running: number | null }, updateAll: (force: boolean) => Running, hubFirst = true) {
  Alert.__reset()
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
      onRedeployRemote={async (_profileId, force) => redeploy(force)}
      onMoveRemote={async () => undefined}
      onSetRemoteHidden={async () => undefined}
      onRenameRemote={async () => undefined}
      onUpdateCli={async () => ''}
      onUpdateAll={async force => ({ running: updateAll(force), failures: null, hubFirst })}
    />)
  })
  return tree
}

test('Redeploy asks before it stops background work on a server with no running chat, and redeploys once confirmed', async () => {
  const forces: boolean[] = []
  // What the store reports for a remote the hub's deploy would wait on although no chat runs there.
  const tree = await openServers(force => { forces.push(force); return force ? { redeployed: true, running: 0 } : { redeployed: false, running: 0 } }, () => [])
  await act(async () => { press(tree.root, 'Redeploy r1') })
  assert.equal(Alert.__calls.at(-1)!.title, 'Redeploy “r1”?')
  assert.equal(Alert.__calls.at(-1)!.message, 'No chat is running, but background work on this server will stop. Redeploying restarts its AgentsServer.')
  assert.deepEqual(forces, [false])
  await act(async () => { answer('Redeploy') })
  assert.deepEqual(forces, [false, true])
  assert.ok(texts(tree.root).includes('Redeployed.'))
  await act(async () => { tree.unmount() })
})

test('Redeploy names the running chats with their background work, and a server that could not be checked', async () => {
  for (const [running, message] of [
    [1, '1 running chat and their background work on this server will stop. Redeploying restarts its AgentsServer.'],
    [3, '3 running chats and their background work on this server will stop. Redeploying restarts its AgentsServer.'],
    [null, 'This server could not be checked for running chats. Redeploying restarts its AgentsServer.'],
  ] as const) {
    const tree = await openServers(() => ({ redeployed: false, running }), () => [])
    await act(async () => { press(tree.root, 'Redeploy r1') })
    assert.equal(Alert.__calls.at(-1)!.message, message)
    await act(async () => { tree.unmount() })
  }
})

test('Update & redeploy all names a server that has background work but no running chat, and runs once confirmed', async () => {
  const forces: boolean[] = []
  const tree = await openServers(() => ({ redeployed: true, running: 0 }), force => {
    forces.push(force)
    return force ? [] : [{ id: null, name: 'hub', running: 2 }, { id: 'r1', name: 'r1', running: 0 }, { id: 'r2', name: 'r2', running: null }]
  })
  await act(async () => { press(tree.root, 'Restart the hub, redeploy every remote server from it, and update the supported CLIs on each server') })
  // The question says what happens first.
  assert.equal(Alert.__calls.at(-1)!.message, "Running chats and background work will stop on: hub (2), r1 (background work), r2 (couldn't check). The hub restarts first, then the remote servers are redeployed.")
  await act(async () => { answer('Update anyway') })
  assert.deepEqual(forces, [false, true])
  assert.ok(texts(tree.root).includes('Updated and restarted.'))
  await act(async () => { tree.unmount() })

  // A hub from before that order restarts last in its job, and the question says so.
  const earlier = await openServers(() => ({ redeployed: true, running: 0 }), force => force ? [] : [{ id: null, name: 'hub', running: 1 }], false)
  await act(async () => { press(earlier.root, 'Restart the hub, redeploy every remote server from it, and update the supported CLIs on each server') })
  assert.equal(Alert.__calls.at(-1)!.message, 'Running chats and background work will stop on: hub (1). The remote servers are redeployed first, then the hub restarts.')
  await act(async () => { earlier.unmount() })
})
