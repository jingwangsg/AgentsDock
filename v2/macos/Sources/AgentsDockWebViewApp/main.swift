import AppKit
import CAgentsDockDesktopHost
import Foundation
import UniformTypeIdentifiers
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
final class AgentsDockWKWebView: WKWebView {
    var onContextPaste: ((AnyObject?, Any?) -> Void)?

    @MainActor
    private final class PasteMenuProxy: NSObject {
        weak var originalTarget: AnyObject?
        let onPaste: (AnyObject?, Any?) -> Void

        init(originalTarget: AnyObject?, onPaste: @escaping (AnyObject?, Any?) -> Void) {
            self.originalTarget = originalTarget
            self.onPaste = onPaste
        }

        @objc func handleContextPaste(_ sender: Any?) {
            onPaste(originalTarget, sender)
        }
    }

    private var pasteMenuProxies: [PasteMenuProxy] = []

    override func willOpenMenu(_ menu: NSMenu, with event: NSEvent) {
        pasteMenuProxies.removeAll()
        if let hook = onContextPaste {
            for item in menu.items {
                if let action = item.action,
                   action == #selector(NSText.paste(_:)) {
                    let proxy = PasteMenuProxy(originalTarget: item.target, onPaste: hook)
                    pasteMenuProxies.append(proxy)
                    item.target = proxy
                    item.action = #selector(PasteMenuProxy.handleContextPaste(_:))
                }
            }
        }
        super.willOpenMenu(menu, with: event)
    }
}

@MainActor
final class AgentsDockWebViewDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate, WKScriptMessageHandler, WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate, UNUserNotificationCenterDelegate {
    private var window: NSWindow?
    private var webView: WKWebView?
    private var secondaryWindows: [NSWindow] = []
    private var windowWebViews: [ObjectIdentifier: WKWebView] = [:]
    private var hotkeyManager: GlobalHotkeyManager?
    private var hostHandle: UInt64 = 0
    private var bridgePort: UInt16 = 0
    private var bridgeToken: String = ""
    private var isSmokeTest: Bool = false
    private var notificationAuthRequested: Bool = false
    private struct PendingWindowClose {
        let requestId: String
        let timeoutWorkItem: DispatchWorkItem
    }
    private struct PendingAppTermination {
        var pendingByWindow: [ObjectIdentifier: String]
        let timeoutWorkItem: DispatchWorkItem
    }
    private struct PendingMirrorModeChange {
        let action: String
        let input: [String: Any]?
        let callerWebView: WKWebView
        let callerId: Int
        var pendingByWindow: [ObjectIdentifier: String]
        let timeoutWorkItem: DispatchWorkItem
    }

    private static let closeFlushTimeoutSeconds: TimeInterval = 5.0
    private static let launchingFileExtensions: Set<String> = [
        "app", "command", "tool", "terminal", "workflow", "action",
        "pkg", "mpkg", "jar", "py", "sh", "zsh", "bash", "pl", "rb",
    ]
    private var pendingCloses: [ObjectIdentifier: PendingWindowClose] = [:]
    private var allowedCloseWindows: Set<ObjectIdentifier> = []
    private var pendingTermination: PendingAppTermination?
    private var pendingMirrorChange: PendingMirrorModeChange?
    private var terminationApproved: Bool = false
    private var userDataDirURL: URL?
    private var webStorageFileURL: URL?
    private var persistedWebStorage: [String: String] = [:]
    private struct PendingPasteSnapshot {
        let changeCount: Int
        let capturedAt: Date
    }

    private var pendingPasteSnapshotsByWebView: [ObjectIdentifier: [String: PendingPasteSnapshot]] = [:]
    private static let pasteSnapshotTTL: TimeInterval = 2.0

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
        let userDataURL = URL(fileURLWithPath: userDataDir)
        self.userDataDirURL = userDataURL
        let storageURL = userDataURL.appendingPathComponent("web_storage.json")
        self.webStorageFileURL = storageURL
        self.persistedWebStorage = Self.loadWebStorage(from: storageURL)

        let wsCenter = NSWorkspace.shared.notificationCenter
        wsCenter.addObserver(self, selector: #selector(handleWorkspaceWillSleep(_:)), name: NSWorkspace.willSleepNotification, object: nil)
        wsCenter.addObserver(self, selector: #selector(handleWorkspaceDidWake(_:)), name: NSWorkspace.didWakeNotification, object: nil)

        setupMenuBar()
        setupWindowAndWebView()
        if !isSmokeTest {
            _ = ensureNotificationCenterConfigured()
            hotkeyManager = GlobalHotkeyManager(userDataDir: userDataDir) { [weak self] in
                self?.bringToFront()
            }
        } else {
            hotkeyManager = GlobalHotkeyManager(userDataDir: userDataDir) {}
        }

        if let url = URL(string: "http://127.0.0.1:\(port)/") {
            webView?.load(URLRequest(url: url))
        }

        if isSmokeTest {
            scheduleSmokeCheck()
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if isSmokeTest || terminationApproved {
            return .terminateNow
        }
        if pendingTermination != nil {
            return .terminateLater
        }
        let openTargets: [(ObjectIdentifier, WKWebView)] = windowWebViews.compactMap { winId, wv in
            allowedCloseWindows.contains(winId) ? nil : (winId, wv)
        }
        if openTargets.isEmpty {
            terminationApproved = true
            return .terminateNow
        }

        var pendingByWindow: [ObjectIdentifier: String] = [:]
        var requestsToEmit: [(WKWebView, String)] = []
        for (winId, wv) in openTargets {
            clearPendingClose(for: winId)
            let reqId = "quit-\(UUID().uuidString)"
            pendingByWindow[winId] = reqId
            requestsToEmit.append((wv, reqId))
        }

        let timeoutWorkItem = DispatchWorkItem { [weak self] in
            guard let self, self.pendingTermination != nil else { return }
            self.pendingTermination = nil
            self.terminationApproved = true
            for winId in self.windowWebViews.keys {
                self.allowedCloseWindows.insert(winId)
            }
            NSApp.reply(toApplicationShouldTerminate: true)
        }
        pendingTermination = PendingAppTermination(
            pendingByWindow: pendingByWindow,
            timeoutWorkItem: timeoutWorkItem
        )
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.closeFlushTimeoutSeconds, execute: timeoutWorkItem)

        for (wv, reqId) in requestsToEmit {
            emitLocalEvent(on: wv, name: "native:close-request", payload: ["requestId": reqId])
        }
        return .terminateLater
    }

    func applicationWillTerminate(_ notification: Notification) {
        NSWorkspace.shared.notificationCenter.removeObserver(self)
        if let pending = pendingTermination {
            pending.timeoutWorkItem.cancel()
            pendingTermination = nil
        }
        if let pending = pendingMirrorChange {
            pending.timeoutWorkItem.cancel()
            pendingMirrorChange = nil
        }
        hotkeyManager?.unregisterAll()
        if hostHandle != 0 {
            agentsdock_desktop_host_stop(hostHandle)
            hostHandle = 0
        }
    }

    @objc private func handleWorkspaceWillSleep(_ notification: Notification) {
        if hostHandle != 0 {
            _ = agentsdock_desktop_host_set_suspended(hostHandle, 1)
        }
    }

    @objc private func handleWorkspaceDidWake(_ notification: Notification) {
        if hostHandle != 0 {
            _ = agentsdock_desktop_host_set_suspended(hostHandle, 0)
        }
    }

    private func activeWindow() -> NSWindow? {
        if let key = NSApp.keyWindow, windowWebViews[ObjectIdentifier(key)] != nil {
            return key
        }
        if let visible = NSApp.windows.first(where: { $0.isVisible && windowWebViews[ObjectIdentifier($0)] != nil }) {
            return visible
        }
        if let primary = window, windowWebViews[ObjectIdentifier(primary)] != nil {
            return primary
        }
        return secondaryWindows.first(where: { windowWebViews[ObjectIdentifier($0)] != nil })
    }

    private func activeWebView() -> WKWebView? {
        if let win = activeWindow(), let wv = windowWebViews[ObjectIdentifier(win)] {
            return wv
        }
        if let primary = window, let wv = windowWebViews[ObjectIdentifier(primary)] {
            return wv
        }
        return windowWebViews.values.first
    }

    func bringToFront() {
        NSApp.activate(ignoringOtherApps: true)
        if let target = activeWindow() {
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
        let winId = ObjectIdentifier(sender)
        if isSmokeTest || terminationApproved || allowedCloseWindows.remove(winId) != nil {
            clearPendingClose(for: winId)
            return true
        }
        guard let targetWv = windowWebViews[winId] else {
            clearPendingClose(for: winId)
            return true
        }
        if pendingCloses[winId] != nil {
            return false
        }
        let reqId = "close-\(UUID().uuidString)"
        let timeoutWorkItem = DispatchWorkItem { [weak self, weak sender] in
            guard let self, let sender else { return }
            let id = ObjectIdentifier(sender)
            guard self.pendingCloses[id]?.requestId == reqId else { return }
            self.pendingCloses.removeValue(forKey: id)
            self.allowedCloseWindows.insert(id)
            sender.close()
        }
        pendingCloses[winId] = PendingWindowClose(requestId: reqId, timeoutWorkItem: timeoutWorkItem)
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.closeFlushTimeoutSeconds, execute: timeoutWorkItem)
        emitLocalEvent(on: targetWv, name: "native:close-request", payload: ["requestId": reqId])
        return false
    }

    func windowWillClose(_ notification: Notification) {
        guard let closingWindow = notification.object as? NSWindow else { return }
        let winId = ObjectIdentifier(closingWindow)
        clearPendingClose(for: winId)
        allowedCloseWindows.remove(winId)
        secondaryWindows.removeAll { $0 === closingWindow }
        if let closed = windowWebViews.removeValue(forKey: winId) {
            pendingPasteSnapshotsByWebView.removeValue(forKey: ObjectIdentifier(closed))
        }

        if window === closingWindow {
            if let promoted = secondaryWindows.first(where: { windowWebViews[ObjectIdentifier($0)] != nil }) {
                secondaryWindows.removeAll { $0 === promoted }
                window = promoted
                webView = windowWebViews[ObjectIdentifier(promoted)]
            } else {
                window = nil
                webView = nil
            }
        }

        if var pending = pendingTermination, pending.pendingByWindow.removeValue(forKey: winId) != nil {
            if pending.pendingByWindow.isEmpty {
                pending.timeoutWorkItem.cancel()
                pendingTermination = nil
                terminationApproved = true
                NSApp.reply(toApplicationShouldTerminate: true)
            } else {
                pendingTermination = pending
            }
        }
        if var pendingMirror = pendingMirrorChange, pendingMirror.pendingByWindow.removeValue(forKey: winId) != nil {
            if pendingMirror.pendingByWindow.isEmpty {
                pendingMirror.timeoutWorkItem.cancel()
                pendingMirrorChange = nil
                applyMirrorModeChangeAndRelaunch(pendingMirror)
            } else {
                pendingMirrorChange = pendingMirror
            }
        }
    }

    private func clearPendingClose(for winId: ObjectIdentifier) {
        if let pending = pendingCloses.removeValue(forKey: winId) {
            pending.timeoutWorkItem.cancel()
        }
    }

    private static func loadWebStorage(from url: URL) -> [String: String] {
        guard let data = try? Data(contentsOf: url),
              let raw = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return [:]
        }
        var out: [String: String] = [:]
        for (k, v) in raw {
            if let str = v as? String {
                out[k] = str
            }
        }
        return out
    }

