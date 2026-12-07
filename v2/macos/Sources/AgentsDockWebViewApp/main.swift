import AppKit
import CAgentsDockDesktopHost
import Foundation
import UserNotifications
import WebKit

private struct BridgeStartResponse: Decodable {
    let ok: Bool
    let handle: UInt64?
    let port: UInt16?
    let bridge_token: String?
    let error: String?
}

@MainActor
final class AgentsDockWebViewDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate, WKScriptMessageHandler, WKNavigationDelegate, WKUIDelegate {
    private var window: NSWindow!
    private var webView: WKWebView!
    private var secondaryWindows: [NSWindow] = []
    private var windowWebViews: [ObjectIdentifier: WKWebView] = [:]
    private var hotkeyManager: GlobalHotkeyManager?
    private var hostHandle: UInt64 = 0
    private var bridgePort: UInt16 = 0
    private var bridgeToken: String = ""
    private var isSmokeTest: Bool = false
    private var allowCloseNow: Bool = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        let env = ProcessInfo.processInfo.environment
        let args = ProcessInfo.processInfo.arguments
        isSmokeTest = args.contains("--smoke-test") || env["AGENTSDOCK_WEBVIEW_SMOKE"] == "1"

        let userDataDir = resolveUserDataDir(env: env)
        let rendererDir = resolveRendererDir(env: env)
        let initialHubUrl = env["AGENTSDOCK_HUB_URL"]
        let initialToken = env["AGENTSDOCK_HUB_TOKEN"]

        guard let start = startRustHost(
            userDataDir: userDataDir,
            rendererDir: rendererDir,
            initialHubUrl: initialHubUrl,
            initialToken: initialToken
        ), start.ok, let handle = start.handle, let port = start.port, let token = start.bridge_token else {
            let msg = "Failed to start Rust desktop host"
            fputs("ERROR: \(msg)\n", stderr)
            if isSmokeTest { exit(2) }
            let alert = NSAlert()
            alert.messageText = "AgentsDock failed to start"
            alert.informativeText = msg
            alert.runModal()
            NSApp.terminate(nil)
            return
        }

        self.hostHandle = handle
        self.bridgePort = port
        self.bridgeToken = token

        setupMenuBar()
        setupWindowAndWebView()
        if !isSmokeTest {
            hotkeyManager = GlobalHotkeyManager(userDataDir: userDataDir) { [weak self] in
                self?.bringToFront()
            }
        } else {
            hotkeyManager = GlobalHotkeyManager(userDataDir: userDataDir) {}
        }

        if let url = URL(string: "http://127.0.0.1:\(port)/") {
            webView.load(URLRequest(url: url))
        }

        if isSmokeTest {
            scheduleSmokeCheck()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        hotkeyManager?.unregisterAll()
        if hostHandle != 0 {
            agentsdock_desktop_host_stop(hostHandle)
            hostHandle = 0
        }
    }

    func bringToFront() {
        NSApp.activate(ignoringOtherApps: true)
        if let target = NSApp.windows.first(where: { $0.isVisible }) ?? window {
            if target.isMiniaturized {
                target.deminiaturize(nil)
            }
            target.makeKeyAndOrderFront(nil)
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if sender !== window {
            secondaryWindows.removeAll { $0 === sender }
            windowWebViews.removeValue(forKey: ObjectIdentifier(sender))
            return true
        }
        if allowCloseNow || isSmokeTest {
            return true
        }
        let reqId = UUID().uuidString
        let payload = "{\"requestId\":\"\(reqId)\"}"
        if hostHandle != 0 {
            payload.withCString { p in
                "native:close-request".withCString { n in
                    _ = agentsdock_desktop_host_push_event(hostHandle, n, p)
                }
            }
        }
        // Fallback timeout in case renderer does not acknowledge within 400ms.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) { [weak self] in
            guard let self, !self.allowCloseNow else { return }
            self.allowCloseNow = true
            self.window.close()
        }
        return false
    }

    private func makeConfiguredWebView(frame: NSRect) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.preferences.setValue(true, forKey: "developerExtrasEnabled")

