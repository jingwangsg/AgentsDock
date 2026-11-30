package com.zhengyiluo.agentsdock.browserloopback

import android.os.Handler
import android.os.Looper
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebViewFeature
import expo.modules.kotlin.Promise
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import okhttp3.OkHttpClient
import java.util.concurrent.TimeUnit

private const val MODULE_NAME = "AgentsDockBrowserLoopback"
// For a server that cannot dial a named host: with reverse bypass these are the only hosts sent to the
// proxy; every other page loads from the phone.
private val LOOPBACK_RULES = listOf("localhost", "*.localhost", "127.0.0.0/8", "[::1]")

/**
 * Sends the app's web views' requests to [LoopbackSocksProxy], so a browser tab's pages
 * load through the selected server's network: its localhost as on the desktop, and every
 * other host too when that server dials a named host (`allHosts`). Hosts the caller names
 * stay direct. The override is app-wide; one tab owns it at a time, and only that tab's
 * release clears it.
 */
class AgentsDockBrowserLoopbackModule : Module() {
  private val proxy = LoopbackSocksProxy(
    OkHttpClient.Builder()
      .readTimeout(0, TimeUnit.MILLISECONDS)
      .pingInterval(30, TimeUnit.SECONDS)
      .build(),
  )
  private val main = Handler(Looper.getMainLooper())
  private var activeTabId: String? = null
  private var proxyOverrideInstalled = false
  private var suspendedRoute: TunnelRoute? = null

  override fun definition() = ModuleDefinition {
    Name(MODULE_NAME)

    AsyncFunction("routeAsync") { tabId: String, tunnelPrefix: String, token: String, directHosts: List<String>, allHosts: Boolean, promise: Promise ->
      if (!WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE) ||
        (!allHosts && !WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE_REVERSE_BYPASS))
      ) {
        var clearOverride = false
        synchronized(proxy) {
          if (activeTabId == tabId) {
            suspendedRoute = null
            proxy.route = null
            if (proxyOverrideInstalled && WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
              activeTabId = null
              proxyOverrideInstalled = false
              proxy.stop()
              clearOverride = true
            } else {
              proxy.dropConnections()
            }
          }
        }
        if (clearOverride) {
          main.post {
            try {
              ProxyController.getInstance().clearProxyOverride(Runnable::run) { promise.resolve(false) }
            } catch (_: Throwable) {
              promise.resolve(false)
            }
          }
        } else {
          promise.resolve(false)
        }
        return@AsyncFunction
      }
      // Expo runs route, suspend, and release one at a time, in call order, on its AsyncFunctionQueue thread,
      // and BrowserView releases a tab before it routes the next.
      synchronized(proxy) {
        val previousRoute = proxy.route
        val nextRoute = TunnelRoute(tabId, tunnelPrefix, token, allHosts)
        val config = try {
          // Chromium hands a SOCKS5 proxy the host name unresolved (its bare socks:// is SOCKS5 too), so
          // names only the server's network knows are never looked up on the phone.
          val rules = ProxyConfig.Builder().addProxyRule("socks5://127.0.0.1:${proxy.start()}")
          if (allHosts) {
            // Chromium's implicit "<-loopback>" bypass would otherwise send localhost pages to the phone itself.
            rules.removeImplicitRules().apply { directHosts.forEach { addBypassRule(it) } }.build()
          } else {
            // No removeImplicitRules() here: its "<-loopback>" rule evaluates to "exclude" for loopback
            // URLs, and in reverse-bypass mode Chromium's ProxyHostMatchingRules::Matches turns an
            // exclude into a direct connection, so localhost would skip the proxy. The explicit rules
            // already name every loopback host, and explicit matches are checked before the implicit ones.
            rules.apply { LOOPBACK_RULES.forEach { addBypassRule(it) } }.setReverseBypassEnabled(true).build()
          }
        } catch (t: Throwable) {
          if (activeTabId == tabId) {
            suspendedRoute = null
            proxy.route = null
            proxy.dropConnections()
          } else if (activeTabId == null && !proxyOverrideInstalled && proxy.route == null) {
            proxy.stop()
          }
          promise.reject("PROXY_OVERRIDE_FAILED", t.message ?: "Failed to configure WebView proxy override", t)
          return@AsyncFunction
        }
        activeTabId = tabId
        suspendedRoute = null
        proxy.route = nextRoute
        if (previousRoute != null && previousRoute != nextRoute) {
          proxy.dropConnections()
        }
        main.post {
          try {
            ProxyController.getInstance().setProxyOverride(config, Runnable::run) {
              promise.resolve(true)
            }
            synchronized(proxy) {
              if (activeTabId == tabId) {
                proxyOverrideInstalled = true
              }
            }
          } catch (t: Throwable) {
            synchronized(proxy) {
              if (proxy.route === nextRoute && activeTabId == tabId) {
                suspendedRoute = null
                proxy.route = null
                if (proxyOverrideInstalled) {
                  // Keep activeTabId and the local listener alive fail-closed so releaseAsync/OnDestroy
                  // still clears the previously installed process-wide ProxyController override.
                  proxy.dropConnections()
                } else {
                  activeTabId = null
                  proxy.stop()
                }
              }
            }
            promise.reject("PROXY_OVERRIDE_FAILED", t.message ?: "Failed to set WebView proxy override", t)
          }
        }
      }
    }

    AsyncFunction("suspendAsync") { tabId: String, promise: Promise ->
      // Keep the proxy override and local listener installed while rejecting connects (route = null),
      // so a mounted WebView cannot fall through directly to the phone's own localhost during disconnect
      // or server re-validation.
      synchronized(proxy) {
        if (activeTabId == tabId) {
          suspendedRoute = null
          proxy.route = null
          proxy.dropConnections()
        }
      }
      promise.resolve(null)
    }

    AsyncFunction("releaseAsync") { tabId: String, promise: Promise ->
      synchronized(proxy) {
        if (activeTabId != tabId) {
          promise.resolve(null)
          return@AsyncFunction
        }
        activeTabId = null
        proxyOverrideInstalled = false
        suspendedRoute = null
        proxy.route = null
        proxy.stop()
        main.post {
          try {
            ProxyController.getInstance().clearProxyOverride(Runnable::run) { promise.resolve(null) }
          } catch (_: Throwable) {
            promise.resolve(null)
          }
        }
      }
    }

    OnActivityEntersBackground {
      // Drop open tunnels while keeping the proxy override and listener installed (fail-closed) so
      // backgrounded WebViews release server tunnel slots and cannot leak to phone localhost.
      synchronized(proxy) {
        if (proxy.route != null) {
          suspendedRoute = proxy.route
          proxy.route = null
          proxy.dropConnections()
        }
      }
    }

    OnActivityEntersForeground {
      synchronized(proxy) {
        val resume = suspendedRoute
        suspendedRoute = null
        if (resume != null && activeTabId == resume.tabId && proxy.route == null) {
          proxy.route = resume
        }
      }
    }

    OnDestroy {
      val hadRoute = synchronized(proxy) {
        val active = activeTabId != null || proxy.route != null || proxyOverrideInstalled
        activeTabId = null
        proxyOverrideInstalled = false
        suspendedRoute = null
        proxy.route = null
        proxy.shutdown()
        active
      }
      if (hadRoute && WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
        main.post {
          try {
            ProxyController.getInstance().clearProxyOverride(Runnable::run) {}
          } catch (_: Throwable) {
          }
        }
      }
    }
  }
}
