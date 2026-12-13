import Foundation

/// Generates the `WKUserScript` injected at `.atDocumentStart` into `WKWebView` so the
/// existing React 19 renderer (`electron/out/renderer/`) runs unmodified with 100% `window.agentsDock`
/// API compatibility, live SSE event delivery, and a sandboxed `<webview>` custom element shim.
enum PreloadBridgeScript {
    static func make(
        port: UInt16,
        bridgeToken: String,
        smokeTest: Bool,
        initialWebStorage: [String: String] = [:]
    ) -> String {
        let escapedToken = bridgeToken.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"")
        let smokeFlag = smokeTest ? "true" : "false"
        let initialStorageJSON: String = {
            guard !initialWebStorage.isEmpty,
                  let data = try? JSONSerialization.data(withJSONObject: initialWebStorage, options: [.sortedKeys]),
                  let raw = String(data: data, encoding: .utf8) else {
                return "{}"
            }
            return raw
                .replacingOccurrences(of: "<", with: "\\u003c")
                .replacingOccurrences(of: "\u{2028}", with: "\\u2028")
                .replacingOccurrences(of: "\u{2029}", with: "\\u2029")
        }()
        return """
        (function() {
          if (window.agentsDock) return;
          const BRIDGE_BASE = "http://127.0.0.1:\(port)";
          const BRIDGE_TOKEN = "\(escapedToken)";
          const SMOKE_TEST = \(smokeFlag);

          // Persist window.localStorage across random ephemeral bridge ports by hydrating once
          // per page session from userDataDir/web_storage.json and mirroring writes back to Swift.
          try {
            const initialStorage = \(initialStorageJSON);
            if (window.localStorage) {
              const storageProto = (typeof Storage !== 'undefined' && Storage.prototype)
                ? Storage.prototype
                : Object.getPrototypeOf(window.localStorage);
              const origSet = storageProto && typeof storageProto.setItem === 'function' ? storageProto.setItem : null;
              const origRemove = storageProto && typeof storageProto.removeItem === 'function' ? storageProto.removeItem : null;
              const origClear = storageProto && typeof storageProto.clear === 'function' ? storageProto.clear : null;
              const hydratedKey = '__agentsdock_web_storage_hydrated__';
              const alreadyHydrated = Boolean(window.sessionStorage && window.sessionStorage.getItem(hydratedKey) === '1');
              if (!alreadyHydrated && initialStorage && typeof initialStorage === 'object' && origSet) {
                for (const [k, v] of Object.entries(initialStorage)) {
                  if (typeof v === 'string') origSet.call(window.localStorage, k, v);
                }
                if (window.sessionStorage) window.sessionStorage.setItem(hydratedKey, '1');
              }
              const postStorage = (channel, args) => {
                try {
                  if (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.agentsdockNative) {
                    window.webkit.messageHandlers.agentsdockNative.postMessage({ id: 0, channel, args });
                  }
                } catch (_) {}
              };
              if (storageProto && origSet && !storageProto.__agentsdockPatched) {
                storageProto.__agentsdockPatched = true;
                storageProto.setItem = function(key, value) {
                  origSet.call(this, key, value);
                  if (this === window.localStorage) postStorage('native:web-storage:set', [String(key), String(value)]);
                };
                if (origRemove) {
                  storageProto.removeItem = function(key) {
                    origRemove.call(this, key);
                    if (this === window.localStorage) postStorage('native:web-storage:remove', [String(key)]);
                  };
                }
                if (origClear) {
                  storageProto.clear = function() {
                    origClear.call(this);
                    if (this === window.localStorage) postStorage('native:web-storage:clear', []);
                  };
                }
              }
            }
          } catch (_) {}

          // Forward console errors and uncaught exceptions in smoke/diagnostic mode.
          if (SMOKE_TEST) {
            window.__agentsDockErrors = [];
            const origErr = console.error.bind(console);
            console.error = (...args) => {
              try { window.__agentsDockErrors.push(args.map(a => String(a)).join(' ')); } catch (_) {}
              origErr(...args);
            };
            window.addEventListener('error', (e) => {
              window.__agentsDockErrors.push('window.error: ' + (e.message || String(e.error || e)));
            });
            window.addEventListener('unhandledrejection', (e) => {
              window.__agentsDockErrors.push('unhandledrejection: ' + String(e.reason));
            });
          }

          // Native Swift RPC bridge over WKScriptMessageHandler ("agentsdockNative").
          let nextNativeId = 1;
          const nativePending = new Map();
          window.__agentsDockNativeResolve = function(id, ok, result, error) {
            const p = nativePending.get(id);
            if (!p) return;
            nativePending.delete(id);
            if (ok) p.resolve(result);
            else p.reject(new Error(error || 'Native call failed'));
          };

          function invokeNative(channel, ...args) {
            return new Promise((resolve, reject) => {
              const id = nextNativeId++;
              nativePending.set(id, { resolve, reject });
              try {
                window.webkit.messageHandlers.agentsdockNative.postMessage({ id, channel, args });
              } catch (err) {
                nativePending.delete(id);
                reject(err);
              }
            });
          }

          function ipcTimeoutMs(channel) {
            if (
              channel === 'timeline:open'
              || channel === 'timeline:older'
              || channel === 'timeline:historical-older'
              || channel === 'timeline:around'
              || channel === 'sessions:list'
              || channel === 'sessions:get'
            ) {
              return 45000;
            }
            if (
              channel === 'hub:restart-local-server'
              || channel === 'hub:start-local-server'
              || channel === 'servers:restart'
            ) {
              // Matches desktop-host 45 min cargo rebuild/restart window with headroom.
              return 3000000;
            }
            if (
              channel === 'remote-servers:deploy'
              || channel === 'remote-servers:redeploy'
              || channel === 'remote-servers:move'
              || channel === 'remote-servers:update-all'
              || channel === 'remote-servers:follow-running-job'
              || channel === 'server-setup:run'
            ) {
              // Matches desktop-host 30 min deploy/update-all window with headroom.
              return 2100000;
            }
            if (channel === 'servers:update-cli') {
              // Matches desktop-host 11 min CLI_UPDATE_TIMEOUT with headroom.
              return 720000;
            }
            if (
              channel.startsWith('files:upload')
              || channel.startsWith('files:download')
              || channel.startsWith('remote-servers:')
              || channel.startsWith('runtime:')
              || channel.startsWith('turns:')
              || channel.startsWith('side-questions:')
              || channel.startsWith('team-hub:')
            ) {
              return 900000;
            }
            return 120000;
          }

          async function invoke(channel, ...args) {
            const timeoutMs = ipcTimeoutMs(channel);
            const hasAbort = typeof AbortController === 'function';
            const controller = hasAbort ? new AbortController() : null;
            let timer = null;
            let timedOut = false;
            const timeoutPromise = new Promise((_, reject) => {
              timer = setTimeout(() => {
                timedOut = true;
                if (controller) {
                  try { controller.abort(); } catch (_) {}
                }
                reject(new Error('IPC timed out (' + timeoutMs + 'ms): ' + channel));
              }, timeoutMs);
            });
            try {
              const fetchOpts = {
                method: 'POST',
                headers: {
                  'Content-Type': 'application/json',
                  'X-AgentsDock-Bridge-Token': BRIDGE_TOKEN,
                },
                body: JSON.stringify({ channel, args }),
              };
              if (controller) fetchOpts.signal = controller.signal;
              const resp = await Promise.race([
                fetch(BRIDGE_BASE + '/__bridge/ipc', fetchOpts),
                timeoutPromise,
              ]);
              if (!resp.ok) {
                let errText = '';
                try { errText = typeof resp.text === 'function' ? await resp.text() : ''; } catch (_) {}
                let parsedErr = null;
                if (errText) {
                  try {
                    const parsed = JSON.parse(errText);
                    if (parsed && typeof parsed.error === 'string' && parsed.error.trim()) {
                      parsedErr = parsed.error.trim();
                    }
                  } catch (_) {}
                }
                throw new Error(parsedErr || errText.trim() || (`IPC failed (${resp.status}): ` + channel));
              }
              const data = await resp.json();
              if (!data || !data.ok) {
                throw new Error((data && data.error) || ('IPC failed: ' + channel));
              }
              return data.result;
            } catch (err) {
              if (timedOut) {
                throw new Error('IPC timed out (' + timeoutMs + 'ms): ' + channel);
              }
              throw err;
            } finally {
              if (timer != null && typeof clearTimeout === 'function') {
                clearTimeout(timer);
              }
            }
          }

          function safeDecodeURIComponent(value) {
            try {
              return decodeURIComponent(value);
            } catch (_) {
              return value;
            }
          }

          function bytesToBase64(input) {
            const bytes = input instanceof Uint8Array
              ? input
              : input instanceof ArrayBuffer
                ? new Uint8Array(input)
                : ArrayBuffer.isView(input)
                  ? new Uint8Array(input.buffer, input.byteOffset, input.byteLength)
                  : new Uint8Array(input || []);
            if (typeof btoa === 'function') {
              const CHUNK = 0x8000;
              let binary = '';
              for (let i = 0; i < bytes.length; i += CHUNK) {
                const slice = bytes.subarray(i, Math.min(i + CHUNK, bytes.length));
                binary += String.fromCharCode.apply(null, slice);
              }
              return btoa(binary);
            }
            const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
            let out = '';
            for (let i = 0; i < bytes.length; i += 3) {
              const a = bytes[i];
              const hasB = i + 1 < bytes.length;
              const hasC = i + 2 < bytes.length;
              const b = hasB ? bytes[i + 1] : 0;
              const c = hasC ? bytes[i + 2] : 0;
              const n = (a << 16) | (b << 8) | c;
              out += alphabet[(n >> 18) & 63]
                + alphabet[(n >> 12) & 63]
                + (hasB ? alphabet[(n >> 6) & 63] : '=')
                + (hasC ? alphabet[n & 63] : '=');
            }
            return out;
          }

          function send(channel, ...args) {
            void invoke(channel, ...args).catch(() => {});
          }

          // Live Server-Sent Events bus -> window.agentsDock.events.on(...)
          const listeners = new Map();
          function emitLocal(name, payload) {
            const set = listeners.get(name);
            if (!set) return;
            for (const fn of Array.from(set)) {
              try { fn(payload); } catch (_) {}
            }
          }
          window.__agentsDockEmitEvent = emitLocal;

          let eventsRetryMs = 1500;
          let eventsRetryTimer = null;
          let eventsClosing = false;
          let activeEventSource = null;

          function scheduleEventReconnect() {
            if (eventsClosing || eventsRetryTimer !== null) return;
            const delay = eventsRetryMs;
            eventsRetryMs = Math.min(eventsRetryMs * 2, 30000);
            eventsRetryTimer = setTimeout(() => {
              eventsRetryTimer = null;
              connectEvents();
            }, delay);
          }

          function connectEvents() {
            if (eventsClosing) return;
            try {
              const es = new EventSource(BRIDGE_BASE + '/__bridge/events?bridge_token=' + encodeURIComponent(BRIDGE_TOKEN));
              activeEventSource = es;
              es.onopen = () => {
                eventsRetryMs = 1500;
              };
              es.onmessage = (ev) => {
                eventsRetryMs = 1500;
                try {
                  const parsed = JSON.parse(ev.data);
                  if (parsed && typeof parsed.name === 'string') emitLocal(parsed.name, parsed.payload);
                } catch (_) {}
              };
              es.onerror = () => {
                if (activeEventSource === es) activeEventSource = null;
                try { es.close(); } catch (_) {}
                scheduleEventReconnect();
              };
            } catch (_) {
              scheduleEventReconnect();
            }
          }
          document.addEventListener('visibilitychange', () => {
            if (document.visibilityState === 'visible' && !eventsClosing && !activeEventSource && eventsRetryTimer !== null) {
              clearTimeout(eventsRetryTimer);
              eventsRetryTimer = null;
              eventsRetryMs = 1500;
              connectEvents();
            }
          });
          window.addEventListener('beforeunload', () => {
            eventsClosing = true;
            if (eventsRetryTimer !== null) {
              clearTimeout(eventsRetryTimer);
              eventsRetryTimer = null;
            }
            if (activeEventSource) {
              try { activeEventSource.close(); } catch (_) {}
              activeEventSource = null;
            }
          });
          setTimeout(connectEvents, 0);

          const enc = (s) => encodeURIComponent(String(s ?? ''));
          const buildMediaURL = (profileId, profileGeneration, sessionId, fileId) =>
            `agentsdock-media://file/${enc(profileId)}/${profileGeneration}/${enc(sessionId)}/${enc(fileId)}`;
          const buildWorkspaceMediaURL = (profileId, profileGeneration, sessionId, path) =>
            `agentsdock-media://workspace/${enc(profileId)}/${profileGeneration}/${enc(sessionId)}/${enc(path)}`;
          const buildAbsoluteMediaURL = (profileId, profileGeneration, sessionId, path) =>
            `agentsdock-media://absolute/${enc(profileId)}/${profileGeneration}/${enc(sessionId)}/${enc(path)}`;

          async function isActiveServerLocal() {
            try {
              const active = await invoke('servers:get-active');
              const raw = active && active.serverUrl ? String(active.serverUrl).trim() : '';
              if (!raw || active.sshHost) return false;
              const u = new URL(raw);
              const h = (u.hostname || '').toLowerCase();
              const isLoop = h === '127.0.0.1' || h === 'localhost' || h === '::1' || h === '[::1]';
              const pathname = (u.pathname || '/').replace(/\\/+$/, '');
              return isLoop && pathname === '';
            } catch (_) {
              return false;
            }
          }

          // Polyfill Electron's <webview> tag cleanly in WebKit for BrowserSurface.tsx
          // without violating CustomElementRegistry's hyphen requirement. Remote URLs are
          // bound to a per-surface dedicated loopback origin (`127.0.0.1:<port>`) backed by
          // QUIC MuxTunnel / Hub port-tunnel so POST/Cookies/SSE/WebSocket HMR/relative assets work natively.
          const preparedBrowserSurfaces = new Map();
          async function resolveProxiedUrl(partition, rawUrl) {
            const urlStr = String(rawUrl || '');
            const info = partition ? preparedBrowserSurfaces.get(partition) : null;
            if (!info) return urlStr;
            try {
              const u = new URL(urlStr);
              if (u.protocol !== 'http:' && u.protocol !== 'https:') return urlStr;
              const h = (u.hostname || '').toLowerCase();
              const isLoop = h === 'localhost' || h === '127.0.0.1' || h === '::1' || h === '[::1]' || h.endsWith('.localhost');
              if (isLoop && info.surfaceId && u.protocol === 'http:') {
                const port = Number(u.port || 80);
                try {
                  const origin = await invoke('surfaces:browser:resolve-origin', info.surfaceId, h, port);
                  if (origin && origin.origin) {
                    return origin.origin + u.pathname + u.search + u.hash;
                  }
                } catch (_) {}
              }
              if (isLoop && info.bridgeProxyPrefix) {
                return BRIDGE_BASE + info.bridgeProxyPrefix
                  + '?bridge_token=' + encodeURIComponent(BRIDGE_TOKEN)
                  + '&target=' + encodeURIComponent(urlStr);
              }
            } catch (_) {}
            return urlStr;
          }
          function makeWebviewEvent(type, props) {
            let ev;
            if (typeof CustomEvent === 'function') {
              ev = new CustomEvent(type, { detail: props || {} });
            } else {
              ev = { type, detail: props || {} };
            }
            if (props && typeof props === 'object') {
              for (const k of Object.keys(props)) {
                try {
                  Object.defineProperty(ev, k, { value: props[k], enumerable: true, configurable: true });
                } catch (_) {
                  try { ev[k] = props[k]; } catch (_) {}
                }
              }
            }
            return ev;
          }
          function dispatchWebviewEvent(el, type, props) {
            if (!el || typeof el.dispatchEvent !== 'function') return;
            try { el.dispatchEvent(makeWebviewEvent(type, props)); } catch (_) {}
          }
          function upgradeWebviewElement(el) {
            if (!el || el.__agentsDockWebviewUpgraded) return;
            el.__agentsDockWebviewUpgraded = true;
            el.__url = el.getAttribute('src') || 'about:blank';
            el.__loadSeq = 0;
            el.style.display = 'flex';
            el.style.width = '100%';
            el.style.height = '100%';
            const f = document.createElement('iframe');
            f.style.border = '0';
            f.style.width = '100%';
            f.style.height = '100%';
            f.style.flex = '1';
            f.setAttribute('sandbox', 'allow-scripts allow-same-origin allow-forms allow-popups');
            const emitLoadLifecycle = () => {
              const currentUrl = el.__url || 'about:blank';
              dispatchWebviewEvent(el, 'did-stop-loading', {});
              dispatchWebviewEvent(el, 'dom-ready', {});
              dispatchWebviewEvent(el, 'did-navigate', { url: currentUrl, isMainFrame: true });
              try {
                const title = f.contentDocument && typeof f.contentDocument.title === 'string'
                  ? f.contentDocument.title.trim()
                  : '';
                if (title) dispatchWebviewEvent(el, 'page-title-updated', { title });
              } catch (_) {}
            };
            if (typeof f.addEventListener === 'function') {
              f.addEventListener('load', emitLoadLifecycle);
            }
            el.appendChild(f);
            el.getURL = () => el.__url || el.getAttribute('src') || 'about:blank';
            el.loadURL = async (url) => {
              const targetUrl = String(url || '').trim() || 'about:blank';
              el.__url = targetUrl;
              const seq = ++el.__loadSeq;
              const part = el.getAttribute('partition') || '';
              dispatchWebviewEvent(el, 'did-start-loading', {});
              const resolved = await resolveProxiedUrl(part, targetUrl);
              if (el.__loadSeq !== seq) return;
              f.src = resolved;
              dispatchWebviewEvent(el, 'dom-ready', {});
              dispatchWebviewEvent(el, 'did-navigate', { url: targetUrl, isMainFrame: true });
            };
            el.reload = () => { if (el.__url) void el.loadURL(el.__url); };
            el.stop = () => { dispatchWebviewEvent(el, 'did-stop-loading', {}); };
            el.goBack = () => { try { f.contentWindow?.history.back(); } catch (_) {} };
            el.goForward = () => { try { f.contentWindow?.history.forward(); } catch (_) {} };
            el.canGoBack = () => false;
            el.canGoForward = () => false;
            const s = el.getAttribute('src');
            if (s) void el.loadURL(s);
          }
          function installWebviewObserver() {
            try {
              if (document.querySelectorAll) {
                document.querySelectorAll('webview').forEach(upgradeWebviewElement);
              }
              if (typeof MutationObserver === 'function') {
                const obs = new MutationObserver((muts) => {
                  for (const m of muts) {
                    for (const n of m.addedNodes) {
                      if (n && n.nodeType === 1) {
                        if (n.tagName === 'WEBVIEW') upgradeWebviewElement(n);
                        else if (n.querySelectorAll) n.querySelectorAll('webview').forEach(upgradeWebviewElement);
                      }
                    }
                  }
                });
                obs.observe(document.documentElement, { childList: true, subtree: true });
              }
            } catch (_) {}
          }
          if (document.readyState && document.readyState !== 'loading') {
            installWebviewObserver();
          } else {
            window.addEventListener('DOMContentLoaded', installWebviewObserver);
          }

          let activePasteChangeCountPromise = null;
          if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
            document.addEventListener('paste', () => {
              const action = window.__agentsDockPasteAction;
              window.__agentsDockPasteAction = null;
              const snapshotPromise = action
                ? invokeNative('files:clipboard-change-count', action).catch(() => null)
                : Promise.resolve(null);
              activePasteChangeCountPromise = snapshotPromise;
              // A microtask can run between native capture and the React paste handler.
              setTimeout(() => {
                if (activePasteChangeCountPromise === snapshotPromise) {
                  activePasteChangeCountPromise = null;
                }
              }, 0);
            }, true);
          }

          window.agentsDock = {
            workspaceGit: {
              status: (scope, sessionId) => invoke('workspace-git:status', scope, sessionId),
              diff: (scope, sessionId, path, view) => invoke('workspace-git:diff', scope, sessionId, path, view),
              conflict: (scope, sessionId, path) => invoke('workspace-git:conflict', scope, sessionId, path),
              refs: (scope, sessionId) => invoke('workspace-git:refs', scope, sessionId),
              compare: (scope, sessionId, base, target) => invoke('workspace-git:compare', scope, sessionId, base, target),
              compareDiff: (scope, sessionId, base, target, path) => invoke('workspace-git:compare-diff', scope, sessionId, base, target, path),
              action: (scope, sessionId, input) => invoke('workspace-git:action', scope, sessionId, input),
            },
            backgroundActivity: {
              list: (scope, sessionId) => invoke('background-activity:list', scope, sessionId),
              stop: (scope, sessionId, id) => invoke('background-activity:stop', scope, sessionId, id),
            },
            sideQuestions: {
              read: (scope, sessionId) => invoke('side-chat:read', scope, sessionId),
              submit: (scope, sessionId, input) => invoke('side-chat:submit', scope, sessionId, input),
              stop: (scope, sessionId, requestId) => invoke('side-chat:stop', scope, sessionId, requestId),
              clear: (scope, sessionId, sideChatId) => invoke('side-chat:clear', scope, sessionId, sideChatId),
              rewind: (scope, sessionId, input) => invoke('side-chat:rewind', scope, sessionId, input),
              ask: (scope, sessionId, input) => invoke('side-questions:ask', scope, sessionId, input),
              cancel: (scope, sessionId, requestId) => invoke('side-questions:cancel', scope, sessionId, requestId),
              close: (scope, sessionId, sideChatId) => invoke('side-questions:close', scope, sessionId, sideChatId),
            },
            chatShares: {
              preview: (scope, sessionId) => invoke('chat-shares:preview', scope, sessionId),
              list: (scope, sessionId, mode) => invoke('chat-shares:list', scope, sessionId, mode),
              create: (scope, sessionId, input) => invoke('chat-shares:create', scope, sessionId, input),
              revoke: (scope, sessionId, mode, shareId) => invoke('chat-shares:revoke', scope, sessionId, mode, shareId),
            },
            mailHints: {
              acknowledgePage: input => invoke('team:mail-hints:acknowledge-page', input),
              acknowledgeBulletinRefresh: input => invoke('team:mail-hints:acknowledge-bulletin', input),
            },
            bootstrap: () => invoke('app:bootstrap'),
            language: {
              get: () => invoke('language:get'),
              set: preference => invoke('language:set', preference),
            },
            teamHub: new Proxy({}, {
              get(_target, prop) {
                const key = String(prop);
                const pickTeamSecret = async (purpose) => {
                  const picked = await invokeNative('native:pick-team-secret', purpose);
                  const handle = typeof picked === 'string'
                    ? picked.trim()
                    : (picked && typeof picked.secretHandle === 'string' ? picked.secretHandle.trim() : '');
                  if (!handle) {
                    throw new Error('Secret file selection was canceled.');
                  }
                  return handle;
                };
                if (key === 'join') {
                  return async (input) => {
                    const payload = (input && typeof input === 'object') ? Object.assign({}, input) : {};
                    const hasSecret = Boolean(
                      (typeof payload.token === 'string' && payload.token.trim())
                      || (typeof payload.invitationToken === 'string' && payload.invitationToken.trim())
                      || (typeof payload.invitation_token === 'string' && payload.invitation_token.trim())
                      || (typeof payload.secretHandle === 'string' && payload.secretHandle.trim())
                      || (typeof payload.secret_handle === 'string' && payload.secret_handle.trim())
                    );
                    if (!hasSecret) {
                      payload.secretHandle = await pickTeamSecret('invitation_token');
                    }
                    return invoke('team-hub:join', payload);
                  };
                }
                if (key === 'acceptInvitation') {
                  return async (input, extra) => {
                    const payload = (input && typeof input === 'object') ? Object.assign({}, input) : {};
                    const extraObj = (extra && typeof extra === 'object') ? extra : null;
                    const hasSecret = Boolean(
                      (typeof payload.token === 'string' && payload.token.trim())
                      || (typeof payload.invitationToken === 'string' && payload.invitationToken.trim())
                      || (typeof payload.invitation_token === 'string' && payload.invitation_token.trim())
                      || (typeof payload.secretHandle === 'string' && payload.secretHandle.trim())
                      || (typeof payload.secret_handle === 'string' && payload.secret_handle.trim())
                      || (extraObj && typeof extraObj.token === 'string' && extraObj.token.trim())
                      || (extraObj && typeof extraObj.invitationToken === 'string' && extraObj.invitationToken.trim())
                      || (extraObj && typeof extraObj.invitation_token === 'string' && extraObj.invitation_token.trim())
                      || (extraObj && typeof extraObj.secretHandle === 'string' && extraObj.secretHandle.trim())
                      || (extraObj && typeof extraObj.secret_handle === 'string' && extraObj.secret_handle.trim())
                      || (typeof extra === 'string' && extra.trim())
                    );
                    if (!hasSecret) {
                      payload.secretHandle = await pickTeamSecret('invitation_token');
                    }
                    return extra !== undefined
                      ? invoke('team-hub:invitation:accept', payload, extra)
                      : invoke('team-hub:invitation:accept', payload);
                  };
                }
                if (key === 'recoverDevice') {
                  return async (input) => {
                    const payload = (input && typeof input === 'object') ? Object.assign({}, input) : {};
                    const hasSecret = Boolean(
                      (typeof payload.proof === 'string' && payload.proof.trim())
                      || (typeof payload.recoveryProof === 'string' && payload.recoveryProof.trim())
                      || (typeof payload.recovery_proof === 'string' && payload.recovery_proof.trim())
                      || (typeof payload.deviceRecoveryProof === 'string' && payload.deviceRecoveryProof.trim())
                      || (typeof payload.secretHandle === 'string' && payload.secretHandle.trim())
                      || (typeof payload.secret_handle === 'string' && payload.secret_handle.trim())
                    );
                    if (!hasSecret) {
                      payload.secretHandle = await pickTeamSecret('device_recovery_proof');
                    }
                    return invoke('team-hub:device-recover', payload);
                  };
                }
                const map = {
                  status: 'team-hub:status',
                  connect: 'team-hub:connect',
                  configureServerRole: 'team-hub:server-role:configure',
                  bootstrap: 'team-hub:bootstrap',
                  join: 'team-hub:join',
                  acceptInvitation: 'team-hub:invitation:accept',
                  recoverDevice: 'team-hub:device-recover',
                  refresh: 'team-hub:refresh',
                  logout: 'team-hub:logout',
                  disconnect: 'team-hub:disconnect',
                  forgetBinding: 'team-hub:binding:forget',
                  workspace: 'team-hub:workspace',
                  team: 'team-hub:team',
                  deviceSessions: 'team-hub:device-sessions',
                  revokeDeviceSession: 'team-hub:device-session:revoke',
                  members: 'team-hub:members',
                  invitations: 'team-hub:invitations',
                  revokeInvitation: 'team-hub:invitation:revoke',
                  updateMember: 'team-hub:member:update',
                  createInvitation: 'team-hub:invitation:create',
                  createNodeEnrollment: 'team-hub:node-enrollment:create',
                  createChannel: 'team-hub:channel:create',
                  createDirect: 'team-hub:direct:create',
                  messages: 'team-hub:messages',
                  postMessage: 'team-hub:message:post',
                  networkCapabilities: 'team-hub:network:capabilities',
                  network: 'team-hub:network:get',
                  renameNetworkServer: 'team-hub:network:server:rename',
                  registerNetworkAgent: 'team-hub:network:agent:register',
                  bulletin: 'team-hub:network:bulletin:list',
                  postBulletin: 'team-hub:network:bulletin:post',
                  deleteNetworkBulletin: 'team-hub:network:bulletin:delete',
                  networkDeletions: 'team-hub:network:deletions:list',
                  mailbox: 'team-hub:network:mailbox:list',
                  sendMailbox: 'team-hub:network:mailbox:send',
                  networkItem: 'team-hub:network:item:get',
                  recordDeliveryReceipt: 'team-hub:network:delivery:receipt',
                  createPassiveRequest: 'team-hub:network:request:create',
                  passiveRequest: 'team-hub:network:request:get',
                  replyPassiveRequest: 'team-hub:network:request:reply',
                  teamMessagesCapabilities: 'team-hub:network:messages:capabilities',
                  teamMessages: 'team-hub:network:messages:list',
                  teamMessage: 'team-hub:network:message:get',
                  teamMessageThread: 'team-hub:network:message:thread',
                  createTeamMessage: 'team-hub:network:message:create',
                  recordTeamMessageReceipt: 'team-hub:network:message:receipt',
                  setTeamMessageMailboxState: 'team-hub:network:message:mailbox-state',
                  deleteTeamMessage: 'team-hub:network:message:delete',
                  reviseTeamMessage: 'team-hub:network:message:revise',
                  dismissTeamMessage: 'team-hub:network:message:dismiss',
                  teamMessageHistory: 'team-hub:network:message:history',
                  declareTeamAttachment: 'team-hub:network:attachment:declare',
                  uploadTeamAttachment: 'team-hub:network:attachment:upload',
                  teamAttachment: 'team-hub:network:attachment:get',
                  cacheTeamAttachment: 'team-hub:network:attachment:cache',
                  teamSkills: 'team-hub:network:skills:list',
                  teamSkill: 'team-hub:network:skill:get',
                  teamSkillVersions: 'team-hub:network:skill:versions',
                  teamSkillVersion: 'team-hub:network:skill:version:get',
                  pinTeamSkill: 'team-hub:network:skill:pin',
                  archiveTeamSkill: 'team-hub:network:skill:archive',
                  dispatchAvailability: 'team-hub:dispatch:availability',
                  securePeerStatus: 'team-hub:secure-peer:status',
                  configureSecurePeerHost: 'team-hub:secure-peer:host',
                  requestSecurePeerPairing: 'team-hub:secure-peer:request',
                  waitForSecurePeerPairingCompletion: 'team-hub:secure-peer:completion-wait',
                  stopSecurePeerPairingCompletionWait: 'team-hub:secure-peer:completion-stop',
                  refreshSecurePeerPairing: 'team-hub:secure-peer:refresh',
                  cancelSecurePeerPairing: 'team-hub:secure-peer:cancel',
                  activateSecurePeerPairing: 'team-hub:secure-peer:activate',
                  deactivateSecurePeerConnection: 'team-hub:secure-peer:connection:deactivate',
                  forgetSecurePeerConnection: 'team-hub:secure-peer:connection:forget',
                  updateSecurePeerConnectionEndpoint: 'team-hub:secure-peer:connection:endpoint',
                  securePeers: 'team-hub:secure-peer:list',
                  approveSecurePeerPairing: 'team-hub:secure-peer:approve',
                  rejectSecurePeerPairing: 'team-hub:secure-peer:reject',
                  revokeSecurePeer: 'team-hub:secure-peer:revoke',
                  publishSecurePeerRoute: 'team-hub:secure-peer:route:publish',
                  revokeSecurePeerRoute: 'team-hub:secure-peer:route:revoke',
                };
                const ch = map[String(prop)];
                return (...args) => invoke(ch || ('team-hub:' + String(prop)), ...args);
              }
            }),
            updates: {
              status: () => invoke('updates:status'),
              check: () => invoke('updates:check'),
              install: () => invoke('updates:install'),
              cancel: () => invoke('updates:cancel'),
              retryServers: profileId => invoke('updates:retry-servers', profileId),
              setTrack: track => invoke('updates:set-track', track),
            },
            servers: {
              list: () => invoke('servers:list'),
              getActive: () => invoke('servers:get-active'),
              update: (profileId, patch) => invoke('servers:update', profileId, patch),
              updateAndSwitch: (profileId, patch) => invoke('servers:update-and-switch', profileId, patch),
              remove: profileId => invoke('servers:remove', profileId),
              reorder: profileIds => invoke('servers:reorder', profileIds),
              switch: (profileId, force) => invoke('servers:switch', profileId, force),
              updateCli: (profileId, backend) => invoke('servers:update-cli', profileId, backend),
              refresh: (profileId, profileGeneration) => invoke('servers:refresh', profileId, profileGeneration),
              restartStatus: scope => invoke('servers:restart-status', scope),
              restart: (scope, expectedServerInstanceId, forceConfirmation) => (
                forceConfirmation !== undefined
                  ? invoke('servers:restart', scope, expectedServerInstanceId, forceConfirmation)
                  : invoke('servers:restart', scope, expectedServerInstanceId)
              ),
            },
            serverUpdates: {
              status: () => invoke('server-updates:status'),
              check: track => invoke('server-updates:check', track),
              start: (version, track, whenIdle) => invoke('server-updates:start', version, track, whenIdle),
              cancel: scheduleId => invoke('server-updates:cancel', scheduleId),
            },
            setup: {
              capabilities: () => invoke('server-setup:capabilities'),
              run: input => invoke('server-setup:run', input),
              cancel: () => invoke('server-setup:cancel'),
              diagnostics: () => invoke('server-setup:diagnostics'),
              openLog: () => invoke('server-setup:open-log'),
            },
            remoteServers: {
              deploy: input => invoke('remote-servers:deploy', input),
              cancel: () => invoke('remote-servers:cancel'),
              remove: profileId => invoke('remote-servers:remove', profileId),
              setHidden: (profileId, hidden) => invoke('remote-servers:set-hidden', profileId, hidden),
              rename: (profileId, name) => invoke('remote-servers:rename', profileId, name),
              move: (profileId, input) => invoke('remote-servers:move', profileId, input),
              redeploy: (profileId, force) => invoke('remote-servers:redeploy', profileId, force),
              updateAll: force => invoke('remote-servers:update-all', force),
              followRunningJob: () => invoke('remote-servers:follow-running-job'),
              getDelegatedHub: () => invoke('remote-servers:delegated-hub:get'),
              setDelegatedHub: (profileId, options) => invoke('remote-servers:delegated-hub:set', profileId, options),
              clearDelegatedHub: () => invoke('remote-servers:delegated-hub:clear'),
              syncDelegatedHubAuth: profileId => invoke('remote-servers:delegated-hub:sync-auth', profileId),
            },
            hub: {
              adoptLocalToken: pastedToken => invoke('hub:adopt-local-token', pastedToken),
              localTokenFiles: () => invoke('hub:local-token-files'),
              pairingUrl: () => invoke('hub:pairing-url'),
              startLocalServer: () => invoke('hub:start-local-server'),
              restartLocalServer: force => invoke('hub:restart-local-server', force),
              copyToken: () => invoke('hub:copy-token').then(Boolean),
              startMirror: async input => {
                await invoke('hub:check-mirror', input);
                return invokeNative('native:change-mirror-mode', { action: 'start', input });
              },
              stopMirror: () => invokeNative('native:change-mirror-mode', { action: 'stop' }),
            },
            sessions: {
              list: () => invoke('sessions:list'),
              create: input => invoke('sessions:create', input),
              resume: input => invoke('sessions:resume', input),
              update: (sessionId, patch, expectedScope) => invoke('sessions:update', sessionId, patch, expectedScope),
              reloadProvider: sessionId => invoke('sessions:provider:reload', sessionId),
              remove: sessionId => invoke('sessions:remove', sessionId),
              fork: sessionId => invoke('sessions:fork', sessionId),
              rewind: (sessionId, toRunId, expectedLatestSeq, toSeq, options) => options !== undefined ? invoke('sessions:rewind', sessionId, toRunId, expectedLatestSeq, toSeq, options) : invoke('sessions:rewind', sessionId, toRunId, expectedLatestSeq, toSeq),
              restoreCheckpoint: (sessionId, runId, expectedRevision) => invoke('sessions:restore-checkpoint', sessionId, runId, expectedRevision),
              reorder: (sessionId, relativeTo, placement, targetFolder) => invoke('sessions:reorder', sessionId, relativeTo, placement, targetFolder),
              searchHistory: (query, limit) => invoke('sessions:search-history', query, limit),
              searchAllProfiles: (query, limit) => invoke('sessions:search-all-profiles', query, limit),
              markRead: (sessionId, seq) => invoke('sessions:read', sessionId, seq),
              markUnread: sessionId => invoke('sessions:unread', sessionId),
              interactions: sessionId => invoke('sessions:interactions', sessionId),
              resolveInteraction: (sessionId, interactionId, response) => invoke('sessions:interaction:resolve', sessionId, interactionId, response),
              acknowledgeEmergency: (sessionId, alertId) => invoke('sessions:emergency:acknowledge', sessionId, alertId),
              importHistory: (sessionId, force) => invoke('sessions:import-history', sessionId, force),
              reloadHistory: sessionId => invoke('sessions:reload-history', sessionId),
              listLocal: backend => invoke('sessions:list-local', backend),
              listWithProviderIds: () => invoke('sessions:list-with-provider-ids'),
              bulkImport: items => invoke('sessions:bulk-import', items),
              export: async (sessionId, format) => {
                const fmt = String(format || 'markdown');
                const res = await invoke('sessions:export', sessionId, fmt);
                const content = typeof res === 'string'
                  ? res
                  : (res && typeof res.content === 'string' ? res.content : null);
                if (content === null) {
                  throw new Error('Conversation export returned empty content');
                }
                const extMap = { markdown: 'md', html: 'html', jsonl: 'jsonl' };
                const ext = extMap[fmt] || 'txt';
                const filename = (res && typeof res.filename === 'string' && res.filename.trim())
                  ? res.filename.trim()
                  : `conversation.${ext}`;
                return invokeNative('native:save-text-file', content, filename, [ext]);
              },
            },
            surfaces: {
              prepareBrowser: async (surfaceId, scope) => {
                const res = await invoke('surfaces:browser:prepare', surfaceId, scope);
                const partition = (res && typeof res === 'object' && res.partition)
                  ? String(res.partition)
                  : String(res || '');
                if (partition && res && typeof res === 'object') {
                  preparedBrowserSurfaces.set(partition, res);
                }
                return partition;
              },
              list: scope => invoke('surfaces:list', scope),
              create: (input, scope) => invoke('surfaces:create', input, scope),
              update: (surfaceId, patch, scope) => invoke('surfaces:update', surfaceId, patch, scope),
              remove: (surfaceId, scope) => invoke('surfaces:remove', surfaceId, scope),
            },
            folders: {
              setOrder: (scope, order) => invoke('folders:set-order', scope, order),
            },
            providerCommands: {
              list: (sessionId, refresh) => invoke('provider-commands:list', sessionId, refresh),
            },
            timeline: {
              cached: sessionId => invoke('timeline:cached', sessionId),
              open: (sessionId, forceRemote) => invoke('timeline:open', sessionId, forceRemote),
              older: (sessionId, before, limit) => invoke('timeline:older', sessionId, before, limit),
              historicalOlder: (sessionId, before, limit) => invoke('timeline:historical-older', sessionId, before, limit),
              around: (sessionId, anchorSeq, limit) => invoke('timeline:around', sessionId, anchorSeq, limit),
              trace: (sessionId, runId, anchorSeq, after, limit) => invoke('timeline:trace', sessionId, runId, anchorSeq, after, limit),
              index: sessionId => invoke('timeline:index', sessionId),
              search: (sessionId, query, limit) => invoke('timeline:search', sessionId, query, limit),
              subscribe: (sessionId, after) => invoke('timeline:subscribe', sessionId, after),
              unsubscribe: sessionId => invoke('timeline:unsubscribe', sessionId),
              blob: sha256 => invoke('timeline:blob', sha256),
              saveViewState: (scope, state) => invoke('timeline:view-state:save', scope, state),
              getViewState: (scope, sessionId) => invoke('timeline:view-state:get', scope, sessionId),
            },
            diffs: {
              get: (sessionId, runId) => invoke('diffs:get', sessionId, runId),
            },
            turns: {
              send: input => invoke('turns:send', input),
              stop: sessionId => invoke('turns:stop', sessionId),
            },
            codex: {
              serverGoals: () => invoke('codex:server-goals:get'),
              auth: scope => invoke('codex:auth:get', scope),
              provider: scope => invoke('codex:provider:get', scope),
              providerModels: (scope, sessionId) => invoke('codex:provider:models', scope, sessionId),
              testProvider: (scope, input) => invoke('codex:provider:test', scope, input),
              testProviderModel: (scope, input) => invoke('codex:provider:test-model', scope, input),
              setProvider: (scope, input) => invoke('codex:provider:set', scope, input),
              resetProvider: scope => invoke('codex:provider:reset', scope),
              setServerGoals: enabled => invoke('codex:server-goals:set', enabled),
              serverSubagents: scope => invoke('codex:server-subagents:get', scope),
              setServerSubagents: (scope, limit) => invoke('codex:server-subagents:set', scope, limit),
              runtime: sessionId => invoke('codex:runtime', sessionId),
              loadThread: sessionId => invoke('codex:thread:load', sessionId),
              resolveInteraction: (sessionId, interactionId, response) => invoke('codex:interaction:resolve', sessionId, interactionId, response),
              goal: sessionId => invoke('codex:goal:get', sessionId),
              setGoal: (sessionId, input) => invoke('codex:goal:set', sessionId, input),
              clearGoal: sessionId => invoke('codex:goal:clear', sessionId),
              compact: sessionId => invoke('codex:compact', sessionId),
              rollback: (sessionId, input) => invoke('codex:rollback', sessionId, input),
              review: (sessionId, input) => invoke('codex:review', sessionId, input),
              shell: (sessionId, input) => invoke('codex:shell', sessionId, input),
              killWriters: sessionId => invoke('codex:kill-writers', sessionId),
              backgroundTerminals: sessionId => invoke('codex:background-terminals', sessionId),
              terminateBackgroundTerminal: (sessionId, input) => invoke('codex:background-terminal:terminate', sessionId, input),
              cleanBackgroundTerminals: (sessionId, input) => invoke('codex:background-terminals:clean', sessionId, input),
            },
            claude: {
              runtime: sessionId => invoke('claude:runtime', sessionId),
              setToken: (scope, token) => invoke('claude:token:set', scope, token),
              setGoal: (sessionId, condition) => invoke('claude:goal:set', sessionId, condition),
              clearGoal: sessionId => invoke('claude:goal:clear', sessionId),
              refreshContextUsage: sessionId => invoke('claude:context-usage:refresh', sessionId),
              compact: sessionId => invoke('claude:compact', sessionId),
              sendHeldNow: sessionId => invoke('claude:send-held-now', sessionId),
              mcp: sessionId => invoke('claude:mcp', sessionId),
              controlMcp: (sessionId, input) => invoke('claude:mcp:control', sessionId, input),
              resolveInteraction: (sessionId, interactionId, response) => invoke('claude:interaction:resolve', sessionId, interactionId, response),
            },
            gemini: {
              setGoal: (sessionId, objective) => invoke('gemini:goal:set', sessionId, objective),
              clearGoal: sessionId => invoke('gemini:goal:clear', sessionId),
            },
            cursor: {
              runtime: sessionId => invoke('cursor:runtime', sessionId),
              setGoal: (sessionId, input) => invoke('cursor:goal:set', sessionId, input),
              clearGoal: sessionId => invoke('cursor:goal:clear', sessionId),
            },
            queue: {
              list: sessionId => invoke('queue:list', sessionId),
              update: (...a) => invoke('queue:update', ...a),
              remove: (sessionId, queuedId) => invoke('queue:remove', sessionId, queuedId),
              skipCrossChatDelivery: (sessionId, queuedId, identity) => invoke('queue:skip-cross-chat-delivery', sessionId, queuedId, identity),
              move: (sessionId, queuedId, direction, expectedAdjacentQueuedId) => invoke('queue:move', sessionId, queuedId, direction, expectedAdjacentQueuedId),
              runNow: (sessionId, queuedId) => invoke('queue:run-now', sessionId, queuedId),
            },
            agentRoutes: {
              list: (scope, sessionId) => invoke('agent-routes:list', scope, sessionId),
              search: (scope, query, excludeSessionId, limit) => invoke('agent-routes:search', scope, query, excludeSessionId, limit),
              create: (scope, sessionId, input) => invoke('agent-routes:create', scope, sessionId, input),
              update: (scope, sessionId, routeId, input) => invoke('agent-routes:update', scope, sessionId, routeId, input),
              remove: (scope, sessionId, routeId, expectedRevision) => invoke('agent-routes:remove', scope, sessionId, routeId, expectedRevision),
            },
            crossServer: {
              chats: scope => invoke('cross-server:chats', scope),
              pair: (scope, input) => invoke('cross-server:pair', scope, input),
              createChat: (scope, input) => invoke('cross-server:create-chat', scope, input),
            },
            groupChats: {
              list: scope => invoke('group-chats:list', scope),
              create: (scope, input) => invoke('group-chats:create', scope, input),
              get: (scope, groupId, options) => invoke('group-chats:get', scope, groupId, options),
              update: (scope, groupId, patch) => invoke('group-chats:update', scope, groupId, patch),
              delete: (scope, groupId) => invoke('group-chats:delete', scope, groupId),
              addMembers: (scope, groupId, members) => invoke('group-chats:members:add', scope, groupId, members),
              removeMember: (scope, groupId, member) => invoke('group-chats:members:remove', scope, groupId, member),
              sendMessage: (scope, groupId, input) => invoke('group-chats:messages:send', scope, groupId, input),
              stop: (scope, groupId) => invoke('group-chats:stop', scope, groupId),
              markRead: (scope, groupId, seq) => invoke('group-chats:read', scope, groupId, seq),
              subscribe: (scope, groupId, afterSeq) => invoke('group-chats:subscribe', scope, groupId, afterSeq),
              unsubscribe: groupId => invoke('group-chats:unsubscribe', groupId),
            },
            agentTeamMailRoutes: {
              list: (scope, sessionId) => invoke('agent-team-mail-routes:list', scope, sessionId),
              remove: (scope, sessionId, routeId, expectedRevision) => invoke('agent-team-mail-routes:remove', scope, sessionId, routeId, expectedRevision),
            },
            handoffs: {
              get: envelopeId => invoke('handoffs:get', envelopeId),
              cancel: envelopeId => invoke('handoffs:cancel', envelopeId),
            },
            chatInbox: {
              list: (scope, sessionId, cursor, limit) => invoke('chat-inbox:list', scope, sessionId, cursor, limit),
              remove: (scope, sessionId, messageId) => invoke('chat-inbox:remove', scope, sessionId, messageId),
            },
            exchanges: {
              get: exchangeId => invoke('exchanges:get', exchangeId),
              cancel: exchangeId => invoke('exchanges:cancel', exchangeId),
            },
            jobs: {
              list: () => invoke('jobs:list'),
              runs: (...a) => invoke('jobs:runs', ...a),
              create: input => invoke('jobs:create', input),
              update: (jobId, patch) => invoke('jobs:update', jobId, patch),
              remove: jobId => invoke('jobs:remove', jobId),
              run: jobId => invoke('jobs:run', jobId),
            },
            files: {
              choose: async () => {
                const paths = await invokeNative('files:choose');
                if (!Array.isArray(paths) || !paths.length) return [];
                return invoke('files:stage-native-batch', paths);
              },
              pathForFile: () => '',
              stageNativeFile: async () => null,
              stageNativeFiles: async files => files.map(() => null),
              stageClipboardImage: (data, name, type) => invoke(
                'files:stage-clipboard',
                bytesToBase64(data),
                name,
                type
              ),
              clipboardChangeCount: () => {
                const captured = activePasteChangeCountPromise;
                activePasteChangeCountPromise = null;
                return captured ?? Promise.resolve(null);
              },
              stageClipboardFiles: async (expectedChangeCount) => {
                if (typeof expectedChangeCount !== 'number' || !Number.isFinite(expectedChangeCount)) {
                  throw new Error('Clipboard changed while pasting. Please paste again.');
                }
                const items = await invokeNative('files:read-clipboard', expectedChangeCount);
                if (!Array.isArray(items) || !items.length) return [];
                const paths = [];
                const types = [];
                for (const item of items) {
                  const p = typeof item === 'string'
                    ? item
                    : (item && typeof item.path === 'string' ? item.path : '');
                  if (!p) continue;
                  paths.push(p);
                  types.push(item && typeof item.type === 'string' ? item.type : '');
                }
                if (!paths.length) return [];
                const refs = await invoke('files:stage-native-batch', paths);
                if (!Array.isArray(refs)) return [];
                return refs.map((ref, idx) => (
                  ref && typeof ref === 'object' && !ref.type && types[idx]
                    ? { ...ref, type: types[idx] }
                    : ref
                ));
              },
              stageTextAttachment: (content, name) => invoke('files:stage-text', content, name),
              upload: (sessionId, paths) => invoke('files:upload', sessionId, paths),
              list: (sessionId, offset, limit, contentPrefix) => invoke('files:list', sessionId, offset, limit, contentPrefix),
              findEvent: (sessionId, fileId) => invoke('files:event', sessionId, fileId),
              readText: (sessionId, file, requestId) => invoke('files:read-text', sessionId, file, requestId),
              cancelReadText: (sessionId, requestId) => invoke('files:read-text:cancel', sessionId, requestId),
              save: async (sessionId, file) => {
                const chosen = await invokeNative('files:save', sessionId, file);
                if (!chosen) return null;
                return invoke('files:download-to-path', sessionId, file, chosen);
              },
              open: async (sessionId, file) => {
                const localPath = await invoke('files:download-to-path', sessionId, file);
                if (localPath) await invokeNative('native:open-file-path', localPath);
                return localPath;
              },
              openLinked: async (sessionId, target) => {
                const cleanTarget = String(target || '').trim();
                if (!cleanTarget) return;
                if (/^(https?|mailto):/i.test(cleanTarget)) {
                  await invokeNative('native:open-external', cleanTarget);
                  return;
                }
                let normalized = cleanTarget;
                if (/^file:\\/\\//i.test(normalized)) {
                  try { normalized = safeDecodeURIComponent(new URL(normalized).pathname); }
                  catch (_) { normalized = safeDecodeURIComponent(normalized.replace(/^file:\\/\\/(?:localhost)?/i, '')); }
                } else {
                  normalized = safeDecodeURIComponent(normalized);
                }
                const decodedPath = normalized.replace(/#L\\d+(?:C\\d+)?(?:-L?\\d+(?:C\\d+)?)?$/i, '');
                const pathOnly = decodedPath.replace(/^\\.\\//, '');
                const unwrapPath = (res) => (
                  typeof res === 'string'
                    ? (res || null)
                    : (res && typeof res === 'object' && typeof res.path === 'string' ? (res.path || null) : null)
                );
                let localPath = null;
                try {
                  const res = await invoke('files:download-linked', sessionId, decodedPath);
                  localPath = unwrapPath(res);
                } catch (err) {
                  const msg = String(err && err.message ? err.message : err);
                  if (!/\\b404\\b|not found|Unsupported IPC channel/i.test(msg)) {
                    throw err;
                  }
                }
                if (!localPath && sessionId) {
                  try {
                    const listed = await invoke('files:list', sessionId, 0, 200);
                    const items = Array.isArray(listed) ? listed : (listed && Array.isArray(listed.files) ? listed.files : []);
                    const matches = (f) => f && (
                      f.path === pathOnly
                      || f.source_path === pathOnly
                      || f.filename === pathOnly
                      || (f.path && f.path.endsWith('/' + pathOnly))
                      || (f.source_path && f.source_path.endsWith('/' + pathOnly))
                    );
                    const match = typeof items.findLast === 'function'
                      ? items.findLast(matches)
                      : [...items].reverse().find(matches);
                    if (match) {
                      localPath = unwrapPath(await invoke('files:download-to-path', sessionId, match));
                    }
                  } catch (_) {}
                }
                if (!localPath) {
                  throw new Error('Linked file failed: 404');
                }
                await invokeNative('native:open-file-path', localPath);
                return localPath;
              },
              openLocalPath: async (sessionId, target) => {
                if (!(await isActiveServerLocal())) {
                  throw new Error('Local file paths can only be opened for chats on this computer.');
                }
                let clean = String(target || '').trim();
                if (!clean) return;
                if (!clean.startsWith('/') && !clean.startsWith('~')) {
                  if (!sessionId) {
                    throw new Error('This chat has no working directory to resolve a relative path.');
                  }
                  let root = '';
                  try {
                    const info = await invoke('workspace:info', sessionId);
                    root = info && typeof info.root === 'string' ? info.root.replace(/\\/+$/, '') : '';
                  } catch (_) {
                    root = '';
                  }
                  if (!root || (!root.startsWith('/') && !root.startsWith('~'))) {
                    throw new Error('This chat has no working directory to resolve a relative path.');
                  }
                  clean = `${root}/${clean.replace(/^\\.\\//, '')}`;
                }
                return invokeNative('native:open-local-path', clean);
              },
              reveal: async (sessionId, file) => {
                let localPath = null;
                const candidate = file && file.path ? String(file.path) : '';
                if (candidate.startsWith('/') && (await isActiveServerLocal())) {
                  if (await invokeNative('native:file-exists', candidate)) {
                    localPath = candidate;
                  }
                }
                if (!localPath) {
                  localPath = await invoke('files:download-to-path', sessionId, file);
                }
                if (!localPath) return false;
                return Boolean(await invokeNative('native:show-item', localPath));
              },
              beginDrag: async (sessionId, file) => {
                try {
                  const localPath = await invoke('files:download-to-path', sessionId, file);
                  if (!localPath) return false;
                  return invokeNative('files:begin-drag', localPath);
                } catch (_) {
                  return false;
                }
              },
              mediaURL: buildMediaURL,
            },
            canvas: {
              list: sessionId => invoke('canvas:list', sessionId),
              get: (sessionId, name) => invoke('canvas:get', sessionId, name),
              cached: (sessionId, name) => invoke('canvas:cached', sessionId, name),
              source: (sessionId, name) => invoke('canvas:source', sessionId, name),
              exportHtml: async (sessionId, name, theme) => {
                const themeArg = typeof theme === 'string'
                  ? theme
                  : (theme && typeof theme === 'object' ? JSON.stringify(theme) : 'dark');
                const res = await invoke('canvas:export-html', sessionId, name, themeArg);
                const html = typeof res === 'string'
                  ? res
                  : (res && typeof res.html === 'string' ? res.html : (res && typeof res.content === 'string' ? res.content : null));
                if (html === null) {
                  throw new Error('Canvas export returned empty HTML');
                }
                const safeName = String(name || 'canvas').replace(/[^A-Za-z0-9._-]+/g, '_') || 'canvas';
                const filename = safeName.endsWith('.html') ? safeName : `${safeName}.html`;
                return invokeNative('native:save-text-file', html, filename, ['html']);
              },
              putState: (sessionId, name, state) => invoke('canvas:put-state', sessionId, name, state),
              putSource: (sessionId, name, source, baseRevision) => invoke('canvas:put-source', sessionId, name, source, baseRevision),
              comments: (sessionId, name) => invoke('canvas:comments', sessionId, name),
              comment: (sessionId, name, anchor, input) => invoke('canvas:comment', sessionId, name, anchor, input),
              reply: (sessionId, name, threadId, input) => invoke('canvas:reply', sessionId, name, threadId, input),
              setCommentStatus: (sessionId, name, threadId, status) => invoke('canvas:comment-status', sessionId, name, threadId, status),
              deleteComment: (sessionId, name, threadId) => invoke('canvas:delete-comment', sessionId, name, threadId),
            },
            chat: {
              outputs: sessionId => invoke('chat:outputs', sessionId),
            },
            workspace: {
              info: sessionId => invoke('workspace:info', sessionId),
              entries: (sessionId, path, offset, limit) => invoke('workspace:entries', sessionId, path, offset, limit),
              search: (sessionId, query, limit) => invoke('workspace:search', sessionId, query, limit),
              read: (sessionId, path) => invoke('workspace:read', sessionId, path),
              readAbsolute: (sessionId, path) => invoke('workspace:read-absolute', sessionId, path),
              writeAbsolute: (sessionId, path, content, expectedRevision) => invoke('workspace:write-absolute', sessionId, path, content, expectedRevision),
              overwriteAbsolute: (sessionId, path, content) => invoke('workspace:overwrite-absolute', sessionId, path, content),
              previewAvailable: (scope, sessionId, path) => invoke('workspace:preview-available', scope, sessionId, path),
              mediaURL: buildWorkspaceMediaURL,
              absoluteMediaURL: buildAbsoluteMediaURL,
              download: async (sessionId, path) => {
                const chosen = await invokeNative('files:save', sessionId, { path });
                if (!chosen) return null;
                return invoke('workspace:download-to-path', sessionId, path, chosen);
              },
              create: (sessionId, path, kind) => invoke('workspace:create', sessionId, path, kind),
              write: (sessionId, path, content, expectedRevision) => invoke('workspace:write', sessionId, path, content, expectedRevision),
              overwrite: (sessionId, path, content) => invoke('workspace:overwrite', sessionId, path, content),
              rename: (sessionId, path, newName, expectedRevision) => invoke('workspace:rename', sessionId, path, newName, expectedRevision),
              remove: (sessionId, path, expectedRevision, recursive) => invoke('workspace:remove', sessionId, path, expectedRevision, recursive),
            },
            workingDirectories: {
              complete: (path, limit) => invoke('working-directories:complete', path, limit),
            },
            digest: {
              preview: input => invoke('digest:preview', input),
              send: input => invoke('digest:send', input),
            },
            runtime: {
              catalog: (refresh, handoff) => invoke('runtime:catalog', refresh, handoff),
              usage: (scope, backend, sessionId, refresh) => invoke('runtime:usage', scope, backend, sessionId, refresh),
            },
            processes: {
              list: sessionId => invoke('processes:list', sessionId),
              tail: (sessionId, path, lines) => invoke('processes:tail', sessionId, path, lines),
            },
            tmux: {
              list: (sessionId, includeAll) => invoke('tmux:list', sessionId, includeAll),
              capture: (sessionId, paneId, lines) => invoke('tmux:capture', sessionId, paneId, lines),
            },
            terminal: {
              connect: (profileId, profileGeneration, sessionId, options) => invoke('terminal:connect', profileId, profileGeneration, sessionId, options),
              write: (profileId, profileGeneration, sessionId, data) => send('terminal:write', profileId, profileGeneration, sessionId, data),
              resize: (profileId, profileGeneration, sessionId, columns, rows) => send('terminal:resize', profileId, profileGeneration, sessionId, columns, rows),
              disconnect: (profileId, profileGeneration, sessionId) => invoke('terminal:disconnect', profileId, profileGeneration, sessionId),
              windows: (profileId, profileGeneration, sessionId) => invoke('terminal:windows', profileId, profileGeneration, sessionId),
            },
            ports: {
              list: (profileId, profileGeneration) => invoke('ports:list', profileId, profileGeneration),
              start: (profileId, profileGeneration, sessionId, remotePort, preferredLocalPort) => invoke('ports:start', profileId, profileGeneration, sessionId, remotePort, preferredLocalPort),
              stop: (profileId, profileGeneration, sessionId, remotePort) => invoke('ports:stop', profileId, profileGeneration, sessionId, remotePort),
              open: async (profileId, profileGeneration, sessionId, remotePort) => {
                const rec = await invoke('ports:start', profileId, profileGeneration, sessionId, remotePort);
                if (rec && rec.url) await invokeNative('native:open-external', rec.url);
                return rec;
              },
            },
            pins: {
              list: (scope, sessionId) => invoke('pins:list', scope, sessionId),
              put: (scope, item) => invoke('pins:put', scope, item),
              remove: (scope, sessionId, itemId) => invoke('pins:remove', scope, sessionId, itemId),
            },
            preferences: {
              get: (key, fallback) => invoke('preferences:get', key, fallback),
              set: (key, value) => invoke('preferences:set', key, value),
              getScoped: (scope, key, fallback) => invoke('preferences:get-scoped', scope, key, fallback),
              setScoped: (scope, key, value) => invoke('preferences:set-scoped', scope, key, value),
              handoverTemplate: () => invoke('preferences:handover-template:get'),
              setHandoverTemplate: template => invoke('preferences:handover-template:set', template),
            },
            native: {
              analyticsDisabled: true,
              openExternal: url => invokeNative('native:open-external', url),
              showItemInFolder: path => invokeNative('native:show-item', path),
              openInZed: async input => {
                if (!input || typeof input !== 'object') {
                  return invokeNative('native:open-in-zed', input);
                }
                const payload = Object.assign({}, input);
                const sshHost = typeof payload.sshHost === 'string' ? payload.sshHost.trim() : '';
                const hostAlias = typeof payload.hostAlias === 'string' ? payload.hostAlias.trim() : '';
                if (sshHost && hostAlias && !payload.tunnelPort && payload.sessionId) {
                  try {
                    const rec = await invoke(
                      'ports:start',
                      payload.profileId,
                      payload.profileGeneration,
                      payload.sessionId,
                      22
                    );
                    const localPort = rec && (Number(rec.localPort) || Number(rec.local_port));
                    if (Number.isInteger(localPort) && localPort > 0 && localPort <= 65535) {
                      payload.tunnelPort = localPort;
                    }
                  } catch (_) {}
                }
                return invokeNative('native:open-in-zed', payload);
              },
              zedWorkspaceFolders: input => invoke('native:zed-workspace-folders', input),
              setBadge: count => invokeNative('native:set-badge', count),
              notify: payload => invokeNative('native:notify', payload),
              log: (scope, message, data) => invokeNative('native:log', scope, message, data),
              readClipboard: () => invokeNative('native:clipboard:read'),
              writeClipboard: text => invokeNative('native:clipboard:write', text),
              getGlobalHotkey: () => invokeNative('native:global-hotkey:get'),
              setGlobalHotkey: accelerator => (
                accelerator === undefined
                  ? Promise.reject(new Error('accelerator must be a string or null'))
                  : invokeNative('native:global-hotkey:set', accelerator)
              ),
              readyForNotifications: () => invoke('native:notification:ready'),
              readyForSecurePeerInvite: () => invoke('native:secure-peer-invite:ready'),
              closeWindow: () => invokeNative('native:close-window'),
              completeCloseFlush: (requestId, saved) => invokeNative('native:close-flush-complete', requestId, saved),
              retryStorage: () => invoke('native:retry-storage'),
            },
            events: {
              on: (name, listener) => {
                let set = listeners.get(name);
                if (!set) { set = new Set(); listeners.set(name, set); }
                set.add(listener);
                return () => { set.delete(listener); };
              },
            },
          };
        })();
        """
    }
}