        let contentController = WKUserContentController()
        let preload = PreloadBridgeScript.make(
            port: bridgePort,
            bridgeToken: bridgeToken,
            smokeTest: isSmokeTest
        )
        contentController.addUserScript(
            WKUserScript(source: preload, injectionTime: .atDocumentStart, forMainFrameOnly: true)
        )
        contentController.add(self, name: "agentsdockNative")
        config.userContentController = contentController

        config.setURLSchemeHandler(
            AgentsDockSchemeHandler(bridgePort: bridgePort, bridgeToken: bridgeToken, schemeKind: "media"),
            forURLScheme: "agentsdock-media"
        )
        config.setURLSchemeHandler(
            AgentsDockSchemeHandler(bridgePort: bridgePort, bridgeToken: bridgeToken, schemeKind: "canvas"),
            forURLScheme: "agentsdock-canvas"
        )

        let wv = WKWebView(frame: frame, configuration: config)
        wv.autoresizingMask = [.width, .height]
        wv.navigationDelegate = self
        wv.uiDelegate = self
        wv.allowsBackForwardNavigationGestures = false
        return wv
    }

    private func setupWindowAndWebView() {
        let frame = NSRect(x: 0, y: 0, width: 1360, height: 860)
        window = NSWindow(
            contentRect: frame,
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        window.title = "AgentsDock"
        window.titleVisibility = .hidden
        window.titlebarAppearsTransparent = true
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.setFrameAutosaveName("AgentsDockMainWindow")
        if !window.setFrameUsingName("AgentsDockMainWindow") {
            window.center()
        }

        webView = makeConfiguredWebView(frame: window.contentView!.bounds)
        window.contentView?.addSubview(webView)
        windowWebViews[ObjectIdentifier(window)] = webView

        if !isSmokeTest {
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        } else {
            window.orderBack(nil)
        }
    }

    @objc private func openNewWindow() {
        let frame = NSRect(x: 0, y: 0, width: 1280, height: 820)
        let win = NSWindow(
            contentRect: frame,
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        win.title = "AgentsDock"
        win.titleVisibility = .hidden
        win.titlebarAppearsTransparent = true
        win.isReleasedWhenClosed = false
        win.delegate = self
        win.center()
        let wv = makeConfiguredWebView(frame: win.contentView!.bounds)
        win.contentView?.addSubview(wv)
        secondaryWindows.append(win)
        windowWebViews[ObjectIdentifier(win)] = wv
        if let url = URL(string: "http://127.0.0.1:\(bridgePort)/") {
            wv.load(URLRequest(url: url))
        }
        if !isSmokeTest {
            win.makeKeyAndOrderFront(nil)
        } else {
            win.orderBack(nil)
        }
    }

    private func setupMenuBar() {
        let mainMenu = NSMenu()

        // App menu
        let appMenuItem = NSMenuItem()
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "About AgentsDock", action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), keyEquivalent: "")
        appMenu.addItem(.separator())
        appMenu.addItem(withTitle: "Hide AgentsDock", action: #selector(NSApplication.hide(_:)), keyEquivalent: "h")
        appMenu.addItem(withTitle: "Quit AgentsDock", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appMenuItem.submenu = appMenu
        mainMenu.addItem(appMenuItem)

        // File menu (New Window Cmd+N, Close Window Cmd+W)
        let fileMenuItem = NSMenuItem()
        let fileMenu = NSMenu(title: "File")
        let newWinItem = NSMenuItem(title: "New Window", action: #selector(openNewWindow), keyEquivalent: "n")
        newWinItem.target = self
        fileMenu.addItem(newWinItem)
        fileMenu.addItem(withTitle: "Close Window", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        fileMenuItem.submenu = fileMenu
        mainMenu.addItem(fileMenuItem)

        // Edit menu (essential for Cmd+C/V/X/A/Z in WKWebView!)
        let editMenuItem = NSMenuItem()
        let editMenu = NSMenu(title: "Edit")
        editMenu.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
        editMenu.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "Z")
        editMenu.addItem(.separator())
        editMenu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        editMenu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        editMenu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        editMenuItem.submenu = editMenu
        mainMenu.addItem(editMenuItem)

        // View menu
        let viewMenuItem = NSMenuItem()
        let viewMenu = NSMenu(title: "View")
        let reloadItem = NSMenuItem(title: "Reload", action: #selector(reloadWebView), keyEquivalent: "r")
        reloadItem.target = self
        viewMenu.addItem(reloadItem)
        viewMenuItem.submenu = viewMenu
        mainMenu.addItem(viewMenuItem)

        NSApp.mainMenu = mainMenu
    }

    @objc private func reloadWebView() {
        let activeWv = NSApp.keyWindow.flatMap { windowWebViews[ObjectIdentifier($0)] } ?? webView
        activeWv?.reload()
    }

    // Handle native macOS IPC calls from window.agentsDock.native / files.
    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let body = message.body as? [String: Any],
              let id = body["id"] as? Int,
              let channel = body["channel"] as? String else { return }
        let args = body["args"] as? [Any] ?? []
        let targetWebView = message.webView ?? webView!
        let targetWindow = targetWebView.window ?? window!

        switch channel {
        case "native:clipboard:read":
            let text = NSPasteboard.general.string(forType: .string) ?? ""
            resolveNative(on: targetWebView, id: id, ok: true, result: text)

        case "native:clipboard:write":
            let text = (args.first as? String) ?? ""
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:global-hotkey:get":
            let payload = hotkeyManager?.statePayload() ?? ["accelerator": NSNull(), "error": NSNull()]
            resolveNative(on: targetWebView, id: id, ok: true, result: payload)

        case "native:global-hotkey:set":
            let payload = hotkeyManager?.setAccelerator(args.first) ?? ["accelerator": NSNull(), "error": "Hotkey manager unavailable"]
            resolveNative(on: targetWebView, id: id, ok: true, result: payload)

        case "native:open-external":
            if let raw = args.first as? String,
               let url = URL(string: raw),
               let scheme = url.scheme?.lowercased(),
               ["http", "https", "mailto"].contains(scheme) {
                NSWorkspace.shared.open(url)
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
            } else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Unsupported external URL")
            }

        case "native:open-file-path":
            if let raw = args.first as? String, !raw.isEmpty {
                let expanded = NSString(string: raw).expandingTildeInPath
                NSWorkspace.shared.open(URL(fileURLWithPath: expanded))
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
            } else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
            }

        case "native:show-item":
            if let path = args.first as? String, !path.isEmpty {
                let expanded = NSString(string: path).expandingTildeInPath
                NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: expanded)])
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
            } else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
            }

        case "native:open-in-zed":
            if let input = args.first as? [String: Any], let path = input["path"] as? String {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: "/usr/bin/env")
                proc.arguments = ["zed", path]
                try? proc.run()
            }
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:set-badge":
            let count = (args.first as? Int) ?? 0
            NSApp.dockTile.badgeLabel = count > 0 ? "\(count)" : nil
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:notify":
            if let payload = args.first as? [String: Any] {
                let title = (payload["title"] as? String) ?? "AgentsDock"
                let text = (payload["body"] as? String) ?? ""
                let content = UNMutableNotificationContent()
                content.title = title
                content.body = text
                let req = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
                UNUserNotificationCenter.current().add(req)
            }
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:log":
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:close-window":
            if targetWindow === window {
                allowCloseNow = true
            }
            targetWindow.close()
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:close-flush-complete":
            if targetWindow === window {
                allowCloseNow = true
            }
            targetWindow.close()
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "files:choose":
            let panel = NSOpenPanel()
            panel.canChooseFiles = true
            panel.canChooseDirectories = false
            panel.allowsMultipleSelection = true
            panel.beginSheetModal(for: targetWindow) { [weak self] resp in
                guard let self else { return }
                let paths = resp == .OK ? panel.urls.map { $0.path } : []
                self.resolveNative(on: targetWebView, id: id, ok: true, result: paths)
            }

        case "files:save":
            let panel = NSSavePanel()
            if let file = args.count > 1 ? args[1] as? [String: Any] : nil,
               let name = (file["name"] as? String) ?? (file["filename"] as? String) ?? (file["path"] as? String) {
                panel.nameFieldStringValue = URL(fileURLWithPath: name).lastPathComponent
            }
            panel.beginSheetModal(for: targetWindow) { [weak self] resp in
                guard let self else { return }
                self.resolveNative(on: targetWebView, id: id, ok: true, result: resp == .OK ? (panel.url?.path ?? "") : NSNull())
            }

        case "files:begin-drag":
            if let path = args.first as? String, !path.isEmpty,
               let event = NSApp.currentEvent {
                let url = URL(fileURLWithPath: path) as NSURL
                let item = NSDraggingItem(pasteboardWriter: url)
                let icon = NSWorkspace.shared.icon(forFile: path)
                item.setDraggingFrame(NSRect(x: 0, y: 0, width: 32, height: 32), contents: icon)
                targetWebView.beginDraggingSession(with: [item], event: event, source: targetWebView as? NSDraggingSource ?? DummyDragSource.shared)
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
            } else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
            }

        default:
            resolveNative(on: targetWebView, id: id, ok: true, result: NSNull())
        }
    }

    private func resolveNative(on wv: WKWebView, id: Int, ok: Bool, result: Any = NSNull(), error: String? = nil) {
        let resultJson: String
        if let data = try? JSONSerialization.data(withJSONObject: [result], options: []),
           let arrStr = String(data: data, encoding: .utf8),
           arrStr.count >= 2 {
            resultJson = String(arrStr.dropFirst().dropLast())
        } else {
            resultJson = "null"
        }
        let errJson: String
        if let error, let data = try? JSONSerialization.data(withJSONObject: [error]),
           let s = String(data: data, encoding: .utf8), s.count >= 2 {
            errJson = String(s.dropFirst().dropLast())
        } else {
            errJson = "null"
        }
        let js = "window.__agentsDockNativeResolve(\(id), \(ok ? "true" : "false"), \(resultJson), \(errJson));"
        wv.evaluateJavaScript(js, completionHandler: nil)
    }

    // Open external target=_blank links in the user's default browser.
    func webView(
        _ webView: WKWebView,
        createWebViewWith configuration: WKWebViewConfiguration,
        for navigationAction: WKNavigationAction,
        windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        if let url = navigationAction.request.url,
           let scheme = url.scheme?.lowercased(),
           ["http", "https"].contains(scheme) {
            NSWorkspace.shared.open(url)
        }
        return nil
    }

    private func scheduleSmokeCheck() {
        // A pending bridge promise must fail the probe even after the startup polling stops.
        DispatchQueue.main.asyncAfter(deadline: .now() + 45) {
            fputs("WEBVIEW_SMOKE_TIMEOUT: renderer or bridge did not finish\n", stderr)
            exit(4)
        }
        func poll() {
            let js = """
            (function(){
              const root = document.getElementById('root');
              const htmlLen = root ? root.innerHTML.length : 0;
              const textLen = root ? (root.innerText || '').trim().length : 0;
              const errors = Array.isArray(window.__agentsDockErrors) ? window.__agentsDockErrors : [];
              const pane = root?.querySelector('main.app-shell .conversation-pane');
              const ready = Boolean(pane?.getBoundingClientRect().height && pane.getBoundingClientRect().width);
              const hasBridge = Boolean(window.agentsDock && typeof window.agentsDock.bootstrap === 'function');
              const isSecure = Boolean(window.isSecureContext);
              return JSON.stringify({ htmlLen, textLen, ready, crashed: Boolean(root?.querySelector('.app-crash')), errors: errors.slice(0, 5), hasBridge, isSecure });
            })()
            """
            guard let smokeWebView = self.webView else { return }
            smokeWebView.evaluateJavaScript(js) { [weak self] value, err in
                guard let self else { return }
                if let str = value as? String,
                   let data = str.data(using: .utf8),
                   let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                    let htmlLen = obj["htmlLen"] as? Int ?? 0
                    let textLen = obj["textLen"] as? Int ?? 0
                    let errors = obj["errors"] as? [String] ?? []
                    if obj["crashed"] as? Bool == true || !errors.isEmpty {
                        fputs("WEBVIEW_SMOKE_FAILED: renderer \(errors)\n", stderr)
                        exit(3)
                    }
                    let hasBridge = obj["hasBridge"] as? Bool ?? false
                    let isSecure = obj["isSecure"] as? Bool ?? false
                    if obj["ready"] as? Bool == true && textLen > 0 && hasBridge && isSecure {
                        let verifyJs = """
                        (async function(){
                          const sessions = await window.agentsDock.sessions.list();
                          if (!Array.isArray(sessions)) throw Error('sessions.list did not return an array');
                          const first = sessions[0];
                          const tl = first ? await window.agentsDock.timeline.open(first.id) : null;
                          if (first && (!tl || !Array.isArray(tl.events) || tl.session?.id !== first.id)) throw Error('timeline.open returned an invalid snapshot');
                          const catalog = await window.agentsDock.runtime.catalog(false, false);
                          const gitTarget = sessions.find(s => s.cwd);
                          let gitBranch = null;
                          if (gitTarget) {
                            const g = await window.agentsDock.workspaceGit.status({}, gitTarget.id);
                            gitBranch = g.branch || (g.is_git_repo ? 'repo' : 'none');
                          }
                          const hk0 = await window.agentsDock.native.getGlobalHotkey();
                          const hk1 = await window.agentsDock.native.setGlobalHotkey('CommandOrControl+Shift+Option+K');
                          await window.agentsDock.native.setGlobalHotkey(hk0 ? hk0.accelerator : null);
                          const upd = await window.agentsDock.updates.status();
                          const bp = await window.agentsDock.surfaces.prepareBrowser('smoke-browser', {});
                          const th = await window.agentsDock.teamHub.status();
                          const sp = await window.agentsDock.teamHub.securePeerStatus({});
                          const zedFolders = await window.agentsDock.native.zedWorkspaceFolders({});
                          if (!catalog?.backends || typeof catalog.backends !== 'object' || Array.isArray(catalog.backends)) throw Error('invalid runtime catalog');
                          if (!Array.isArray(zedFolders)) throw Error('invalid workspace folder list');
                          if (!bp?.startsWith('persist:agentsdock-browser-')) throw Error('invalid browser partition');
                          if (!th?.connectionState || !sp) throw Error('invalid team/peer status');
                          if (!upd?.track) throw Error('missing update track');
                          if (hk1?.error || hk1?.accelerator !== 'CommandOrControl+Shift+Option+K') throw Error('global hotkey did not round-trip');
                          if (!document.querySelector('main.app-shell .conversation-pane') ||
                              document.querySelector('.app-crash') || window.__agentsDockErrors?.length) {
                            throw Error('renderer failed during bridge probe: ' + (window.__agentsDockErrors || []).join('; '));
                          }
                          return JSON.stringify({
                            sessionCount: Array.isArray(sessions) ? sessions.length : 0,
                            timelineEvents: tl && Array.isArray(tl.events) ? tl.events.length : 0,
                            catalogOk: Boolean(catalog),
                            gitBranch,
                            hotkeyOk: Boolean(hk1 && hk1.accelerator === 'CommandOrControl+Shift+Option+K' && !hk1.error),
                            updaterTrack: upd && upd.track,
                            browserProxyOk: Boolean(typeof bp === 'string' && bp.startsWith('persist:agentsdock-browser-')),
                            teamHubState: th && th.connectionState,
                            securePeerOk: Boolean(sp),
                            zedFoldersCount: Array.isArray(zedFolders) ? zedFolders.length : 0,
                          });
                        })()
                        """
                        // Also exercise real multi-window creation & teardown in smoke test.
                        self.openNewWindow()
                        let multiWindowCount = 1 + self.secondaryWindows.count
                        let extras = self.secondaryWindows
                        for w in extras { w.close() }
                        smokeWebView.callAsyncJavaScript("return await " + verifyJs, arguments: [:], in: nil, in: .page) { result in
                            let live: String
                            switch result {
                            case .success(let value as String): live = value
                            case .failure(let error):
                                let e = error as NSError
                                fputs("WEBVIEW_SMOKE_FAILED: bridge \(e.userInfo["WKJavaScriptExceptionMessage"] ?? e.localizedDescription)\n", stderr)
                                exit(5)
                            default:
                                fputs("WEBVIEW_SMOKE_FAILED: missing bridge result\n", stderr)
                                exit(5)
                            }
                            let pid = ProcessInfo.processInfo.processIdentifier
                            let rssProc = Process()
                            rssProc.executableURL = URL(fileURLWithPath: "/bin/ps")
                            rssProc.arguments = ["-o", "rss=", "-p", "\(pid)"]
                            let pipe = Pipe()
                            rssProc.standardOutput = pipe
                            try? rssProc.run()
                            rssProc.waitUntilExit()
                            let rssKb = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8)?
                                .trimmingCharacters(in: .whitespacesAndNewlines) ?? "?"
                            print("WEBVIEW_SMOKE_OK: htmlLen=\(htmlLen) textLen=\(textLen) isSecure=\(isSecure) errors=0 pid=\(pid) hostRssKB=\(rssKb) windows=\(multiWindowCount) live=\(live)")
                            fflush(stdout)
                            agentsdock_desktop_host_stop(self.hostHandle)
                            self.hostHandle = 0
                            exit(0)
                        }
                        return
                    }
                }
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) {
                    poll()
                }
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            poll()
        }
    }

    private func startRustHost(
        userDataDir: String,
        rendererDir: String,
        initialHubUrl: String?,
        initialToken: String?
    ) -> BridgeStartResponse? {
        let rawPtr: UnsafeMutablePointer<CChar>? = userDataDir.withCString { ud in
            rendererDir.withCString { rd in
                if let hu = initialHubUrl {
                    return hu.withCString { hup in
                        if let tok = initialToken {
                            return tok.withCString { tp in
                                agentsdock_desktop_host_start(ud, rd, hup, tp)
                            }
                        } else {
                            return agentsdock_desktop_host_start(ud, rd, hup, nil)
                        }
                    }
                } else {
                    return agentsdock_desktop_host_start(ud, rd, nil, nil)
                }
            }
        }
        guard let ptr = rawPtr else { return nil }
        defer { agentsdock_desktop_host_free_string(ptr) }
        let jsonStr = String(cString: ptr)
        return try? JSONDecoder().decode(BridgeStartResponse.self, from: Data(jsonStr.utf8))
    }

    private func resolveUserDataDir(env: [String: String]) -> String {
        if let custom = env["AGENTSDOCK_USER_DATA"], !custom.isEmpty {
            return custom
        }
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        return appSupport.appendingPathComponent("AgentsDock").path
    }

    private func resolveRendererDir(env: [String: String]) -> String {
        if let custom = env["AGENTSDOCK_RENDERER_DIR"], !custom.isEmpty {
            return custom
        }
        if let resUrl = Bundle.main.resourceURL {
            let bundled = resUrl.appendingPathComponent("renderer")
            if FileManager.default.fileExists(atPath: bundled.appendingPathComponent("index.html").path) {
                return bundled.path
            }
        }
        // Development fallback relative to repo root
        let cwd = FileManager.default.currentDirectoryPath
        let candidates = [
            "\(cwd)/electron/out/renderer",
            "\(cwd)/../electron/out/renderer",
            "\(cwd)/../../electron/out/renderer",
        ]
        for cand in candidates {
            if FileManager.default.fileExists(atPath: "\(cand)/index.html") {
                return cand
            }
        }
        return "\(cwd)/electron/out/renderer"
    }
}

@MainActor
private final class DummyDragSource: NSObject, NSDraggingSource {
    static let shared = DummyDragSource()
    func draggingSession(_ session: NSDraggingSession, sourceOperationMaskFor context: NSDraggingContext) -> NSDragOperation {
        .copy
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let delegate = AgentsDockWebViewDelegate()
app.delegate = delegate
app.run()
