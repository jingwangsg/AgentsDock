import AgentsDockCoreSwift
import SwiftUI
import WebKit

/// On-demand WKWebView mounted ONLY when user explicitly opens the Canvas or Browser tab,
/// keeping 95% of the desktop app pure native SwiftUI/AppKit with zero Chromium overhead.
public struct CanvasWebView: NSViewRepresentable {
    public let htmlOrUrl: String

    public func makeNSView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        let webView = WKWebView(frame: .zero, configuration: config)
        load(in: webView)
        return webView
    }

    public func updateNSView(_ webView: WKWebView, context: Context) {
        load(in: webView)
    }

    private func load(in webView: WKWebView) {
        if let url = URL(string: htmlOrUrl), (url.scheme == "http" || url.scheme == "https") {
            if webView.url != url {
                webView.load(URLRequest(url: url))
            }
        } else {
            let fallback = htmlOrUrl.isEmpty
                ? """
                  <!doctype html><html><head><meta charset="utf-8"><style>
                  body{margin:0;padding:28px;background:#2f343e;color:#dce0e5;font-family:-apple-system,sans-serif}
                  .card{background:#282c33;border:1px solid #464b57;border-radius:6px;padding:18px;max-width:720px}
                  h2{margin:0 0 8px;font-size:16px}p{color:#a9afbc;font-size:13px;line-height:1.5}
                  </style></head><body><div class="card">
                  <h2>On-Demand Canvas WebView</h2>
                  <p>Mounted lazily only when viewing Canvas reports or browser surfaces. Main chat timeline, sidebar, terminal, and inspector run 100% natively in Swift + Rust.</p>
                  </div></body></html>
                  """
                : htmlOrUrl
            webView.loadHTMLString(fallback, baseURL: nil)
        }
    }
}

/// Main Conversation Pane matching Zed layout: Header -> Sub-bar tabs -> Emergency dock ->
/// Native Timeline / Pinned / Native Terminal / On-Demand Canvas -> Queue Shelf -> Composer.
public struct ChatWorkspaceView: View {
    @Bindable var vm: AppViewModel
    @State private var composerFocused: Bool = false

    public var body: some View {
        let p = vm.palette
        VStack(spacing: 0) {
            chatHeader(p)
            subTabBar(p)

            // Active emergency alert dock (never auto-cleared by reading!)
            if let sess = vm.activeSession, let em = sess.emergency_alert, em.status == "active" {
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundColor(p.danger)
                    Text("EMERGENCY: \(em.message)")
                        .font(ZedFonts.ui(12.5, weight: .semibold))
                        .foregroundColor(p.danger)
                    Spacer()
                    Button("Acknowledge") {
                        vm.dispatch(["type": "acknowledge_emergency", "session_id": sess.id])
                    }
                    .buttonStyle(.plain)
                    .font(ZedFonts.ui(11.5, weight: .semibold))
                    .foregroundColor(p.text)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(p.danger.opacity(0.25), in: RoundedRectangle(cornerRadius: 4))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .background(p.dangerSurface)
                .overlay(alignment: .bottom) { Rectangle().fill(p.danger.opacity(0.4)).frame(height: 1) }
            }

            // Center surface
            switch vm.centerTab {
            case .chat:
                NativeTimelineView(vm: vm)
            case .pinned:
                pinnedView(p)
            case .terminal:
                NativeTerminalView(vm: vm)
            case .canvas:
                CanvasWebView(htmlOrUrl: vm.canvasURLString)
            }

            // Queued turns shelf above composer
            if !vm.snapshot.queued_turns.isEmpty && vm.centerTab == .chat {
                queuedShelf(p)
            }

            // Composer (bottom)
            if vm.centerTab == .chat {
                composerView(p)
            }
        }
        .background(p.surface)
    }

