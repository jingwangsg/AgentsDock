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

        if let url = URL(string: "http://127.0.0.1:\(port)/") {
            webView.load(URLRequest(url: url))
        }

        if isSmokeTest {
            scheduleSmokeCheck()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        if hostHandle != 0 {
            agentsdock_desktop_host_stop(hostHandle)
            hostHandle = 0
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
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

    private func setupWindowAndWebView() {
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
        window.setFrameAutosaveName("AgentsDockWebViewMainWindow")
        if !window.setFrameUsingName("AgentsDockWebViewMainWindow") {
            window.center()
        }

        webView = WKWebView(frame: window.contentView!.bounds, configuration: config)
        webView.autoresizingMask = [.width, .height]
        webView.navigationDelegate = self
        webView.uiDelegate = self
        webView.allowsBackForwardNavigationGestures = false
        window.contentView?.addSubview(webView)

        if !isSmokeTest {
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        } else {
            window.orderBack(nil)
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
        webView.reload()
    }

    // Handle native macOS IPC calls from window.agentsDock.native / files.
    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let body = message.body as? [String: Any],
              let id = body["id"] as? Int,
              let channel = body["channel"] as? String else { return }
        let args = body["args"] as? [Any] ?? []

        switch channel {
        case "native:clipboard:read":
            let text = NSPasteboard.general.string(forType: .string) ?? ""
            resolveNative(id: id, ok: true, result: text)

        case "native:clipboard:write":
            let text = (args.first as? String) ?? ""
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
            resolveNative(id: id, ok: true, result: true)

        case "native:open-external":
            if let raw = args.first as? String,
               let url = URL(string: raw),
               let scheme = url.scheme?.lowercased(),
               ["http", "https", "mailto"].contains(scheme) {
                NSWorkspace.shared.open(url)
                resolveNative(id: id, ok: true, result: true)
            } else {
                resolveNative(id: id, ok: false, error: "Unsupported external URL")
            }

        case "native:show-item":
            if let path = args.first as? String, !path.isEmpty {
                NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
                resolveNative(id: id, ok: true, result: true)
            } else {
                resolveNative(id: id, ok: true, result: false)
            }

        case "native:open-in-zed":
            if let input = args.first as? [String: Any], let path = input["path"] as? String {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: "/usr/bin/env")
                proc.arguments = ["zed", path]
                try? proc.run()
            }
            resolveNative(id: id, ok: true, result: true)

        case "native:set-badge":
            let count = (args.first as? Int) ?? 0
            NSApp.dockTile.badgeLabel = count > 0 ? "\(count)" : nil
            resolveNative(id: id, ok: true, result: true)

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
            resolveNative(id: id, ok: true, result: true)

        case "native:log":
            resolveNative(id: id, ok: true, result: true)

        case "native:close-window":
            allowCloseNow = true
            window.close()
            resolveNative(id: id, ok: true, result: true)

        case "native:close-flush-complete":
            allowCloseNow = true
            window.close()
            resolveNative(id: id, ok: true, result: true)

        case "files:choose":
            let panel = NSOpenPanel()
            panel.canChooseFiles = true
            panel.canChooseDirectories = false
            panel.allowsMultipleSelection = true
            panel.beginSheetModal(for: window) { [weak self] resp in
                guard let self else { return }
                let paths = resp == .OK ? panel.urls.map { $0.path } : []
                self.resolveNative(id: id, ok: true, result: paths)
            }

        case "files:save":
            let panel = NSSavePanel()
            if let file = args.count > 1 ? args[1] as? [String: Any] : nil,
               let name = (file["name"] as? String) ?? (file["path"] as? String) {
                panel.nameFieldStringValue = URL(fileURLWithPath: name).lastPathComponent
            }
            panel.beginSheetModal(for: window) { [weak self] resp in
                guard let self else { return }
                self.resolveNative(id: id, ok: true, result: resp == .OK ? (panel.url?.path ?? "") : NSNull())
            }

        default:
            resolveNative(id: id, ok: true, result: NSNull())
        }
    }

    private func resolveNative(id: Int, ok: Bool, result: Any = NSNull(), error: String? = nil) {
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
        webView.evaluateJavaScript(js, completionHandler: nil)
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
        var attempts = 0
        func poll() {
            attempts += 1
            let js = """
            (function(){
              const root = document.getElementById('root');
              const htmlLen = root ? root.innerHTML.length : 0;
              const textLen = root ? (root.innerText || '').trim().length : 0;
              const errors = Array.isArray(window.__agentsDockErrors) ? window.__agentsDockErrors : [];
              const hasBridge = Boolean(window.agentsDock && typeof window.agentsDock.bootstrap === 'function');
              const isSecure = Boolean(window.isSecureContext);
              return JSON.stringify({ htmlLen, textLen, errorCount: errors.length, errors: errors.slice(0, 5), hasBridge, isSecure, title: document.title });
            })()
            """
            webView.evaluateJavaScript(js) { [weak self] value, err in
                guard let self else { return }
                if let str = value as? String,
                   let data = str.data(using: .utf8),
                   let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                    let htmlLen = obj["htmlLen"] as? Int ?? 0
                    let textLen = obj["textLen"] as? Int ?? 0
                    let errorCount = obj["errorCount"] as? Int ?? 0
                    let hasBridge = obj["hasBridge"] as? Bool ?? false
                    let isSecure = obj["isSecure"] as? Bool ?? false
                    if htmlLen > 1000 && textLen > 20 && hasBridge {
                        let verifyJs = """
                        (async function(){
                          const sessions = await window.agentsDock.sessions.list();
                          const first = sessions[0];
                          const tl = first ? await window.agentsDock.timeline.open(first.id) : null;
                          const catalog = await window.agentsDock.runtime.catalog(false, false);
                          const gitTarget = sessions.find(s => s.cwd && s.cwd.includes('AgentsDock')) || first;
                          let gitBranch = null;
                          try {
                            if (gitTarget) {
                              const g = await window.agentsDock.workspaceGit.status({}, gitTarget.id);
                              gitBranch = g && (g.branch || (g.is_git_repo ? 'repo' : 'none'));
                            }
                          } catch (_) {}
                          return JSON.stringify({
                            sessionCount: Array.isArray(sessions) ? sessions.length : 0,
                            timelineEvents: tl && Array.isArray(tl.events) ? tl.events.length : 0,
                            catalogOk: Boolean(catalog),
                            gitBranch,
                          });
                        })()
                        """
                        self.webView.callAsyncJavaScript("return await " + verifyJs, arguments: [:], in: nil, in: .page) { result in
                            var liveExtra = ""
                            if case .success(let val) = result, let s = val as? String {
                                liveExtra = " live=" + s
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
                            print("WEBVIEW_SMOKE_OK: htmlLen=\(htmlLen) textLen=\(textLen) isSecure=\(isSecure) errors=\(errorCount) pid=\(pid) hostRssKB=\(rssKb)\(liveExtra)")
                            if errorCount > 0, let errs = obj["errors"] {
                                print("WEBVIEW_SMOKE_ERRORS: \(errs)")
                            }
                            fflush(stdout)
                            agentsdock_desktop_host_stop(self.hostHandle)
                            self.hostHandle = 0
                            exit(errorCount == 0 ? 0 : 3)
                        }
                        return
                    }
                }
                if attempts >= 40 {
                    fputs("WEBVIEW_SMOKE_TIMEOUT: value=\(String(describing: value)) err=\(String(describing: err))\n", stderr)
                    agentsdock_desktop_host_stop(self.hostHandle)
                    self.hostHandle = 0
                    exit(4)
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
        return appSupport.appendingPathComponent("AgentsDockWebView").path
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

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let delegate = AgentsDockWebViewDelegate()
app.delegate = delegate
app.run()