    private func persistWebStorageToDisk() {
        guard let url = webStorageFileURL else { return }
        do {
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            let data = try JSONSerialization.data(withJSONObject: persistedWebStorage, options: [.sortedKeys])
            try data.write(to: url, options: .atomic)
            try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
        } catch {
            // Keep in-memory storage active even if disk persistence temporarily fails.
        }
    }

    private func makeConfiguredWebView(frame: NSRect) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.preferences.setValue(true, forKey: "developerExtrasEnabled")

        let contentController = WKUserContentController()
        let preload = PreloadBridgeScript.make(
            port: bridgePort,
            bridgeToken: bridgeToken,
            smokeTest: isSmokeTest,
            initialWebStorage: persistedWebStorage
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

        let wv = AgentsDockWKWebView(frame: frame, configuration: config)
        wv.onContextPaste = { [weak self, weak wv] target, sender in
            self?.dispatchPaste(in: wv, to: target, from: sender)
        }
        wv.autoresizingMask = [.width, .height]
        wv.navigationDelegate = self
        wv.uiDelegate = self
        wv.allowsBackForwardNavigationGestures = false
        return wv
    }

    private func setupWindowAndWebView() {
        let frame = NSRect(x: 0, y: 0, width: 1360, height: 860)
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
        win.setFrameAutosaveName("AgentsDockMainWindow")
        if !win.setFrameUsingName("AgentsDockMainWindow") {
            win.center()
        }

        let wv = makeConfiguredWebView(frame: win.contentView!.bounds)
        win.contentView?.addSubview(wv)
        self.window = win
        self.webView = wv
        windowWebViews[ObjectIdentifier(win)] = wv

        if !isSmokeTest {
            win.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        } else {
            win.orderBack(nil)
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

    private func makeMenuCommandItem(
        title: String,
        command: String,
        keyEquivalent: String,
        modifiers: NSEvent.ModifierFlags = [.command]
    ) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: #selector(handleMenuCommand(_:)), keyEquivalent: keyEquivalent)
        item.keyEquivalentModifierMask = modifiers
        item.target = self
        item.representedObject = command
        return item
    }

    @objc private func handleMenuCommand(_ sender: NSMenuItem) {
        guard let command = sender.representedObject as? String,
              let activeWv = activeWebView() else { return }
        emitLocalEvent(on: activeWv, name: "native:menu", payload: ["command": command])
    }

    private func setupMenuBar() {
        let mainMenu = NSMenu()
        let downArrowKey = String(UnicodeScalar(NSDownArrowFunctionKey)!)

        // App menu
        let appMenuItem = NSMenuItem()
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "About AgentsDock", action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), keyEquivalent: "")
        appMenu.addItem(.separator())
        appMenu.addItem(makeMenuCommandItem(title: "Check for Updates…", command: "check-update", keyEquivalent: "", modifiers: []))
        appMenu.addItem(makeMenuCommandItem(title: "Settings…", command: "settings", keyEquivalent: ","))
        appMenu.addItem(.separator())
        appMenu.addItem(withTitle: "Hide AgentsDock", action: #selector(NSApplication.hide(_:)), keyEquivalent: "h")
        appMenu.addItem(withTitle: "Quit AgentsDock", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appMenuItem.submenu = appMenu
        mainMenu.addItem(appMenuItem)

        // File menu
        let fileMenuItem = NSMenuItem()
        let fileMenu = NSMenu(title: "File")
        fileMenu.addItem(makeMenuCommandItem(title: "New Chat", command: "new-chat", keyEquivalent: "n"))
        let newWinItem = NSMenuItem(title: "New Window", action: #selector(openNewWindow), keyEquivalent: "n")
        newWinItem.keyEquivalentModifierMask = [.command, .shift]
        newWinItem.target = self
        fileMenu.addItem(newWinItem)
        fileMenu.addItem(makeMenuCommandItem(title: "Open Workspace File", command: "open-workspace-file", keyEquivalent: "o"))
        fileMenu.addItem(makeMenuCommandItem(title: "Attach Files…", command: "attach-files", keyEquivalent: "o", modifiers: [.command, .shift]))
        fileMenu.addItem(.separator())
        fileMenu.addItem(makeMenuCommandItem(title: "Close", command: "close-surface", keyEquivalent: "w"))
        let closeWinItem = NSMenuItem(title: "Close Window", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
        closeWinItem.keyEquivalentModifierMask = [.command, .shift]
        fileMenu.addItem(closeWinItem)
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
        let pasteItem = NSMenuItem(title: "Paste", action: #selector(handlePasteMenuAction(_:)), keyEquivalent: "v")
        pasteItem.target = self
        editMenu.addItem(pasteItem)
        editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        editMenuItem.submenu = editMenu
        mainMenu.addItem(editMenuItem)

        // Chat menu
        let chatMenuItem = NSMenuItem()
        let chatMenu = NSMenu(title: "Chat")
        chatMenu.addItem(makeMenuCommandItem(title: "Switch Chat", command: "find-chat", keyEquivalent: "p"))
        chatMenu.addItem(makeMenuCommandItem(title: "Rename Chat", command: "rename-chat", keyEquivalent: "r"))
        chatMenu.addItem(makeMenuCommandItem(title: "Find in Chat", command: "find-in-current-chat", keyEquivalent: "f"))
        chatMenu.addItem(makeMenuCommandItem(title: "Next Workspace Tab", command: "next-workspace-tab", keyEquivalent: "\t", modifiers: [.control]))
        chatMenu.addItem(makeMenuCommandItem(title: "Previous Workspace Tab", command: "previous-workspace-tab", keyEquivalent: "\t", modifiers: [.control, .shift]))
        chatMenu.addItem(.separator())
        chatMenu.addItem(makeMenuCommandItem(title: "Toggle Inspector", command: "toggle-inspector", keyEquivalent: "l"))
        chatMenu.addItem(makeMenuCommandItem(title: "Jump to Latest", command: "jump-latest", keyEquivalent: downArrowKey))
        chatMenuItem.submenu = chatMenu
        mainMenu.addItem(chatMenuItem)

        // Server menu
        let serverMenuItem = NSMenuItem()
        let serverMenu = NSMenu(title: "Server")
        serverMenu.addItem(makeMenuCommandItem(title: "Next Server", command: "next-server", keyEquivalent: "]", modifiers: [.option, .shift]))
        serverMenu.addItem(makeMenuCommandItem(title: "Previous Server", command: "previous-server", keyEquivalent: "[", modifiers: [.option, .shift]))
        serverMenuItem.submenu = serverMenu
        mainMenu.addItem(serverMenuItem)

        // View menu (Cmd+R is Rename Chat, so Reload uses Option+Cmd+R)
        let viewMenuItem = NSMenuItem()
        let viewMenu = NSMenu(title: "View")
        let reloadItem = NSMenuItem(title: "Reload", action: #selector(reloadWebView), keyEquivalent: "r")
        reloadItem.keyEquivalentModifierMask = [.command, .option]
        reloadItem.target = self
        viewMenu.addItem(reloadItem)
        viewMenuItem.submenu = viewMenu
        mainMenu.addItem(viewMenuItem)

        // Window menu
        let windowMenuItem = NSMenuItem()
        let windowMenu = NSMenu(title: "Window")
        windowMenu.addItem(withTitle: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m")
        windowMenu.addItem(withTitle: "Zoom", action: #selector(NSWindow.performZoom(_:)), keyEquivalent: "")
        windowMenu.addItem(.separator())
        windowMenu.addItem(withTitle: "Bring All to Front", action: #selector(NSApplication.arrangeInFront(_:)), keyEquivalent: "")
        windowMenuItem.submenu = windowMenu
        mainMenu.addItem(windowMenuItem)

        NSApp.mainMenu = mainMenu
        NSApp.windowsMenu = windowMenu
    }

    private func consumePasteSnapshot(_ key: ObjectIdentifier, actionID: String) -> Int? {
        guard let snapshot = pendingPasteSnapshotsByWebView[key]?.removeValue(forKey: actionID) else { return nil }
        if pendingPasteSnapshotsByWebView[key]?.isEmpty == true {
            pendingPasteSnapshotsByWebView.removeValue(forKey: key)
        }
        guard Date().timeIntervalSince(snapshot.capturedAt) <= Self.pasteSnapshotTTL else { return nil }
        return snapshot.changeCount
    }

    private func dispatchPaste(in webView: WKWebView?, to target: AnyObject?, from sender: Any?) {
        let paste = #selector(NSText.paste(_:))
        guard let webView else {
            NSApp.sendAction(paste, to: target, from: sender)
            return
        }
        let key = ObjectIdentifier(webView)
        let id = UUID().uuidString
        pendingPasteSnapshotsByWebView[key, default: [:]][id] = PendingPasteSnapshot(
            changeCount: NSPasteboard.general.changeCount, capturedAt: Date()
        )
        // AppKit can accept Paste without producing a DOM event. Bracket that action in
        // the web process so its snapshot can never be consumed by the next paste.
        webView.evaluateJavaScript("window.__agentsDockPasteAction = '\(id)'", completionHandler: nil)
        if !NSApp.sendAction(paste, to: target, from: sender) {
            _ = consumePasteSnapshot(key, actionID: id)
        }
        webView.evaluateJavaScript("if (window.__agentsDockPasteAction === '\(id)') window.__agentsDockPasteAction = null") { [weak self] _, _ in
            _ = self?.consumePasteSnapshot(key, actionID: id)
        }
    }

    @objc private func handlePasteMenuAction(_ sender: Any?) {
        dispatchPaste(in: activeWebView(), to: nil, from: sender)
    }

    @objc private func reloadWebView() {
        activeWebView()?.reload()
    }

    static func isTrustedBridgeOrigin(
        isMainFrame: Bool,
        protocol proto: String,
        host: String,
        port: Int,
        bridgePort: UInt16
    ) -> Bool {
        guard isMainFrame, bridgePort != 0 else { return false }
        return proto.lowercased() == "http" && host == "127.0.0.1" && port == Int(bridgePort)
    }

    static func isAllowedMainFrameNavigationURL(_ url: URL?, bridgePort: UInt16) -> Bool {
        guard let url else { return false }
        if url.absoluteString == "about:blank" {
            return true
        }
        guard bridgePort != 0,
              url.user == nil,
              url.password == nil,
              let scheme = url.scheme?.lowercased(),
              scheme == "http",
              let host = url.host?.lowercased(),
              host == "127.0.0.1",
              url.port == Int(bridgePort) else {
            return false
        }
        return true
    }

    static func supportsUserNotifications(bundle: Bundle = .main) -> Bool {
        bundle.bundleURL.pathExtension == "app" && bundle.bundleIdentifier != nil
    }

    private func ensureNotificationCenterConfigured() -> UNUserNotificationCenter? {
        guard Self.supportsUserNotifications() else { return nil }
        let center = UNUserNotificationCenter.current()
        if center.delegate !== self {
            center.delegate = self
        }
        if !notificationAuthRequested {
            notificationAuthRequested = true
            center.requestAuthorization(options: [.alert, .sound, .badge]) { _, _ in }
        }
        return center
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound])
    }

    private func openOrRevealSafeLocalPath(
        raw: String,
        notFoundPrefix: String,
        openErrorPrefix: String,
        on targetWebView: WKWebView,
        id: Int
    ) {
        let expanded = NSString(string: raw).expandingTildeInPath
        guard expanded.hasPrefix("/") else {
            resolveNative(on: targetWebView, id: id, ok: false, error: "File path must be absolute: \(raw)")
            return
        }
        let originalURL = URL(fileURLWithPath: expanded)
        let resolvedURL = originalURL.resolvingSymlinksInPath()
        var isDir: ObjCBool = false
        guard FileManager.default.fileExists(atPath: resolvedURL.path, isDirectory: &isDir) else {
            resolveNative(on: targetWebView, id: id, ok: false, error: "\(notFoundPrefix): \(expanded)")
            return
        }
        let resolvedExt = resolvedURL.pathExtension.lowercased()
        let originalExt = originalURL.pathExtension.lowercased()
        let isExecutableFile = !isDir.boolValue && FileManager.default.isExecutableFile(atPath: resolvedURL.path)
        if Self.launchingFileExtensions.contains(resolvedExt)
            || Self.launchingFileExtensions.contains(originalExt)
            || isExecutableFile {
            NSWorkspace.shared.activateFileViewerSelecting([resolvedURL])
            resolveNative(on: targetWebView, id: id, ok: true, result: true)
            return
        }
        if NSWorkspace.shared.open(resolvedURL) {
            resolveNative(on: targetWebView, id: id, ok: true, result: true)
        } else {
            resolveNative(on: targetWebView, id: id, ok: false, error: "\(openErrorPrefix): \(expanded)")
        }
    }

    // Handle native macOS IPC calls from window.agentsDock.native / files.
    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        // Strictly reject messages from subframes (sandboxed Canvas/Browser iframes) or non-bridge origins.
        let origin = message.frameInfo.securityOrigin
        guard Self.isTrustedBridgeOrigin(
            isMainFrame: message.frameInfo.isMainFrame,
            protocol: origin.protocol,
            host: origin.host,
            port: origin.port,
            bridgePort: bridgePort
        ) else {
            return
        }
        guard let body = message.body as? [String: Any],
              let id = body["id"] as? Int,
              let channel = body["channel"] as? String else { return }
        let args = body["args"] as? [Any] ?? []
        guard let targetWebView = message.webView ?? activeWebView() else { return }
        let targetWindow = targetWebView.window ?? activeWindow()

        switch channel {
        case "native:web-storage:set":
            if let key = args.first as? String, args.count >= 2, let value = args[1] as? String {
                persistedWebStorage[key] = value
                persistWebStorageToDisk()
            }
            if id > 0 { resolveNative(on: targetWebView, id: id, ok: true, result: true) }

        case "native:web-storage:remove":
            if let key = args.first as? String {
                persistedWebStorage.removeValue(forKey: key)
                persistWebStorageToDisk()
            }
            if id > 0 { resolveNative(on: targetWebView, id: id, ok: true, result: true) }

        case "native:web-storage:clear":
            persistedWebStorage.removeAll()
            persistWebStorageToDisk()
            if id > 0 { resolveNative(on: targetWebView, id: id, ok: true, result: true) }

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
            guard let manager = hotkeyManager else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Hotkey manager unavailable")
                return
            }
            do {
                let payload = try manager.setAccelerator(args.first)
                resolveNative(on: targetWebView, id: id, ok: true, result: payload)
            } catch {
                resolveNative(on: targetWebView, id: id, ok: false, error: error.localizedDescription)
            }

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

        case "native:file-exists":
            if let raw = args.first as? String, !raw.isEmpty {
                let expanded = NSString(string: raw).expandingTildeInPath
                resolveNative(on: targetWebView, id: id, ok: true, result: FileManager.default.fileExists(atPath: expanded))
            } else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
            }

        case "native:open-file-path":
            guard let raw = args.first as? String, !raw.isEmpty else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Missing file path")
                return
            }
            openOrRevealSafeLocalPath(
                raw: raw,
                notFoundPrefix: "File not found",
                openErrorPrefix: "Could not open file",
                on: targetWebView,
                id: id
            )

        case "native:open-local-path":
            guard let raw = args.first as? String, !raw.isEmpty else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Missing local file path")
                return
            }
            openOrRevealSafeLocalPath(
                raw: raw,
                notFoundPrefix: "Not found on this computer",
                openErrorPrefix: "Could not open local path",
                on: targetWebView,
                id: id
            )

        case "native:show-item":
            if let path = args.first as? String, !path.isEmpty {
                let expanded = NSString(string: path).expandingTildeInPath
                guard FileManager.default.fileExists(atPath: expanded) else {
                    resolveNative(on: targetWebView, id: id, ok: true, result: false)
                    return
                }
                NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: expanded)])
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
            } else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
            }

        case "native:save-text-file":
            guard let content = args.first as? String else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Missing text content to save")
                return
            }
            guard let targetWindow else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "No active window")
                return
            }
            let suggestedName = (args.count > 1 ? args[1] as? String : nil)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let panel = NSSavePanel()
            if let downloadsDir = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first {
                panel.directoryURL = downloadsDir
            }
            if let name = suggestedName, !name.isEmpty {
                panel.nameFieldStringValue = URL(fileURLWithPath: name).lastPathComponent
            }
            if args.count > 2, let exts = args[2] as? [String], !exts.isEmpty {
                let types = exts.compactMap { UTType(filenameExtension: $0) }
                if !types.isEmpty {
                    panel.allowedContentTypes = types
                    panel.allowsOtherFileTypes = true
                }
            }
            panel.beginSheetModal(for: targetWindow) { [weak self] resp in
                guard let self else { return }
                guard resp == .OK, let url = panel.url else {
                    self.resolveNative(on: targetWebView, id: id, ok: true, result: NSNull())
                    return
                }
                do {
                    try content.write(to: url, atomically: true, encoding: .utf8)
                    self.resolveNative(on: targetWebView, id: id, ok: true, result: url.path)
                } catch {
                    self.resolveNative(on: targetWebView, id: id, ok: false, error: error.localizedDescription)
                }
            }

        case "native:open-in-zed":
            guard let input = args.first as? [String: Any] else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Invalid open-in-zed request")
                return
            }
            let target: String
            do {
                target = try Self.buildZedTarget(from: input)
            } catch {
                resolveNative(on: targetWebView, id: id, ok: false, error: error.localizedDescription)
                return
            }
            guard let cliPath = Self.findZedCLI() else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Zed CLI not found. Install Zed and run \"Install CLI\" from its Zed menu.")
                return
            }
            let sshHost = (input["sshHost"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let hostAlias = (input["hostAlias"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let tunnelPort = (input["tunnelPort"] as? NSNumber).flatMap { (1...65535).contains($0.intValue) ? $0.intValue : nil }
            let sshUser = (input["sshUser"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let wv = targetWebView
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                do {
                    if !hostAlias.isEmpty && !sshHost.isEmpty {
                        try Self.prepareSshHostAlias(
                            alias: hostAlias,
                            sshHost: sshHost,
                            tunnelPort: tunnelPort,
                            sshUser: sshUser
                        )
                    }
                } catch {
                    let msg = error.localizedDescription
                    DispatchQueue.main.async { [weak self] in
                        self?.resolveNative(on: wv, id: id, ok: false, error: msg)
                    }
                    return
                }
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: cliPath)
                proc.arguments = [target]
                let errPipe = Pipe()
                proc.standardError = errPipe
                proc.standardOutput = FileHandle.nullDevice
                do {
                    try proc.run()
                } catch {
                    let msg = error.localizedDescription
                    DispatchQueue.main.async { [weak self] in
                        self?.resolveNative(on: wv, id: id, ok: false, error: msg)
                    }
                    return
                }
                let timeoutWork = DispatchWorkItem {
                    if proc.isRunning {
                        proc.terminate()
                    }
                }
                DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 15.0, execute: timeoutWork)
                let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
                proc.waitUntilExit()
                timeoutWork.cancel()
                let errText = String(data: errData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                let status = proc.terminationStatus
                let reason = proc.terminationReason
                DispatchQueue.main.async { [weak self] in
                    if reason == .exit && status == 0 {
                        self?.resolveNative(on: wv, id: id, ok: true, result: true)
                    } else {
                        let detail = errText.isEmpty ? "Zed CLI exited with status \(status)" : errText
                        self?.resolveNative(on: wv, id: id, ok: false, error: detail)
                    }
                }
            }

        case "native:set-badge":
            let count = (args.first as? Int) ?? 0
            NSApp.dockTile.badgeLabel = count > 0 ? "\(count)" : nil
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:notify":
            if let payload = args.first as? [String: Any],
               let center = ensureNotificationCenterConfigured() {
                let title = (payload["title"] as? String) ?? "AgentsDock"
                let text = (payload["body"] as? String) ?? ""
                let content = UNMutableNotificationContent()
                content.title = title
                content.body = text
                let req = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
                center.add(req)
            }
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:log":
            resolveNative(on: targetWebView, id: id, ok: true, result: true)

        case "native:close-window":
            guard let targetWindow else {
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
                return
            }
            let winId = ObjectIdentifier(targetWindow)
            clearPendingClose(for: winId)
            allowedCloseWindows.insert(winId)
            resolveNative(on: targetWebView, id: id, ok: true, result: true)
            DispatchQueue.main.async { [weak targetWindow] in
                targetWindow?.close()
            }

        case "native:change-mirror-mode":
            guard let payload = args.first as? [String: Any],
                  let action = payload["action"] as? String,
                  action == "start" || action == "stop" else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Invalid mirror mode request.")
                return
            }
            let input = payload["input"] as? [String: Any]
            if action == "start" && input == nil {
                resolveNative(on: targetWebView, id: id, ok: false, error: "Mirror hub settings are required.")
                return
            }
            if let existing = pendingMirrorChange {
                existing.timeoutWorkItem.cancel()
                pendingMirrorChange = nil
                resolveNative(
                    on: existing.callerWebView,
                    id: existing.callerId,
                    ok: false,
                    error: "AgentsDock could not close cleanly to change mirror mode. Save your open edits and try again."
                )
            }
            let openTargets: [(ObjectIdentifier, WKWebView)] = windowWebViews.compactMap { winId, wv in
                allowedCloseWindows.contains(winId) ? nil : (winId, wv)
            }
            if openTargets.isEmpty {
                let immediate = PendingMirrorModeChange(
                    action: action,
                    input: input,
                    callerWebView: targetWebView,
                    callerId: id,
                    pendingByWindow: [:],
                    timeoutWorkItem: DispatchWorkItem {}
                )
                applyMirrorModeChangeAndRelaunch(immediate)
                return
            }
            var pendingByWindow: [ObjectIdentifier: String] = [:]
            var requestsToEmit: [(WKWebView, String)] = []
            for (winId, wv) in openTargets {
                clearPendingClose(for: winId)
                let reqId = "mirror-\(UUID().uuidString)"
                pendingByWindow[winId] = reqId
                requestsToEmit.append((wv, reqId))
            }
            let timeoutWorkItem = DispatchWorkItem { [weak self] in
                guard let self, let pending = self.pendingMirrorChange else { return }
                self.pendingMirrorChange = nil
                self.applyMirrorModeChangeAndRelaunch(pending)
            }
            pendingMirrorChange = PendingMirrorModeChange(
                action: action,
                input: input,
                callerWebView: targetWebView,
                callerId: id,
                pendingByWindow: pendingByWindow,
                timeoutWorkItem: timeoutWorkItem
            )
            DispatchQueue.main.asyncAfter(deadline: .now() + Self.closeFlushTimeoutSeconds, execute: timeoutWorkItem)
            for (wv, reqId) in requestsToEmit {
                emitLocalEvent(on: wv, name: "native:close-request", payload: ["requestId": reqId])
            }

        case "native:close-flush-complete":
            guard let targetWindow, let requestId = args.first as? String else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
                return
            }
            let winId = ObjectIdentifier(targetWindow)
            let saved = (args.count > 1 ? args[1] as? Bool : nil) ?? true
            if var pendingMirror = pendingMirrorChange, pendingMirror.pendingByWindow[winId] == requestId {
                pendingMirror.pendingByWindow.removeValue(forKey: winId)
                if !saved {
                    pendingMirror.timeoutWorkItem.cancel()
                    pendingMirrorChange = nil
                    resolveNative(on: targetWebView, id: id, ok: true, result: false)
                    resolveNative(
                        on: pendingMirror.callerWebView,
                        id: pendingMirror.callerId,
                        ok: false,
                        error: "AgentsDock could not close cleanly to change mirror mode. Save your open edits and try again."
                    )
                    return
                }
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
                if pendingMirror.pendingByWindow.isEmpty {
                    pendingMirror.timeoutWorkItem.cancel()
                    pendingMirrorChange = nil
                    applyMirrorModeChangeAndRelaunch(pendingMirror)
                } else {
                    pendingMirrorChange = pendingMirror
                }
                return
            }
            if var pendingTerm = pendingTermination, pendingTerm.pendingByWindow[winId] == requestId {
                pendingTerm.pendingByWindow.removeValue(forKey: winId)
                if !saved {
                    pendingTerm.timeoutWorkItem.cancel()
                    pendingTermination = nil
                    terminationApproved = false
                    resolveNative(on: targetWebView, id: id, ok: true, result: false)
                    NSApp.reply(toApplicationShouldTerminate: false)
                    return
                }
                resolveNative(on: targetWebView, id: id, ok: true, result: true)
                if pendingTerm.pendingByWindow.isEmpty {
                    pendingTerm.timeoutWorkItem.cancel()
                    pendingTermination = nil
                    terminationApproved = true
                    for openId in windowWebViews.keys {
                        allowedCloseWindows.insert(openId)
                    }
                    NSApp.reply(toApplicationShouldTerminate: true)
                } else {
                    pendingTermination = pendingTerm
                }
                return
            }
            guard let pending = pendingCloses[winId],
                  pending.requestId == requestId else {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
                return
            }
            clearPendingClose(for: winId)
            if !saved {
                resolveNative(on: targetWebView, id: id, ok: true, result: false)
                return
            }
            allowedCloseWindows.insert(winId)
            resolveNative(on: targetWebView, id: id, ok: true, result: true)
            DispatchQueue.main.async { [weak targetWindow] in
                targetWindow?.close()
            }

        case "files:choose", "native:pick-files":
            guard let targetWindow else {
                resolveNative(on: targetWebView, id: id, ok: true, result: [])
                return
            }
            let panel = NSOpenPanel()
            panel.canChooseFiles = true
            panel.canChooseDirectories = false
            panel.allowsMultipleSelection = true
            panel.beginSheetModal(for: targetWindow) { [weak self] resp in
                guard let self else { return }
                let paths = resp == .OK ? panel.urls.map { $0.path } : []
                if self.hostHandle != 0 {
                    for path in paths {
                        _ = path.withCString { cPath in
                            agentsdock_desktop_host_admit_upload_path(self.hostHandle, cPath)
                        }
                    }
                }
                self.resolveNative(on: targetWebView, id: id, ok: true, result: paths)
            }

        case "files:clipboard-change-count":
            let count = (args.first as? String).flatMap {
                consumePasteSnapshot(ObjectIdentifier(targetWebView), actionID: $0)
            }
            self.resolveNative(on: targetWebView, id: id, ok: true, result: count ?? NSNull())

        case "files:read-clipboard":
            let explicitExpected = (args.first as? NSNumber)?.intValue
            guard let expectedChangeCount = explicitExpected else {
                self.resolveNative(
                    on: targetWebView,
                    id: id,
                    ok: false,
                    error: "Clipboard changed while pasting. Please paste again."
                )
                return
            }
            let stagedDir = (userDataDirURL ?? FileManager.default.temporaryDirectory).appendingPathComponent("staged")
            guard let items = Self.readClipboardFilesIfUnchanged(
                from: NSPasteboard.general,
                stagedDir: stagedDir,
                expectedChangeCount: expectedChangeCount
            ) else {
                self.resolveNative(
                    on: targetWebView,
                    id: id,
                    ok: false,
                    error: "Could not paste all files. Check that the files are readable and copy them again."
                )
                return
            }
            if self.hostHandle != 0 {
                for item in items {
                    if let path = item["path"] {
                        _ = path.withCString { cPath in
                            agentsdock_desktop_host_admit_upload_path(self.hostHandle, cPath)
                        }
                    }
                }
            }
            self.resolveNative(on: targetWebView, id: id, ok: true, result: items)

        case "native:pick-team-secret":
            guard let targetWindow else {
                resolveNative(on: targetWebView, id: id, ok: false, error: "No active window")
                return
            }
            let purpose = ((args.first as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)).flatMap {
                $0.isEmpty ? nil : $0
            } ?? "invitation_token"
            let panel = NSOpenPanel()
            panel.canChooseFiles = true
            panel.canChooseDirectories = false
            panel.allowsMultipleSelection = false
            if purpose == "device_recovery_proof" {
                panel.title = "Select device recovery proof"
                panel.message = "Choose the file containing your Team Hub device recovery proof."
            } else {
                panel.title = "Select invitation token"
                panel.message = "Choose the file containing your Team Hub invitation token."
            }
            panel.beginSheetModal(for: targetWindow) { [weak self] resp in
                guard let self else { return }
                guard resp == .OK, let url = panel.url else {
                    self.resolveNative(on: targetWebView, id: id, ok: false, error: "Secret file selection was canceled.")
                    return
                }
                guard self.hostHandle != 0 else {
                    self.resolveNative(on: targetWebView, id: id, ok: false, error: "Desktop host is not running.")
                    return
                }
                do {
                    let attrs = try FileManager.default.attributesOfItem(atPath: url.path)
                    if let fileSize = (attrs[.size] as? NSNumber)?.intValue, fileSize > 65_536 {
                        self.resolveNative(on: targetWebView, id: id, ok: false, error: "Selected secret file is too large.")
                        return
                    }
                    let rawData = try Data(contentsOf: url)
                    guard let text = String(data: rawData, encoding: .utf8) else {
                        self.resolveNative(on: targetWebView, id: id, ok: false, error: "Selected secret file is not valid UTF-8 text.")
                        return
                    }
                    let secret = text.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !secret.isEmpty else {
                        self.resolveNative(on: targetWebView, id: id, ok: false, error: "Selected secret file is empty.")
                        return
                    }
                    let rawPtr: UnsafeMutablePointer<CChar>? = purpose.withCString { cPurpose in
                        secret.withCString { cSecret in
                            agentsdock_desktop_host_store_ephemeral_secret(self.hostHandle, cPurpose, cSecret)
                        }
                    }
                    guard let ptr = rawPtr else {
                        self.resolveNative(on: targetWebView, id: id, ok: false, error: "Failed to store secret in desktop host.")
                        return
                    }
                    defer { agentsdock_desktop_host_free_string(ptr) }
                    let returned = String(cString: ptr).trimmingCharacters(in: .whitespacesAndNewlines)
                    let secretHandle: String?
                    if returned.hasPrefix("{"),
                       let data = returned.data(using: .utf8),
                       let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                        if let ok = obj["ok"] as? Bool, !ok {
                            let errMsg = (obj["error"] as? String) ?? "Failed to store secret in desktop host."
                            self.resolveNative(on: targetWebView, id: id, ok: false, error: errMsg)
                            return
                        }
                        secretHandle = (obj["secretHandle"] as? String)
                            ?? (obj["secret_handle"] as? String)
                            ?? (obj["handle"] as? String)
                    } else {
                        secretHandle = returned
                    }
                    guard let handle = secretHandle?.trimmingCharacters(in: .whitespacesAndNewlines), !handle.isEmpty else {
                        self.resolveNative(on: targetWebView, id: id, ok: false, error: "Desktop host returned an empty secret handle.")
                        return
                    }
                    self.resolveNative(on: targetWebView, id: id, ok: true, result: ["secretHandle": handle])
                } catch {
                    self.resolveNative(on: targetWebView, id: id, ok: false, error: error.localizedDescription)
                }
            }

        case "files:save":
            guard let targetWindow else {
                resolveNative(on: targetWebView, id: id, ok: true, result: NSNull())
                return
            }
            let panel = NSSavePanel()
            panel.canCreateDirectories = true
            if let file = args.count > 1 ? args[1] as? [String: Any] : nil {
                let rawName = [
                    file["filename"] as? String,
                    file["name"] as? String,
                    file["path"] as? String,
                ]
                .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
                .first { !$0.isEmpty }
                if let rawName {
                    panel.nameFieldStringValue = URL(fileURLWithPath: rawName).lastPathComponent
                }
            }
            panel.beginSheetModal(for: targetWindow) { [weak self] resp in
                guard let self else { return }
                let savedPath = resp == .OK ? panel.url?.path : nil
                self.resolveNative(on: targetWebView, id: id, ok: true, result: (savedPath?.isEmpty == false ? savedPath! : NSNull()))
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

    private static let maxClipboardFileBytes = 64 * 1024 * 1024

    private static func mimeTypeForFileURL(_ url: URL) -> String {
        let ext = url.pathExtension.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !ext.isEmpty else { return "" }
        return UTType(filenameExtension: ext)?.preferredMIMEType ?? ""
    }

    private static func sanitizeStagedFilename(_ raw: String, fallback: String = "clipboard.png") -> String {
        let base = URL(fileURLWithPath: raw).lastPathComponent.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !base.isEmpty else { return fallback }
        let clean = String(base.map { ch in
            (ch.isASCII && (ch.isLetter || ch.isNumber || ch == "." || ch == "-" || ch == "_")) ? ch : "_"
        })
        return clean.isEmpty || clean == "." || clean == ".." ? fallback : clean
    }

    private static func writeStagedClipboardBytes(
        _ data: Data,
        filename: String,
        mimeType: String,
        stagedDir: URL
    ) -> [String: String]? {
        guard !data.isEmpty, data.count <= maxClipboardFileBytes else { return nil }
        do {
            try FileManager.default.createDirectory(at: stagedDir, withIntermediateDirectories: true)
            let prefix = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
            let safeName = sanitizeStagedFilename(filename)
            let destURL = stagedDir.appendingPathComponent("\(prefix)_\(safeName)")
            try data.write(to: destURL, options: .atomic)
            try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: destURL.path)
            return ["path": destURL.path, "type": mimeType]
        } catch {
            return nil
        }
    }

    private static func encodeImageDataAsPNG(_ data: Data) -> Data? {
        if let rep = NSBitmapImageRep(data: data),
           let png = rep.representation(using: .png, properties: [:]) {
            return png
        }
        if let image = NSImage(data: data),
           let cg = image.cgImage(forProposedRect: nil, context: nil, hints: nil) {
            return NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:])
        }
        return nil
    }

    /// Reads images or local files from `NSPasteboard` when `WKWebView` leaves `clipboardData.files`
    /// empty or unusable (e.g., `com.apple.flat-rtfd`, HTML inline data URIs, raw HEIC/WebP/BMP,
    /// extensionless/non-image Finder files, or stale `file-url` paired with valid PNG).
    /// Returns `nil` when `expectedChangeCount` was captured at paste start and the pasteboard
    /// changed before fallback ran, preventing silent upload of a newer clipboard item.
    static func readClipboardFilesIfUnchanged(
        from pasteboard: NSPasteboard,
        stagedDir: URL,
        expectedChangeCount: Int?
    ) -> [[String: String]]? {
        guard let expected = expectedChangeCount, pasteboard.changeCount == expected else {
            return nil
        }
        // WKWebView may expose no files, so only the native reader can validate a Finder batch.
        if let urls = pasteboard.readObjects(
            forClasses: [NSURL.self],
            options: [.urlReadingFileURLsOnly: true]
        ) as? [URL] {
            var fileEntries: [[String: String]] = []
            for url in urls where url.isFileURL {
                var isDir: ObjCBool = false
                if FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir),
                   !isDir.boolValue,
                   FileManager.default.isReadableFile(atPath: url.path) {
                    fileEntries.append(["path": url.path, "type": mimeTypeForFileURL(url)])
                }
            }
            // A single expired screenshot URL can still carry raw image data.
            if !fileEntries.isEmpty || urls.count > 1 {
                guard fileEntries.count == urls.count,
                      Set(urls.map(\.standardizedFileURL.path)).count == urls.count,
                      pasteboard.changeCount == expected else { return nil }
                return fileEntries
            }
        }

        let items = stageClipboardImages(from: pasteboard, stagedDir: stagedDir)
        if pasteboard.changeCount != expected {
            // Only these generated files belong to this paste. A copied URL could also point into stagedDir.
            for item in items {
                if let path = item["path"] { try? FileManager.default.removeItem(atPath: path) }
            }
            return nil
        }
        return items
    }

    private static func stageClipboardImages(from pasteboard: NSPasteboard, stagedDir: URL) -> [[String: String]] {
        // 2. Direct raw image data on pasteboard items (PNG/JPEG/GIF/WebP preserved; TIFF/HEIC/BMP -> PNG).
        let directTypes: [(NSPasteboard.PasteboardType, String, String, Bool)] = [
            (.png, "image.png", "image/png", false),
            (NSPasteboard.PasteboardType("public.jpeg"), "image.jpeg", "image/jpeg", false),
            (NSPasteboard.PasteboardType("com.compuserve.gif"), "image.gif", "image/gif", false),
            (NSPasteboard.PasteboardType("org.webmproject.webp"), "image.webp", "image/webp", false),
            (.tiff, "image.png", "image/png", true),
            (NSPasteboard.PasteboardType("public.heic"), "image.png", "image/png", true),
            (NSPasteboard.PasteboardType("com.microsoft.bmp"), "image.png", "image/png", true),
        ]
        var staged: [[String: String]] = []
        let pbItems = pasteboard.pasteboardItems ?? []
        for item in pbItems {
            for (pbType, filename, mimeType, transcodeToPNG) in directTypes {
                guard let raw = item.data(forType: pbType), !raw.isEmpty else { continue }
                let bytes = transcodeToPNG ? encodeImageDataAsPNG(raw) : raw
                if let bytes, let entry = writeStagedClipboardBytes(bytes, filename: filename, mimeType: mimeType, stagedDir: stagedDir) {
                    staged.append(entry)
                    break
                }
            }
        }
        if !staged.isEmpty {
            return staged
        }

        // 3. RTFD rich clipboard attachments (Notes, Mail, WeChat rich copy).
        for item in pbItems {
            guard let rtfd = item.data(forType: .rtfd),
                  let attr = NSAttributedString(rtfd: rtfd, documentAttributes: nil) else { continue }
            attr.enumerateAttribute(.attachment, in: NSRange(location: 0, length: attr.length), options: []) { value, _, _ in
                guard let attachment = value as? NSTextAttachment else { return }
                if let wrapper = attachment.fileWrapper, let raw = wrapper.regularFileContents, !raw.isEmpty {
                    let rawName = wrapper.preferredFilename ?? wrapper.filename ?? "clipboard.png"
                    let ext = URL(fileURLWithPath: rawName).pathExtension.lowercased()
                    let directMime: String? = switch ext {
                    case "png": "image/png"
                    case "jpg", "jpeg": "image/jpeg"
                    case "gif": "image/gif"
                    case "webp": "image/webp"
                    default: nil
                    }
                    if let mime = directMime,
                       let entry = writeStagedClipboardBytes(raw, filename: rawName, mimeType: mime, stagedDir: stagedDir) {
                        staged.append(entry)
                    } else if let png = encodeImageDataAsPNG(raw),
                              let entry = writeStagedClipboardBytes(png, filename: "image.png", mimeType: "image/png", stagedDir: stagedDir) {
                        staged.append(entry)
                    }
                } else if let img = attachment.image,
                          let cg = img.cgImage(forProposedRect: nil, context: nil, hints: nil),
                          let png = NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:]),
                          let entry = writeStagedClipboardBytes(png, filename: "image.png", mimeType: "image/png", stagedDir: stagedDir) {
                    staged.append(entry)
                }
            }
        }
        if !staged.isEmpty {
            return staged
        }

        // 4. Inline base64 data:image/... URIs inside HTML clipboard payloads (never reads file:// from HTML).
        if let regex = try? NSRegularExpression(
            pattern: #"data:image/(png|jpe?g|gif|webp);base64,([A-Za-z0-9+/=\r\n\t ]+)"#,
            options: [.caseInsensitive]
        ) {
            for item in pbItems {
                guard let html = item.string(forType: .html), !html.isEmpty else { continue }
                let nsHtml = html as NSString
                for match in regex.matches(in: html, range: NSRange(location: 0, length: nsHtml.length)) {
                    let rawSub = nsHtml.substring(with: match.range(at: 1)).lowercased()
                    let b64 = nsHtml.substring(with: match.range(at: 2))
                    guard let decoded = Data(base64Encoded: b64, options: .ignoreUnknownCharacters), !decoded.isEmpty else { continue }
                    let (ext, mime): (String, String) = switch rawSub {
                    case "jpg", "jpeg": ("jpeg", "image/jpeg")
                    case "gif": ("gif", "image/gif")
                    case "webp": ("webp", "image/webp")
                    default: ("png", "image/png")
                    }
                    if let entry = writeStagedClipboardBytes(decoded, filename: "image.\(ext)", mimeType: mime, stagedDir: stagedDir) {
                        staged.append(entry)
                    }
                }
            }
        }
        if !staged.isEmpty {
            return staged
        }

        // 5. General AppKit NSImage pasteboard representation fallback.
        if let img = NSImage(pasteboard: pasteboard),
           let cg = img.cgImage(forProposedRect: nil, context: nil, hints: nil),
           let png = NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:]),
           let entry = writeStagedClipboardBytes(png, filename: "image.png", mimeType: "image/png", stagedDir: stagedDir) {
            return [entry]
        }

        return []
    }

    private func emitLocalEvent(on wv: WKWebView, name: String, payload: Any) {
        guard let nameData = try? JSONSerialization.data(withJSONObject: [name], options: []),
              let nameArr = String(data: nameData, encoding: .utf8),
              nameArr.count >= 2,
              let payloadData = try? JSONSerialization.data(withJSONObject: [payload], options: []),
              let payloadArr = String(data: payloadData, encoding: .utf8),
              payloadArr.count >= 2 else {
            return
        }
        let nameJson = String(nameArr.dropFirst().dropLast())
        let payloadJson = String(payloadArr.dropFirst().dropLast())
        let js = "window.__agentsDockEmitEvent && window.__agentsDockEmitEvent(\(nameJson), \(payloadJson));"
        wv.evaluateJavaScript(js, completionHandler: nil)
    }

    private static func findZedCLI(
        env: [String: String] = ProcessInfo.processInfo.environment,
        homeDir: String = NSHomeDirectory(),
        isExecutable: (String) -> Bool = { FileManager.default.isExecutableFile(atPath: $0) }
    ) -> String? {
        var candidates = [
            "/opt/homebrew/bin/zed",
            "/usr/local/bin/zed",
            "\(homeDir)/.local/bin/zed",
            "/Applications/Zed.app/Contents/MacOS/cli",
        ]
        if let pathEnv = env["PATH"] {
            for dir in pathEnv.split(separator: ":") where !dir.isEmpty {
                let candidate = "\(dir)/zed"
                if !candidates.contains(candidate) {
                    candidates.append(candidate)
                }
            }
        }
        return candidates.first(where: isExecutable)
    }

    private nonisolated static let sshHostAliasPattern = #"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$"#
    private nonisolated static let sshDestinationPattern = #"^[A-Za-z0-9_.@%+:\[\]-]+$"#
    private nonisolated static let sshUserPattern = #"^[A-Za-z0-9._-]+$"#

    private nonisolated static func sshDestination(for sshHost: String) throws -> String {
        let host = sshHost.trimmingCharacters(in: .whitespacesAndNewlines)
        if host.hasPrefix("osmo@") {
            throw NSError(domain: "AgentsDockZed", code: 3, userInfo: [NSLocalizedDescriptionKey: "An osmo@ workflow is reached through `osmo workflow exec`; it has no plain SSH host."])
        }
        let stripped: String
        if host.hasPrefix("oci@") || host.hasPrefix("aws@") {
            stripped = String(host.dropFirst(4))
        } else {
            stripped = host
        }
        guard !stripped.isEmpty,
              !stripped.hasPrefix("-"),
              stripped.range(of: sshDestinationPattern, options: .regularExpression) != nil else {
            throw NSError(domain: "AgentsDockZed", code: 4, userInfo: [NSLocalizedDescriptionKey: "The SSH host for this server is invalid."])
        }
        return stripped
    }

    private nonisolated static func validateSshAlias(_ alias: String) throws {
        guard alias.range(of: sshHostAliasPattern, options: .regularExpression) != nil,
              alias != ".",
              alias != "..",
              !alias.contains("/"),
              !alias.contains("\\") else {
            throw NSError(domain: "AgentsDockZed", code: 2, userInfo: [NSLocalizedDescriptionKey: "The SSH host alias for this server is invalid."])
        }
    }

    private nonisolated static func isSingleLineConfigValue(_ value: String) -> Bool {
        !value.isEmpty && value.rangeOfCharacter(from: .newlines) == nil && !value.contains("\0")
    }

    private nonisolated static func hubSshAliasHost(alias: String, hostsDir: String) -> String? {
        guard alias.range(of: sshHostAliasPattern, options: .regularExpression) != nil else { return nil }
        let filePath = URL(fileURLWithPath: hostsDir).appendingPathComponent(alias).path
        guard let content = try? String(contentsOfFile: filePath, encoding: .utf8),
              let firstLine = content.split(separator: "\n", omittingEmptySubsequences: false).first else {
            return nil
        }
        let line = String(firstLine)
        let pattern = #"^# Added by the AgentsDock hub for the remote server \S+ \(([^()\s]+)\)\."#
        guard let regex = try? NSRegularExpression(pattern: pattern),
              let match = regex.firstMatch(in: line, range: NSRange(line.startIndex..., in: line)),
              match.numberOfRanges >= 2,
              let range = Range(match.range(at: 1), in: line) else {
            return nil
        }
        return String(line[range])
    }

    private nonisolated static func resolveSshOptions(destination: String) throws -> [String: [String]] {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/usr/bin/ssh")
        proc.arguments = ["-G", destination]
        let outPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = FileHandle.nullDevice
        try proc.run()
        let timeoutWork = DispatchWorkItem {
            if proc.isRunning { proc.terminate() }
        }
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 15.0, execute: timeoutWork)
        let data = outPipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        timeoutWork.cancel()
        guard proc.terminationReason == .exit && proc.terminationStatus == 0 else {
            throw NSError(domain: "AgentsDockZed", code: 5, userInfo: [NSLocalizedDescriptionKey: "Could not resolve SSH configuration for \(destination)."])
        }
        let output = String(data: data, encoding: .utf8) ?? ""
        var options: [String: [String]] = [:]
        for line in output.split(separator: "\n") {
            guard let spaceIdx = line.firstIndex(of: " "), spaceIdx > line.startIndex else { continue }
            let key = String(line[..<spaceIdx]).lowercased()
            let val = String(line[line.index(after: spaceIdx)...])
            options[key, default: []].append(val)
        }
        return options
    }

    private nonisolated static func tunnelSshHostFileContent(
        alias: String,
        sshHost: String,
        localPort: Int,
        options: [String: [String]]
    ) throws -> String {
        try validateSshAlias(alias)
        guard isSingleLineConfigValue(sshHost) else {
            throw NSError(domain: "AgentsDockZed", code: 4, userInfo: [NSLocalizedDescriptionKey: "The SSH host for this server is invalid."])
        }
        var lines = [
            "# Added by AgentsDock for the server \"\(alias)\" (SSH host \(sshHost)). Reaches its sshd through AgentsDock's port tunnel, which exists only while AgentsDock runs. Rewritten when that server is opened in Zed; turning off Forward SSH removes it.",
            "Host \(alias)",
            "  HostName 127.0.0.1",
            "  Port \(localPort)",
        ]
        let identityOptions: [(String, String)] = [
            ("user", "User"),
            ("identityfile", "IdentityFile"),
            ("identitiesonly", "IdentitiesOnly"),
        ]
        for (key, name) in identityOptions {
            for raw in options[key] ?? [] where isSingleLineConfigValue(raw) && raw != "none" {
                lines.append("  \(name) \(raw)")
            }
        }
        lines.append("  StrictHostKeyChecking no")
        lines.append("  UserKnownHostsFile /dev/null")
        return lines.joined(separator: "\n") + "\n"
    }

    private nonisolated static func sshHostFileContent(
        alias: String,
        sshHost: String,
        options: [String: [String]],
        homeDir: String
    ) throws -> String {
        try validateSshAlias(alias)
        guard isSingleLineConfigValue(sshHost) else {
            throw NSError(domain: "AgentsDockZed", code: 4, userInfo: [NSLocalizedDescriptionKey: "The SSH host for this server is invalid."])
        }
        let skyBundlePath = "\(homeDir)/.sky/certs/requests-ca-bundle.pem"
        let caBundle = FileManager.default.fileExists(atPath: skyBundlePath) ? skyBundlePath : nil
        var lines = [
            "# Added by AgentsDock for the server \"\(alias)\" (SSH host \(sshHost)). Rewritten when that server is opened or changes; turning off Forward SSH removes it.",
            "Host \(alias)",
        ]
        let copiedOptions: [(String, String)] = [
            ("hostname", "HostName"),
            ("user", "User"),
            ("port", "Port"),
            ("identityfile", "IdentityFile"),
            ("identitiesonly", "IdentitiesOnly"),
            ("forwardagent", "ForwardAgent"),
            ("stricthostkeychecking", "StrictHostKeyChecking"),
            ("userknownhostsfile", "UserKnownHostsFile"),
            ("globalknownhostsfile", "GlobalKnownHostsFile"),
            ("setenv", "SetEnv"),
            ("serveraliveinterval", "ServerAliveInterval"),
            ("proxyjump", "ProxyJump"),
            ("proxycommand", "ProxyCommand"),
        ]
        for (key, name) in copiedOptions {
            for raw in options[key] ?? [] {
                var value = raw
                if key == "stricthostkeychecking" {
                    if raw == "false" { value = "no" }
                    else if raw == "true" { value = "yes" }
                }
                if key == "proxycommand", let bundle = caBundle, value.contains("websocket_proxy.py") {
                    let quoted = "'\(bundle.replacingOccurrences(of: "'", with: "'\\''"))'"
                    let strippedExec = value.replacingOccurrences(of: #"^exec\s+"#, with: "", options: .regularExpression)
                    value = "env SSL_CERT_FILE=\(quoted) REQUESTS_CA_BUNDLE=\(quoted) \(strippedExec)"
                }
                if !isSingleLineConfigValue(value) || value == "none" || (key == "serveraliveinterval" && value == "0") {
                    continue
                }
                lines.append("  \(name) \(value)")
            }
        }
        return lines.joined(separator: "\n") + "\n"
    }

    private nonisolated static func ensureSshConfigInclude(
        hostsDir: String,
        sshConfigPath: String,
        homeDir: String
    ) throws {
        let displayDir = hostsDir.hasPrefix("\(homeDir)/")
            ? "~\(hostsDir.dropFirst(homeDir.count))"
            : hostsDir
        let includeLine = "Include \(displayDir)/*"
        let fm = FileManager.default
        let existing = (try? String(contentsOfFile: sshConfigPath, encoding: .utf8)) ?? ""
        if existing.split(separator: "\n").contains(where: { $0.trimmingCharacters(in: .whitespacesAndNewlines) == includeLine }) {
            return
        }
        let sshDir = URL(fileURLWithPath: sshConfigPath).deletingLastPathComponent().path
        try fm.createDirectory(atPath: sshDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let updated = "\(includeLine)\n\(existing)"
        try updated.write(toFile: sshConfigPath, atomically: true, encoding: .utf8)
        try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: sshConfigPath)
    }

    private nonisolated static func prepareSshHostAlias(
        alias: String,
        sshHost: String,
        tunnelPort: Int?,
        sshUser: String?,
        homeDir: String = NSHomeDirectory()
    ) throws {
        try validateSshAlias(alias)
        guard isSingleLineConfigValue(sshHost) else {
            throw NSError(domain: "AgentsDockZed", code: 4, userInfo: [NSLocalizedDescriptionKey: "The SSH host for this server is invalid."])
        }
        if let u = sshUser, !u.isEmpty {
            guard u.range(of: sshUserPattern, options: .regularExpression) != nil else {
                throw NSError(domain: "AgentsDockZed", code: 6, userInfo: [NSLocalizedDescriptionKey: "The SSH username for this server is invalid."])
            }
        }

        let hostsDir = "\(homeDir)/.agentsdock/ssh"
        let sshConfigPath = "\(homeDir)/.ssh/config"
        if let hubHost = hubSshAliasHost(alias: alias, hostsDir: hostsDir) {
            if hubHost != sshHost {
                throw NSError(domain: "AgentsDockZed", code: 7, userInfo: [
                    NSLocalizedDescriptionKey: "The SSH alias \"\(alias)\" belongs to another server the hub keeps; rename this server on this Mac to open it in Zed."
                ])
            }
            return
        }

        let content: String
        if let localPort = tunnelPort {
            var options: [String: [String]]
            if sshHost.hasPrefix("osmo@") {
                options = ["user": [(sshUser?.isEmpty == false ? sshUser! : "root")]]
            } else {
                let destination = try sshDestination(for: sshHost)
                options = (try? resolveSshOptions(destination: destination)) ?? [:]
                if let u = sshUser, !u.isEmpty {
                    options["user"] = [u]
                }
            }
            let resolvedPort = options["port"]?.first
            if let resolvedPort, resolvedPort != "22", (sshUser == nil || sshUser!.isEmpty) {
                content = try sshHostFileContent(alias: alias, sshHost: sshHost, options: options, homeDir: homeDir)
            } else {
                content = try tunnelSshHostFileContent(alias: alias, sshHost: sshHost, localPort: localPort, options: options)
            }
        } else {
            if sshHost.hasPrefix("osmo@") {
                throw NSError(domain: "AgentsDockZed", code: 8, userInfo: [
                    NSLocalizedDescriptionKey: "Opening an osmo@ workflow in Zed needs a newer AgentsServer on it: update the remote server."
                ])
            }
            let destination = try sshDestination(for: sshHost)
            var options = try resolveSshOptions(destination: destination)
            if let u = sshUser, !u.isEmpty {
                options["user"] = [u]
            }
            content = try sshHostFileContent(alias: alias, sshHost: sshHost, options: options, homeDir: homeDir)
        }

        let fm = FileManager.default
        try fm.createDirectory(atPath: hostsDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let aliasURL = URL(fileURLWithPath: hostsDir).appendingPathComponent(alias)
        guard aliasURL.deletingLastPathComponent().standardized.path == URL(fileURLWithPath: hostsDir).standardized.path else {
            throw NSError(domain: "AgentsDockZed", code: 2, userInfo: [NSLocalizedDescriptionKey: "The SSH host alias for this server is invalid."])
        }
        try content.write(to: aliasURL, atomically: true, encoding: .utf8)
        try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: aliasURL.path)
        try ensureSshConfigInclude(hostsDir: hostsDir, sshConfigPath: sshConfigPath, homeDir: homeDir)
    }

    private static func buildZedTarget(from input: [String: Any]) throws -> String {
        guard let rawPath = input["path"] as? String else {
            throw NSError(domain: "AgentsDockZed", code: 1, userInfo: [NSLocalizedDescriptionKey: "Open in Zed needs an absolute path."])
        }
        let path = rawPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard path.hasPrefix("/") else {
            throw NSError(domain: "AgentsDockZed", code: 1, userInfo: [NSLocalizedDescriptionKey: "Open in Zed needs an absolute path."])
        }
        let line: Int? = (input["line"] as? NSNumber).flatMap { $0.intValue > 0 ? $0.intValue : nil }
        let column: Int? = (input["column"] as? NSNumber).flatMap { $0.intValue > 0 ? $0.intValue : nil }
        let location: String
        if let line {
            location = column.map { ":\(line):\($0)" } ?? ":\(line)"
        } else {
            location = ""
        }

        let sshHost = (input["sshHost"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if sshHost.isEmpty {
            return "\(path)\(location)"
        }

        let hostAlias = (input["hostAlias"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let destination: String
        if !hostAlias.isEmpty {
            try validateSshAlias(hostAlias)
            destination = hostAlias
        } else {
            destination = try sshDestination(for: sshHost)
        }

        var segmentAllowed = CharacterSet.alphanumerics
        segmentAllowed.insert(charactersIn: "-_.!~*'()")
        let encodedPath = path
            .split(separator: "/", omittingEmptySubsequences: false)
            .map { seg in String(seg).addingPercentEncoding(withAllowedCharacters: segmentAllowed) ?? String(seg) }
            .joined(separator: "/")
        return "ssh://\(destination)\(encodedPath)\(location)"
    }

    private func applyMirrorModeChangeAndRelaunch(_ change: PendingMirrorModeChange) {
        guard bridgePort != 0,
              let url = URL(string: "http://127.0.0.1:\(bridgePort)/__bridge/ipc") else {
            resolveNative(on: change.callerWebView, id: change.callerId, ok: false, error: "Desktop host bridge is not running.")
            return
        }
        let bodyObj: [String: Any]
        if change.action == "start" {
            bodyObj = ["channel": "hub:start-mirror", "args": [change.input ?? [:], true]]
        } else {
            bodyObj = ["channel": "hub:stop-mirror", "args": [true]]
        }
        guard let bodyData = try? JSONSerialization.data(withJSONObject: bodyObj, options: []) else {
            resolveNative(on: change.callerWebView, id: change.callerId, ok: false, error: "Could not encode mirror mode request.")
            return
        }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 15
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.setValue(bridgeToken, forHTTPHeaderField: "X-AgentsDock-Bridge-Token")
        req.httpBody = bodyData

        let callerWebView = change.callerWebView
        let callerId = change.callerId
        URLSession.shared.dataTask(with: req) { [weak self, weak callerWebView] data, response, err in
            var errorMessage: String? = nil
            if let err {
                errorMessage = err.localizedDescription
            } else if let http = response as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
                errorMessage = "Bridge IPC returned HTTP \(http.statusCode)."
            } else if let data,
                      let parsed = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                if parsed["ok"] as? Bool != true {
                    errorMessage = (parsed["error"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                    if errorMessage?.isEmpty != false {
                        errorMessage = "Could not change mirror mode."
                    }
                }
            } else {
                errorMessage = "Invalid response from desktop host bridge."
            }

            let finalError = errorMessage
            DispatchQueue.main.async { [weak self, weak callerWebView] in
                guard let self else { return }
                if let finalError {
                    if let callerWebView {
                        self.resolveNative(on: callerWebView, id: callerId, ok: false, error: finalError)
                    }
                    return
                }
                self.terminationApproved = true
                for openId in self.windowWebViews.keys {
                    self.allowedCloseWindows.insert(openId)
                }
                if self.hostHandle != 0 {
                    agentsdock_desktop_host_stop(self.hostHandle)
                    self.hostHandle = 0
                }
                Self.spawnSelfRelaunch()
                NSApp.terminate(nil)
            }
        }.resume()
    }

    private nonisolated static func spawnSelfRelaunch() {
        let pid = String(getpid())
        let bundleURL = Bundle.main.bundleURL
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sh")
        if bundleURL.pathExtension.lowercased() == "app" {
            proc.arguments = [
                "-c",
                "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec /usr/bin/open -n \"$2\"",
                "_",
                pid,
                bundleURL.path,
            ]
        } else if let execPath = CommandLine.arguments.first, !execPath.isEmpty {
            proc.arguments = [
                "-c",
                "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec \"$2\"",
                "_",
                pid,
                execPath,
            ]
        } else {
            return
        }
        proc.standardInput = FileHandle.nullDevice
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try? proc.run()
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

    // Restrict main-frame navigations strictly to the authenticated local bridge origin (and about:blank),
    // while allowing explicit downloads (`<a download>` or non-displayable responses) to route to NSSavePanel.
    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationAction: WKNavigationAction,
        decisionHandler: @escaping @MainActor @Sendable (WKNavigationActionPolicy) -> Void
    ) {
        if navigationAction.shouldPerformDownload {
            decisionHandler(.download)
            return
        }
        if navigationAction.targetFrame?.isMainFrame == true {
            let url = navigationAction.request.url
            if Self.isAllowedMainFrameNavigationURL(url, bridgePort: bridgePort) {
                decisionHandler(.allow)
                return
            }
            if navigationAction.navigationType == .linkActivated,
               let url,
               let scheme = url.scheme?.lowercased(),
               ["http", "https", "mailto"].contains(scheme) {
                NSWorkspace.shared.open(url)
            }
            decisionHandler(.cancel)
            return
        }
        decisionHandler(.allow)
    }

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationResponse: WKNavigationResponse,
        decisionHandler: @escaping @MainActor @Sendable (WKNavigationResponsePolicy) -> Void
    ) {
        if !navigationResponse.canShowMIMEType {
            decisionHandler(.download)
            return
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        download.delegate = self
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        download.delegate = self
    }

    func download(
        _ download: WKDownload,
        decideDestinationUsing response: URLResponse,
        suggestedFilename: String,
        completionHandler: @escaping @MainActor @Sendable (URL?) -> Void
    ) {
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        let cleanName = suggestedFilename.trimmingCharacters(in: .whitespacesAndNewlines)
        panel.nameFieldStringValue = cleanName.isEmpty
            ? "download"
            : URL(fileURLWithPath: cleanName).lastPathComponent
        if let targetWindow = activeWindow() {
            panel.beginSheetModal(for: targetWindow) { resp in
                completionHandler(resp == .OK ? panel.url : nil)
            }
        } else {
            completionHandler(panel.runModal() == .OK ? panel.url : nil)
        }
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
           ["http", "https", "mailto"].contains(scheme) {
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