    private func chatHeader(_ p: ZedPalette) -> some View {
        let sess = vm.activeSession
        return HStack(spacing: 10) {
            if !vm.sidebarVisible {
                Button {
                    vm.sidebarVisible = true
                } label: {
                    Image(systemName: "sidebar.left")
                        .font(.system(size: 13))
                        .foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
            }

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 8) {
                    Text(sess?.title ?? "AgentsDock")
                        .font(ZedFonts.ui(14, weight: .semibold))
                        .foregroundColor(p.text)
                        .lineLimit(1)
                    if let folder = sess?.folder {
                        HStack(spacing: 4) {
                            Image(systemName: "folder")
                                .font(.system(size: 10))
                            Text(folder)
                                .font(ZedFonts.ui(11.5))
                        }
                        .foregroundColor(p.muted)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(p.surface2, in: RoundedRectangle(cornerRadius: 4))
                    }
                    if let goal = sess?.goal, goal.status == "active" {
                        Text("Goal: \(goal.objective)")
                            .font(ZedFonts.ui(11))
                            .foregroundColor(p.amber)
                            .lineLimit(1)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(p.amberSurface, in: RoundedRectangle(cornerRadius: 4))
                    }
                }
                if let sid = sess?.id {
                    Text("session \(sid)")
                        .font(ZedFonts.mono(10.5))
                        .foregroundColor(p.faint)
                }
            }

            Spacer()

            // Header action buttons matching agentsdock-overview.png
            if let sess {
                Menu {
                    Button("Fork chat") {
                        vm.dispatch(["type": "fork_session", "source_session_id": sess.id])
                    }
                    Button("Export Markdown") { vm.exportActive(format: "markdown") }
                    Button("Export HTML") { vm.exportActive(format: "html") }
                    Button("Export JSONL") { vm.exportActive(format: "jsonl") }
                    Divider()
                    Button(sess.pinned ? "Unpin chat" : "Pin chat") {
                        vm.dispatch(["type": "patch_session", "session_id": sess.id, "pinned": !sess.pinned])
                    }
                    Button("Archive chat") {
                        vm.dispatch(["type": "patch_session", "session_id": sess.id, "archived": true])
                    }
                } label: {
                    Image(systemName: "ellipsis")
                        .font(.system(size: 13))
                        .foregroundColor(p.muted)
                        .frame(width: 24, height: 24)
                }
                .menuStyle(.borderlessButton)
                .frame(width: 26)
            }

            Button {
                vm.inspectorVisible = true
                vm.inspectorTab = .jobs
            } label: {
                Image(systemName: "clock")
                    .font(.system(size: 12.5))
                    .foregroundColor(p.muted)
            }
            .buttonStyle(.plain)
            .help("Scheduled jobs")

            Button {
                vm.splitPaneEnabled.toggle()
            } label: {
                Image(systemName: "rectangle.split.2x1")
                    .font(.system(size: 12.5))
                    .foregroundColor(vm.splitPaneEnabled ? p.accent : p.muted)
            }
            .buttonStyle(.plain)
            .help("Split pane")

            // Provider status pill (● Codex Running >)
            if let sess {
                HStack(spacing: 5) {
                    Circle()
                        .fill(sess.running ? p.green : p.faint)
                        .frame(width: 6, height: 6)
                    Text("\(sess.backend.capitalized) \(sess.running ? "Running" : "Idle")")
                        .font(ZedFonts.ui(11.5, weight: .medium))
                        .foregroundColor(p.text)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(p.surface2, in: RoundedRectangle(cornerRadius: 4))
                .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
            }

            Button {
                vm.inspectorVisible.toggle()
            } label: {
                Image(systemName: "sidebar.right")
                    .font(.system(size: 13))
                    .foregroundColor(vm.inspectorVisible ? p.accent : p.muted)
            }
            .buttonStyle(.plain)
            .help("Toggle inspector")
        }
        .padding(.horizontal, 14)
        .frame(height: 48)
        .background(p.surface)
        .overlay(alignment: .bottom) { Rectangle().fill(p.border).frame(height: 1) }
    }

