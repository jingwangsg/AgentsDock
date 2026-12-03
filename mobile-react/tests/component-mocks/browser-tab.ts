import React, { forwardRef, useImperativeHandle } from 'react'

// A browser tab's native pieces: the web view is a host element, and routing resolves as the test sets it.
export const injectedScripts: string[] = []
export const reloadCalls: number[] = []
export const routeCalls: unknown[][] = []
export const suspendCalls: string[] = []
export const releaseCalls: string[] = []
export let routeResult = true
let routeHandler: ((...args: unknown[]) => Promise<boolean>) | null = null

export function setRouteResult(routed: boolean) {
  routeResult = routed
  routeHandler = null
}

export function setRouteHandler(handler: ((...args: unknown[]) => Promise<boolean>) | null) {
  routeHandler = handler
}

export function resetBrowserTabMock() {
  injectedScripts.length = 0
  reloadCalls.length = 0
  routeCalls.length = 0
  suspendCalls.length = 0
  releaseCalls.length = 0
  routeResult = true
  routeHandler = null
}

export async function routeBrowserThroughServer(...args: unknown[]): Promise<boolean> {
  routeCalls.push(args)
  return routeHandler ? routeHandler(...args) : routeResult
}

export async function suspendBrowserRouting(profile: string): Promise<void> {
  suspendCalls.push(profile)
}

export async function releaseBrowserRouting(profile: string): Promise<void> {
  releaseCalls.push(profile)
}

const MockWebView = forwardRef(function MockWebView(props: Record<string, unknown>, ref) {
  useImperativeHandle(ref, () => ({
    goBack() {},
    goForward() {},
    reload() { reloadCalls.push(Date.now()) },
    injectJavaScript(script: string) { injectedScripts.push(script) },
  }), [])
  return React.createElement('WebView', props)
})

export default MockWebView
