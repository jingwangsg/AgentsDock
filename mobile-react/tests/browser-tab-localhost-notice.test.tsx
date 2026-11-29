import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create } from 'react-test-renderer'
import { Platform } from 'react-native'
import { BrowserView } from '../src/components/BrowserView'
import { injectedScripts, releaseCalls, resetBrowserTabMock, setRouteHandler, setRouteResult, suspendCalls } from './component-mocks/browser-tab'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import type { Surface } from '../src/types'

const NOTICE = "This phone's web view cannot reach the server's localhost; localhost here is the phone."
let tree: ReturnType<typeof create> | null = null
const noticeShown = async (os: 'ios' | 'android', routed: boolean, url: string) => {
  Platform.OS = os
  resetBrowserTabMock()
  setRouteResult(routed)
  resetComponentStore()
  setTestClient({ url: (path: string) => `http://192.168.1.20:8787${path}`, authHeaders: () => ({}) } as never)
  await act(async () => { tree = create(<BrowserView surface={{ id: 'browser_1', kind: 'browser', url } as Surface} />) })
  const shown = tree!.root.findAll(node => node.type === 'Text' && node.props.children === NOTICE).length > 0
  await act(async () => { tree!.unmount() })
  tree = null
  return shown
}

afterEach(async () => {
  if (tree) {
    await act(async () => { tree!.unmount() })
    tree = null
  }
  Platform.OS = 'ios'
  resetBrowserTabMock()
})

test('an iOS tab says localhost is the phone for 127.x and [::1], which WebKit loads past the proxy', async () => {
  assert.equal(await noticeShown('ios', true, 'http://127.0.0.1:8080/'), true)
  assert.equal(await noticeShown('ios', true, 'http://127.1.2.3:3000'), true)
  assert.equal(await noticeShown('ios', true, 'http://[::1]:8080/app'), true)
  // The name localhost goes through the proxy to the server.
  assert.equal(await noticeShown('ios', true, 'http://localhost:8080/'), false)
  assert.equal(await noticeShown('ios', true, 'https://example.com/'), false)
  // Unrouted (iOS 16): every loopback address is the phone's, as before.
  assert.equal(await noticeShown('ios', false, 'http://localhost:8080/'), true)
})

test('an Android tab shows the notice only when the page cannot be routed, as before', async () => {
  assert.equal(await noticeShown('android', true, 'http://127.0.0.1:8080/'), false)
  assert.equal(await noticeShown('android', true, 'http://[::1]:8080/'), false)
  assert.equal(await noticeShown('android', false, 'http://127.0.0.1:8080/'), true)
  assert.equal(await noticeShown('android', false, 'http://localhost:8080/'), true)
})

test('keeps the mounted WebView alive across disconnect, reconnect, validationRevision, and allHosts updates while still gating on profile changes', async () => {
  Platform.OS = 'android'
  resetBrowserTabMock()
  resetComponentStore({ updateSurface: async () => undefined } as never)
  setTestClient({ url: (path: string) => `http://192.168.1.20:8787${path}`, authHeaders: () => ({}) } as never)

  // Initial mount waits until the first proxy route installs.
  let resolveRoute!: (value: boolean) => void
  setRouteHandler(() => new Promise<boolean>(resolve => { resolveRoute = resolve }))
  await act(async () => { tree = create(<BrowserView surface={{ id: 'browser_1', kind: 'browser', url: 'https://example.com/' } as Surface} />) })
  assert.equal(tree!.root.findAll(node => node.type === 'WebView').length, 0)
  await act(async () => { resolveRoute(true) })
  const initialWebView = tree!.root.find(node => node.type === 'WebView')
  assert.ok(initialWebView)

  // Disconnecting suspends routing fail-closed without clearing the proxy override while the WebView stays mounted.
  await act(async () => { useAppStore.setState({ connected: false }) })
  assert.equal(suspendCalls.length, 1)
  assert.equal(releaseCalls.length, 0)
  assert.equal(tree!.root.findAll(node => node.type === 'WebView').length, 1)
  assert.equal(tree!.root.find(node => node.type === 'WebView'), initialWebView)

  // Reconnecting with a pending route keeps the existing WebView mounted while installing the new route.
  setRouteHandler(() => new Promise<boolean>(resolve => { resolveRoute = resolve }))
  await act(async () => { useAppStore.setState({ connected: true }) })
  assert.equal(releaseCalls.length, 0)
  assert.equal(tree!.root.find(node => node.type === 'WebView'), initialWebView)
  await act(async () => { resolveRoute(true) })
  assert.equal(tree!.root.find(node => node.type === 'WebView'), initialWebView)

  // Bumping validationRevision or toggling allHosts replaces routing atomically without releasing the proxy override.
  setRouteHandler(() => new Promise<boolean>(resolve => { resolveRoute = resolve }))
  await act(async () => { useAppStore.setState({ validationRevision: 2 }) })
  assert.equal(releaseCalls.length, 0)
  assert.equal(tree!.root.find(node => node.type === 'WebView'), initialWebView)
  await act(async () => { resolveRoute(true) })

  setRouteHandler(() => new Promise<boolean>(resolve => { resolveRoute = resolve }))
  await act(async () => {
    useAppStore.setState({
      health: { ok: true, capabilities: { browser_tunnel_hosts_v1: { available: true, version: 1 } } } as never,
    })
  })
  assert.equal(releaseCalls.length, 0)
  assert.equal(tree!.root.find(node => node.type === 'WebView'), initialWebView)
  await act(async () => { resolveRoute(true) })

  // Switching to a different profile releases the old profile's proxy override and waits for the new route.
  setRouteHandler(() => new Promise<boolean>(resolve => { resolveRoute = resolve }))
  await act(async () => { useAppStore.setState({ activeProfileId: 'profile-b' }) })
  assert.equal(releaseCalls.length, 1)
  assert.equal(tree!.root.findAll(node => node.type === 'WebView').length, 0)
  await act(async () => { resolveRoute(true) })
  assert.equal(tree!.root.findAll(node => node.type === 'WebView').length, 1)
})

test('navigating updates the localhost notice and re-submitting the initial URL navigates the WebView', async () => {
  Platform.OS = 'ios'
  resetBrowserTabMock()
  setRouteResult(true)
  resetComponentStore({ updateSurface: async () => undefined } as never)
  setTestClient({ url: (path: string) => `http://192.168.1.20:8787${path}`, authHeaders: () => ({}) } as never)
  const initialUrl = 'https://example.com/'
  await act(async () => { tree = create(<BrowserView surface={{ id: 'browser_1', kind: 'browser', url: initialUrl } as Surface} />) })
  const hasNotice = () => tree!.root.findAll(node => node.type === 'Text' && node.props.children === NOTICE).length > 0
  assert.equal(hasNotice(), false)

  const webView = tree!.root.find(node => node.type === 'WebView')
  await act(async () => {
    webView.props.onNavigationStateChange({ url: 'http://127.0.0.1:8080/app', loading: false, canGoBack: true, canGoForward: false })
  })
  assert.equal(hasNotice(), true, 'navigating to 127.0.0.1 on iOS shows the notice')

  const input = tree!.root.find(node => node.props.testID === 'browser-address')
  await act(async () => { input.props.onChangeText(initialUrl) })
  await act(async () => { input.props.onSubmitEditing() })
  assert.deepEqual(injectedScripts, [`window.location.href = ${JSON.stringify(initialUrl)}; true;`])
  assert.equal(hasNotice(), false, 'returning to example.com clears the notice')
})
