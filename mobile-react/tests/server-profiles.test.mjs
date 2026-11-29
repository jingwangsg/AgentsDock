import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import assert from 'node:assert/strict'

const source = fs.readFileSync(path.resolve('src/components/ServerProfiles.tsx'), 'utf8')
const appShell = fs.readFileSync(path.resolve('src/components/AppShell.tsx'), 'utf8')
const dialogs = fs.readFileSync(path.resolve('src/components/Dialogs.tsx'), 'utf8')
const firstLaunch = fs.readFileSync(path.resolve('src/lib/first-launch.ts'), 'utf8')
const store = fs.readFileSync(path.resolve('src/store/useAppStore.ts'), 'utf8')
const client = fs.readFileSync(path.resolve('src/api/AgentServerClient.ts'), 'utf8')

test('first launch adopts a live 127.0.0.1:7850 hub, otherwise presents setup and hands off after dismissal', () => {
  assert.match(store, /if \(isServerSetupRequired\(activeProfile\) && await localHubAlive\(activeProfile\.serverURL\)\) \{/)
  assert.match(store, /if \(BUILT_IN_HUB_TOKEN && !await loadProfileToken\(activeProfile\.id, activeProfile\.credentialVersion\)\) \{/)
  assert.match(firstLaunch, /state\.initialized[\s\S]*?!state\.connected[\s\S]*?isServerSetupRequired\(state\)[\s\S]*?!state\.setupDismissed/)
  assert.match(store, /if \(NativeAppState\.currentState === 'active' && shouldAutoConnectServer\(get\(\)\)\) \{[\s\S]*?await get\(\)\.reconnect\(\)/)
  assert.match(store, /async reconnect\(\) \{\s*if \(NativeAppState\.currentState !== 'active' \|\| !shouldAutoConnectServer\(get\(\)\)\) return/)
  assert.match(appShell, /shouldPresentServerSetup\(\{ initialized, connected, serverConfigured, serverURL, setupDismissed \}\)/)
  assert.match(appShell, /setupNextMode\.current = 'edit-active'/)
  assert.match(appShell, /onDidDismiss=\{finishSetupDismissal\}/)
  assert.match(appShell, /if \(Platform\.OS !== 'ios'\) requestAnimationFrame\(finishSetupDismissal\)/)
  assert.doesNotMatch(appShell, /openServersAfterSetup/)
  assert.match(dialogs, /onDismiss=\{didDismiss\}/)
  assert.match(source, /initialServerProfileDraft\(initialMode, profiles, activeProfileId\)/)
})

test('server selector permanently exposes profile status, host, and unread count', () => {
  assert.match(source, /testID="server-profile-selector"/)
  assert.match(source, /<ServerConnectionDot/)
  assert.match(source, /profileHostSubtitle\(active\)/)
  assert.match(source, /<ServerUnreadBadge count=\{active\.cachedUnreadCount\}/)
  assert.match(source, /<MenuView[\s\S]*?onPressAction=/)
})

test('server switching tracks resolved and thrown failures without swallowing the error', () => {
  const switchCallback = appShell.match(/const switchServer = useCallback\(async \(profileId: string\) => \{[\s\S]*?\n  \}, \[switchServerProfile\]\)/)?.[0]
  assert.ok(switchCallback)
  assert.match(switchCallback, /const success = await switchServerProfile\(profileId\)[\s\S]*?trackEvent\('server_switched', \{ success \}\)[\s\S]*?return success/)
  assert.match(switchCallback, /catch \(error\) \{[\s\S]*?trackEvent\('server_switched', \{ success: false \}\)[\s\S]*?throw error/)
})

test('connection edits stay gated on a successful test of that exact connection', () => {
  assert.match(source, /if \(updateConnectionChanged && !tested\?\.server_identity\?\.trim\(\)\) \{/)
  assert.match(source, /did not report a stable server identity/)
  assert.match(source, /Already saved as/)
})

test('connection edits carry only the freshly tested identity', () => {
  assert.match(source, /updateConnectionChanged && !tested\?\.server_identity\?\.trim\(\)/)
  assert.match(source, /buildUpdateServerProfileInput\(editedProfile, draft, tested\?\.server_identity\)/)
  assert.match(source, /identityResetUnconfirmed/)
})

test('server removal and identity reset require native confirmation', () => {
  assert.match(source, /Alert\.alert\([\s\S]*?Remove server/)
  assert.match(source, /Alert\.alert\([\s\S]*?Allow identity reset/)
  // A hub remote can be removed even while active (the app switches to the hub first); other servers cannot.
  assert.match(source, /removable=\{hubProxyRemoteId\(profile\.serverUrl\) !== null \|\| \(nonProxiedCount > 1 && !active\)\}/)
})

test('server management controls retain touch-safe minimum dimensions', () => {
  assert.match(source, /input: \{ minHeight: 44/)
  assert.match(source, /primaryButton: \{ minHeight: 44/)
  assert.match(source, /secondaryButton: \{ minHeight: 44/)
})

test('row actions open an Alert (MenuView does not open inside a Modal on Android), with Cancel first on iOS', () => {
  assert.match(source, /icon=\{MoreHorizontal\}[^\n]*Alert\.alert\(profile\.name, undefined, alertButtons/)
  assert.match(source, /const alertButtons = \[\.\.\.IOS_ONLY_CANCEL, \.\.\.rowActions\]/)
  // iOS draws the Android dialog (lib/alert.ios.ts), which also opens above this sheet's Modal.
  assert.match(source, /import \{ Alert, IOS_ONLY_CANCEL \} from '\.\.\/lib\/alert'/)
  assert.match(fs.readFileSync(path.resolve('src/lib/alert.ios.ts'), 'utf8'), /IOS_ONLY_CANCEL: AlertButton\[\] = \[\{ text: 'Cancel', style: 'cancel' \}\]/)
  assert.match(fs.readFileSync(path.resolve('src/lib/alert.ts'), 'utf8'), /IOS_ONLY_CANCEL: AlertButton\[\] = \[\]/)
})

test('remotes are reconciled from the hub registry; deploy works from any server through the hub; the remote\'s own token is never exposed', () => {
  // The hub is the base of the proxied profiles, or the active server while it is a hub with none yet.
  assert.match(appShell, /const hubAvailable = useAppStore\(state => Boolean\(hubProfile\(state\)\)\)/)
  assert.match(appShell, /hubAvailable=\{hubAvailable\}/)
  assert.match(appShell, /onDeployRemote=\{deployHubRemoteServer\}/)
  assert.match(appShell, /onCancelDeploy=\{cancelHubDeploy\}/)
  // The rendered button is gated on the same prop, not a store read of its own.
  assert.match(source, /\{hubAvailable \? <SecondaryButton icon=\{Plus\} label="Add server"/)
  // Like the desktop, adding either deploys a new server or attaches one another hub deployed; both are hub jobs.
  assert.match(source, /\[\['deploy', 'Deploy a new server'\], \['attach', 'Attach an existing server'\]\]/)
  assert.match(source, /setDeployDraft\(\{ mode: 'deploy', sshHost: ''/)
  assert.match(client, /startRemoteAttach\([\s\S]*?return this\.request\('\/api\/admin\/remote-servers\/attach'/)
  assert.match(store, /input\.mode === 'attach' \? client\.startRemoteAttach\(request\) : client\.startRemoteDeploy\(request\)/)
  // Dragging on any device reorders the hub's registry, and every device follows that order on reconcile.
  assert.match(client, /reorderRemoteServers\([\s\S]*?this\.request\('\/api\/admin\/remote-servers\/order'/)
  assert.match(store, /await client\.reorderRemoteServers\(ids\)/)
  assert.match(store, /hubRemoteProfileOrder\(merged, hubScope\.serverURL, remotes\)/)
  // The store mirrors the hub registry right after a successful connect and
  // again when a deploy job finishes, instead of a manual import/add flow.
  assert.match(store, /requestNotificationPermissionOnce\(\)\s*void reconcileHubRemoteServers\(scope, set, get\)/)
  assert.match(store, /await followHubJob\(client[\s\S]*?await reconcileHubRegistry\(\{ profileId: hub\.id, serverURL: hubURL, client \}, \(\) => true, set, get\)/)
  // Redeploy and Update CLI work from the list whichever server is active; only hub remotes can be redeployed.
  assert.match(appShell, /onRedeployRemote=\{redeployHubRemote\}/)
  assert.match(appShell, /onUpdateCli=\{updateServerCli\}/)
  assert.match(source, /onRedeploy=\{hubProxyRemoteId\(profile\.serverUrl\) !== null/)
  // Removing a proxied profile unregisters it on the hub first, or the next
  // reconcile would recreate it.
  assert.match(store, /await hub\.removeRemoteServer\(remoteId\)/)
  for (const file of [source, appShell, store]) {
    assert.doesNotMatch(file, /importHubRemoteServers|onImportFromHub|onCreateProfile|createServerProfile\(|Import from hub|id: 'add'/)
  }
  // Opening the deploy editor closes the edit draft, so a deploy never reuses
  // it (which would put the hub's address in the deployed field).
  assert.match(source, /const openDeploy = \(\) => \{\s*if \(busy \|\| deployBusy\) return\s*setDraft\(null\)/)
  // Deploy sends only ssh_host/install_dir/name and the one-time password to the store action; it never
  // constructs a serverUrl or accessToken client-side (the hub's deploy job
  // reports the proxy path, and the reconcile reuses the hub's own token).
  assert.match(source, /onDeployRemote\(\s*\{ mode: deployDraft\.mode, sshHost: deployDraft\.sshHost\.trim\(\), installDir: deployDraft\.installDir\.trim\(\) \|\| undefined, name: deployDraft\.name\.trim\(\) \|\| undefined, password: deployDraft\.password \|\| undefined \}/)
  // The password field masks what is typed.
  assert.match(source, /testID="remote-deploy-password"[\s\S]*?secureTextEntry/)
  assert.doesNotMatch(source, /deployDraft\.(token|accessToken)/)
})

test('Update & redeploy all runs on the hub from any server, asks first when chats are running, and waits for the hub to come back', () => {
  assert.match(appShell, /onUpdateAll=\{updateAndRedeployAll\}/)
  // Shown beside the hub's server list like the desktop's button; the whole flow is one hub job.
  assert.match(source, /\{hubAvailable && onUpdateAll \? <View style=\{styles\.updateAll\}>\s*<SecondaryButton icon=\{RotateCw\} label="Update & redeploy all"/)
  assert.match(source, /\{ text: 'Update anyway', style: 'destructive', onPress: \(\) => \{ void runUpdateAll\(true\) \} \}/)
  // A poll that fails after the restart line was seen means the hub stopped before answering it; the store then waits.
  assert.match(store, /if \(lastPhase !== 'restart'\) throw error/)
  // hub_first: a hub that knows the field restarts before it redeploys its remotes; an earlier one ignores it.
  assert.match(client, /startHubUpdateAll\(force: boolean\)[\s\S]*?this\.request\('\/api\/admin\/remote-servers\/update-all', \{ method: 'POST', body: JSON\.stringify\(\{ force, hub_first: true \}\) \}/)
  // Such a hub restarts in the middle of its job, and a phone loses a request now and then: a poll nothing answers
  // is repeated under the same job id in every phase, only the hub's 404 ends the follow at once, and the
  // window without an answer ends with a poll that was sent after it. The window is as long as the hub may take
  // to go on with its job (300 s from the request).
  assert.match(store, /const HUB_NO_ANSWER_MS = 300_000\n/)
  assert.match(store, /if \(error instanceof ServerError && error\.status === 404\) throw error\n\s+unansweredUntil \|\|= sent \+ HUB_NO_ANSWER_MS\n\s+if \(sent > unansweredUntil\) \{/)
  // Only a new instance id proves the hub restarted; the stopping process may still answer.
  assert.match(store, /if \(!job \|\| job\.restarting\) \{[\s\S]*?if \(current !== null && current !== before\) break/)
  // A sheet that opens during that restart asks the hub again until it answers.
  assert.match(store, /jobId = \(await client\.remoteServers\(\)\)\.running_job_id[\s\S]*?if \(\(error instanceof ServerError && error\.status === 404\) \|\| Date\.now\(\) > askUntil\) return null/)
  // A job the hub already runs when the sheet opens is followed, so the button does not look idle meanwhile.
  assert.match(appShell, /onFollowRunningJob=\{followRunningHubJob\}/)
})
