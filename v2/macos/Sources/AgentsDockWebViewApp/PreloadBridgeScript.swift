import Foundation

/// Generates the `WKUserScript` injected at `.atDocumentStart` into `WKWebView` so the
/// existing React 19 renderer (`electron/out/renderer/`) runs unmodified with 100% `window.agentsDock`
/// API compatibility, live SSE event delivery, and a sandboxed `<webview>` custom element shim.
enum PreloadBridgeScript {
    static func make(port: UInt16, bridgeToken: String, smokeTest: Bool) -> String {
        let escapedToken = bridgeToken.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"")
        let smokeFlag = smokeTest ? "true" : "false"
        return """
        (function() {
          if (window.agentsDock) return;
          const BRIDGE_BASE = "http://127.0.0.1:\(port)";
          const BRIDGE_TOKEN = "\(escapedToken)";
          const SMOKE_TEST = \(smokeFlag);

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

          async function invoke(channel, ...args) {
            const resp = await fetch(BRIDGE_BASE + '/__bridge/ipc', {
              method: 'POST',
              headers: {
                'Content-Type': 'application/json',
                'X-AgentsDock-Bridge-Token': BRIDGE_TOKEN,
              },
              body: JSON.stringify({ channel, args }),
            });
            const data = await resp.json();
            if (!data || !data.ok) {
              throw new Error((data && data.error) || ('IPC failed: ' + channel));
            }
            return data.result;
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

          function connectEvents() {
            try {
              const es = new EventSource(BRIDGE_BASE + '/__bridge/events?bridge_token=' + encodeURIComponent(BRIDGE_TOKEN));
              es.onmessage = (ev) => {
                try {
                  const parsed = JSON.parse(ev.data);
                  if (parsed && typeof parsed.name === 'string') emitLocal(parsed.name, parsed.payload);
                } catch (_) {}
              };
              es.onerror = () => {
                try { es.close(); } catch (_) {}
                setTimeout(connectEvents, 1500);
              };
            } catch (_) {
              setTimeout(connectEvents, 1500);
            }
          }
          setTimeout(connectEvents, 0);

          const enc = (s) => encodeURIComponent(String(s ?? ''));
          const buildMediaURL = (profileId, profileGeneration, sessionId, fileId) =>
            `agentsdock-media://file/${enc(profileId)}/${profileGeneration}/${enc(sessionId)}/${enc(fileId)}`;
          const buildWorkspaceMediaURL = (profileId, profileGeneration, sessionId, path) =>
            `agentsdock-media://workspace/${enc(profileId)}/${profileGeneration}/${enc(sessionId)}/${enc(path)}`;
          const buildAbsoluteMediaURL = (profileId, profileGeneration, sessionId, path) =>
            `agentsdock-media://absolute/${enc(profileId)}/${profileGeneration}/${enc(sessionId)}/${enc(path)}`;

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
          function upgradeWebviewElement(el) {
            if (!el || el.__agentsDockWebviewUpgraded) return;
            el.__agentsDockWebviewUpgraded = true;
            el.style.display = 'flex';
            el.style.width = '100%';
            el.style.height = '100%';
            const f = document.createElement('iframe');
            f.style.border = '0';
            f.style.width = '100%';
            f.style.height = '100%';
            f.style.flex = '1';
            f.setAttribute('sandbox', 'allow-scripts allow-same-origin allow-forms allow-popups');
            el.appendChild(f);
            el.loadURL = async (url) => {
              el.__url = String(url || '');
              const part = el.getAttribute('partition') || '';
              f.src = await resolveProxiedUrl(part, el.__url);
            };
            el.reload = () => { if (el.__url) void el.loadURL(el.__url); };
            el.stop = () => {};
            el.goBack = () => { try { f.contentWindow?.history.back(); } catch (_) {} };
            el.goForward = () => { try { f.contentWindow?.history.forward(); } catch (_) {} };
            el.canGoBack = () => false;
            el.canGoForward = () => false;
            const s = el.getAttribute('src');
            if (s) void el.loadURL(s);
          }
          window.addEventListener('DOMContentLoaded', () => {
            try {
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
            } catch (_) {}
          });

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
              restart: (scope, expectedServerInstanceId, forceConfirmation) =>
                invoke('servers:restart', scope, expectedServerInstanceId, forceConfirmation),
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
              copyToken: async () => {
                const tok = await invoke('hub:copy-token');
                if (tok) await invokeNative('native:clipboard:write', String(tok));
                return true;
              },
              startMirror: input => invoke('hub:start-mirror', input),
              stopMirror: () => invoke('hub:stop-mirror'),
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
              acknowledgeEmergency: (sessionId, alertId) => invoke('sessions:emergency:acknowledge', sessionId, alertId),
              importHistory: (sessionId, force) => invoke('sessions:import-history', sessionId, force),
              reloadHistory: sessionId => invoke('sessions:reload-history', sessionId),
              listLocal: backend => invoke('sessions:list-local', backend),
              listWithProviderIds: () => invoke('sessions:list-with-provider-ids'),
              bulkImport: items => invoke('sessions:bulk-import', items),
              export: (sessionId, format) => invoke('sessions:export', sessionId, format),
            },
            surfaces: {
              prepareBrowser: async (surfaceId, scope) => {
                const res = await invoke('surfaces:browser:prepare', surfaceId, scope);
                if (res && res.partition) {
                  preparedBrowserSurfaces.set(res.partition, res);
                }
                return res;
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
              stageClipboardImage: (data, name, type) => invoke('files:stage-clipboard', Array.from(data || []), name, type),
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
              openLinked: (sessionId, target) => invokeNative('native:open-external', target),
              openLocalPath: (_sessionId, target) => invokeNative('native:open-file-path', target),
              reveal: async (sessionId, file) => {
                const localPath = (file && file.path && String(file.path).startsWith('/'))
                  ? String(file.path)
                  : await invoke('files:download-to-path', sessionId, file);
                if (localPath) await invokeNative('native:show-item', localPath);
                return Boolean(localPath);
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
              exportHtml: (sessionId, name, theme) => invoke('canvas:export-html', sessionId, name, theme),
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
              openInZed: input => invokeNative('native:open-in-zed', input),
              zedWorkspaceFolders: input => invoke('native:zed-workspace-folders', input),
              setBadge: count => invokeNative('native:set-badge', count),
              notify: payload => invokeNative('native:notify', payload),
              log: (scope, message, data) => invokeNative('native:log', scope, message, data),
              readClipboard: () => invokeNative('native:clipboard:read'),
              writeClipboard: text => invokeNative('native:clipboard:write', text),
              getGlobalHotkey: () => invokeNative('native:global-hotkey:get'),
              setGlobalHotkey: accelerator => invokeNative('native:global-hotkey:set', accelerator),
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