    private func subTabBar(_ p: ZedPalette) -> some View {
        HStack(spacing: 14) {
            ForEach(CenterTab.allCases, id: \.self) { tab in
                let active = vm.centerTab == tab
                Button {
                    vm.centerTab = tab
                } label: {
                    HStack(spacing: 4) {
                        Text(tab == .pinned && !vm.snapshot.pins.isEmpty
                             ? "PINNED (\(vm.snapshot.pins.count))"
                             : tab.rawValue)
                            .font(ZedFonts.ui(12, weight: active ? .semibold : .regular))
                            .foregroundColor(active ? p.text : p.muted)
                    }
                    .padding(.vertical, 7)
                    .overlay(alignment: .bottom) {
                        if active {
                            Rectangle().fill(p.accent).frame(height: 2)
                        }
                    }
                }
                .buttonStyle(.plain)
            }
            Spacer()
            Button {
                vm.inspectorVisible = true
                vm.inspectorTab = .filesGit
            } label: {
                HStack(spacing: 4) {
                    Image(systemName: "magnifyingglass")
                        .font(.system(size: 10.5))
                    Text("Open file")
                        .font(ZedFonts.ui(11.5))
                    Text("⌘O")
                        .font(ZedFonts.mono(10))
                        .foregroundColor(p.faint)
                }
                .foregroundColor(p.muted)
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 14)
        .frame(height: 32)
        .background(p.surface)
        .overlay(alignment: .bottom) { Rectangle().fill(p.borderSoft).frame(height: 1) }
    }

    private func pinnedView(_ p: ZedPalette) -> some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 8) {
                if vm.snapshot.pins.isEmpty {
                    Text("No pinned messages yet. Hover any message in Chat and click Pin.")
                        .font(ZedFonts.ui(13))
                        .foregroundColor(p.muted)
                        .padding(.top, 40)
                } else {
                    ForEach(vm.snapshot.pins) { pin in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(pin.label)
                                    .font(ZedFonts.ui(13, weight: .medium))
                                    .foregroundColor(p.text)
                                Text("seq #\(pin.event_seq) · \(pin.created_at)")
                                    .font(ZedFonts.mono(11))
                                    .foregroundColor(p.faint)
                            }
                            Spacer()
                            Button("Remove") {
                                vm.dispatch([
                                    "type": "remove_pin",
                                    "session_id": pin.session_id,
                                    "pin_id": pin.id,
                                ])
                            }
                            .buttonStyle(.plain)
                            .font(ZedFonts.ui(11.5))
                            .foregroundColor(p.danger)
                        }
                        .padding(10)
                        .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
                        .overlay(RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact).stroke(p.border, lineWidth: 1))
                    }
                }
            }
            .frame(maxWidth: ZedMetrics.timelineMaxWidth)
            .padding(20)
            .frame(maxWidth: .infinity)
        }
        .background(p.surface)
    }

    private func queuedShelf(_ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("QUEUED TURNS (\(vm.snapshot.queued_turns.count))")
                .font(ZedFonts.ui(10.5, weight: .semibold))
                .foregroundColor(p.amber)
            ForEach(Array(vm.snapshot.queued_turns.enumerated()), id: \.element.id) { idx, item in
                HStack(spacing: 8) {
                    Text("#\(idx + 1)")
                        .font(ZedFonts.mono(10.5))
                        .foregroundColor(p.faint)
                    Text(item.prompt)
                        .font(ZedFonts.ui(12))
                        .foregroundColor(p.text)
                        .lineLimit(1)
                    Spacer()
                    if idx > 0, let sid = vm.snapshot.active_session_id {
                        Button("↑") {
                            vm.dispatch([
                                "type": "reorder_queue",
                                "session_id": sid,
                                "queued_id": item.id,
                                "new_index": idx - 1,
                            ])
                        }
                        .buttonStyle(.plain)
                        .foregroundColor(p.muted)
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(p.amberSurface, in: RoundedRectangle(cornerRadius: 4))
            }
        }
        .frame(maxWidth: ZedMetrics.timelineMaxWidth)
        .padding(.horizontal, 20)
        .padding(.bottom, 6)
        .frame(maxWidth: .infinity)
    }

    private func composerView(_ p: ZedPalette) -> some View {
        let sess = vm.activeSession
        return VStack(alignment: .leading, spacing: 6) {
            if let cwd = sess?.cwd, !cwd.isEmpty {
                HStack(spacing: 5) {
                    Image(systemName: "folder")
                        .font(.system(size: 10.5))
                    Text(URL(fileURLWithPath: cwd).lastPathComponent)
                        .font(ZedFonts.ui(11.5))
                }
                .foregroundColor(p.muted)
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
            }

            VStack(spacing: 0) {
                TextField("Message", text: $vm.draftText, axis: .vertical)
                    .textFieldStyle(.plain)
                    .font(ZedFonts.ui(13.5))
                    .foregroundColor(p.text)
                    .lineLimit(1...8)
                    .padding(.horizontal, 12)
                    .padding(.top, 10)
                    .padding(.bottom, 8)
                    .onSubmit {
                        vm.sendDraft()
                    }

                HStack(spacing: 8) {
                    // Backend & model pills matching overview screenshot
                    if let sess {
                        HStack(spacing: 5) {
                            if let img = BackendAssets.icon(for: sess.backend) {
                                Image(nsImage: img)
                                    .resizable()
                                    .frame(width: 14, height: 14)
                                    .clipShape(RoundedRectangle(cornerRadius: 2))
                            }
                            Text(sess.backend.capitalized)
                                .font(ZedFonts.ui(12, weight: .medium))
                                .foregroundColor(p.text)
                        }
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .background(p.surface2, in: RoundedRectangle(cornerRadius: 4))

                        Text("\(sess.model ?? "Default") · \(sess.effort ?? "high")")
                            .font(ZedFonts.ui(11.5))
                            .foregroundColor(p.muted)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .background(p.surface2.opacity(0.6), in: RoundedRectangle(cornerRadius: 4))

                        Text(sess.permission_mode ?? "Full access · No prompts")
                            .font(ZedFonts.ui(11.5))
                            .foregroundColor(p.muted)
                    }

                    Spacer()

                    if sess?.running == true, let sid = sess?.id {
                        Button {
                            vm.sendDraft(mode: "queue")
                        } label: {
                            Text("Queue")
                                .font(ZedFonts.ui(11.5, weight: .medium))
                                .foregroundColor(p.amber)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                                .background(p.amberSurface, in: RoundedRectangle(cornerRadius: 4))
                        }
                        .buttonStyle(.plain)

                        Button {
                            vm.dispatch(["type": "stop_session", "session_id": sid])
                        } label: {
                            Image(systemName: "stop.fill")
                                .font(.system(size: 11))
                                .foregroundColor(.white)
                                .frame(width: 26, height: 24)
                                .background(p.danger, in: RoundedRectangle(cornerRadius: 4))
                        }
                        .buttonStyle(.plain)
                    } else {
                        Button {
                            vm.sendDraft(mode: "start")
                        } label: {
                            Image(systemName: "arrow.up")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundColor(p.textOnAccent)
                                .frame(width: 26, height: 24)
                                .background(p.accent, in: RoundedRectangle(cornerRadius: 4))
                        }
                        .buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 10)
                .padding(.bottom, 8)
            }
            .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusPopover))
            .overlay(
                RoundedRectangle(cornerRadius: ZedMetrics.radiusPopover)
                    .stroke(composerFocused ? p.borderFocused : p.border, lineWidth: 1)
            )
        }
        .frame(maxWidth: ZedMetrics.timelineMaxWidth)
        .padding(.horizontal, 20)
        .padding(.bottom, 12)
        .padding(.top, 4)
        .frame(maxWidth: .infinity)
    }
}
