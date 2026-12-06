import AgentsDockCoreSwift
import SwiftUI

/// Pixel-matched Zed-skin Sidebar (`282px`, `--surface`, dense `40px` flat rows, `4px` radius).
public struct SidebarView: View {
    @Bindable var vm: AppViewModel
    @State private var collapsedFolders: Set<String> = []
    @State private var surfacesCollapsed: Bool = false
    @State private var showArchived: Bool = false
    @State private var hoveredSessionId: String? = nil

    public var body: some View {
        let p = vm.palette
        VStack(spacing: 0) {
            // Top bar: AgentsDock wordmark + Toggle / Sync / New Chat
            HStack(spacing: 8) {
                Text("AgentsDock")
                    .font(ZedFonts.ui(14, weight: .semibold))
                    .foregroundColor(p.text)
                Spacer()
                iconButton("sidebar.left", help: "Hide sidebar") {
                    vm.sidebarVisible = false
                }
                iconButton("arrow.clockwise", help: "Sync now") {
                    vm.syncAsync()
                }
                iconButton("plus", help: "New chat") {
                    vm.showNewChat = true
                }
            }
            .padding(.horizontal, 12)
            .frame(height: 44)
            .overlay(alignment: .bottom) {
                Rectangle().fill(p.border).frame(height: 1)
            }

            // Server selector pill (green/amber/muted status dot + name + URL + unread badge)
            Button {
                vm.showSettings = true
            } label: {
                HStack(spacing: 8) {
                    Circle()
                        .fill(statusDotColor(p))
                        .frame(width: 7, height: 7)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(vm.activeProfile?.name ?? "Local Hub")
                            .font(ZedFonts.ui(13, weight: .medium))
                            .foregroundColor(p.text)
                            .lineLimit(1)
                        Text(shortServerAddress)
                            .font(ZedFonts.mono(10.5))
                            .foregroundColor(p.faint)
                            .lineLimit(1)
                    }
                    Spacer()
                    let unreadTotal = vm.snapshot.sessions.filter(\.isUnread).count
                    if unreadTotal > 0 {
                        Text("\(unreadTotal)")
                            .font(ZedFonts.ui(10.5, weight: .semibold))
                            .foregroundColor(p.textOnAccent)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(p.accent, in: Capsule())
                    }
                    Image(systemName: "chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundColor(p.muted)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 8)
                .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
                .overlay(
                    RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact)
                        .stroke(p.border, lineWidth: 1)
                )
            }
            .buttonStyle(.plain)
            .padding(.horizontal, 10)
            .padding(.top, 10)

            // Quick utility rows: Team Network + Search/Resume
            VStack(spacing: 2) {
                sidebarUtilityRow(icon: "person.2", title: "Team Network", badge: "v2") {
                    vm.inspectorVisible = true
                    vm.inspectorTab = .team
                }
                sidebarUtilityRow(icon: "magnifyingglass", title: "Search chats & history", badge: "⌘K") {
                    vm.showSearch.toggle()
                }
            }
            .padding(.horizontal, 10)
            .padding(.top, 6)

            if vm.showSearch {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .font(.system(size: 11))
                        .foregroundColor(p.faint)
                    TextField("Search FTS5 history...", text: $vm.searchQuery)
                        .textFieldStyle(.plain)
                        .font(ZedFonts.ui(12.5))
                        .foregroundColor(p.text)
                        .onChange(of: vm.searchQuery) { _, _ in vm.runSearch() }
                    if !vm.searchQuery.isEmpty {
                        Button {
                            vm.searchQuery = ""
                            vm.searchHits = []
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.system(size: 11))
                                .foregroundColor(p.faint)
                        }
                        .buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
                .overlay(
                    RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact)
                        .stroke(p.borderFocused, lineWidth: 1)
                )
                .padding(.horizontal, 10)
                .padding(.top, 6)
            }

            // Count header
            HStack {
                let activeCount = vm.snapshot.sessions.filter { !$0.archived }.count
                Text("\(activeCount) chats")
                    .font(ZedFonts.ui(11.5, weight: .medium))
                    .foregroundColor(p.faint)
                Spacer()
                if vm.snapshot.outbox_count > 0 {
                    Text("↑\(vm.snapshot.outbox_count) queued")
                        .font(ZedFonts.mono(10))
                        .foregroundColor(p.amber)
                }
                Button {
                    vm.dispatch([
                        "type": "create_surface",
                        "kind": "terminal",
                        "folder": "General",
                        "name": "Terminal",
                    ])
                } label: {
                    Image(systemName: "terminal")
                        .font(.system(size: 11))
                        .foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
                .help("New terminal tab")
            }
            .padding(.horizontal, 12)
            .padding(.top, 10)
            .padding(.bottom, 4)

            // Search results or grouped chat list
            ScrollView(.vertical, showsIndicators: true) {
                LazyVStack(spacing: 1) {
                    if vm.showSearch && !vm.searchQuery.isEmpty {
                        ForEach(vm.searchHits) { hit in
                            Button {
                                vm.selectSession(hit.session_id)
                            } label: {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(hit.session_title)
                                        .font(ZedFonts.ui(12.5, weight: .medium))
                                        .foregroundColor(p.text)
                                        .lineLimit(1)
                                    Text(hit.snippet)
                                        .font(ZedFonts.ui(11))
                                        .foregroundColor(p.muted)
                                        .lineLimit(2)
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .background(p.surface2, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
                            }
                            .buttonStyle(.plain)
                        }
                    } else {
                        // Pinned sessions
                        let pinned = vm.snapshot.sessions.filter { $0.pinned && !$0.archived }
                        ForEach(pinned) { sess in
                            sessionRow(sess)
                        }

                        // Folders
                        ForEach(groupedFolders, id: \.0) { folder, list in
                            folderHeader(name: folder, count: list.count)
                            if !collapsedFolders.contains(folder) {
                                ForEach(list) { sess in
                                    sessionRow(sess)
                                }
                            }
                        }

                        // Surfaces (Terminal / Browser tabs — dedicated collapse state, never collides with chat folders)
                        if !vm.snapshot.surfaces.isEmpty {
                            sectionHeader(
                                icon: "rectangle.stack",
                                name: "Surfaces",
                                count: vm.snapshot.surfaces.count,
                                collapsed: surfacesCollapsed
                            ) {
                                surfacesCollapsed.toggle()
                            }
                            if !surfacesCollapsed {
                                ForEach(vm.snapshot.surfaces) { surf in
                                    HStack(spacing: 8) {
                                        Image(systemName: surf.kind == "browser" ? "globe" : "terminal")
                                            .font(.system(size: 12))
                                            .foregroundColor(p.accent)
                                        Text(surf.name ?? (surf.kind == "browser" ? "Browser" : "Terminal"))
                                            .font(ZedFonts.ui(12.5))
                                            .foregroundColor(p.text)
                                            .lineLimit(1)
                                        Spacer()
                                    }
                                    .padding(.horizontal, 10)
                                    .frame(height: 32)
                                    .contentShape(Rectangle())
                                    .onTapGesture {
                                        if surf.kind == "browser" {
                                            vm.selectedCanvasId = nil
                                            vm.canvasURLString = surf.url ?? ""
                                            vm.centerTab = .canvas
                                        } else {
                                            vm.activeTerminalSurfaceId = surf.id
                                            vm.centerTab = .terminal
                                        }
                                    }
                                }
                            }
                        }

                        // Archived sessions (reversible toggle + Unarchive)
                        let archivedSessions = vm.snapshot.sessions.filter(\.archived)
                        if !archivedSessions.isEmpty {
                            sectionHeader(
                                icon: "archivebox",
                                name: "Archived",
                                count: archivedSessions.count,
                                collapsed: !showArchived
                            ) {
                                showArchived.toggle()
                            }
                            if showArchived {
                                ForEach(archivedSessions) { sess in
                                    sessionRow(sess)
                                }
                            }
                        }
                    }
                }
                .padding(.horizontal, 8)
                .padding(.bottom, 10)
            }

            // Bottom bar: Settings + live QUIC/Zstd perf indicator + theme toggle
            HStack(spacing: 8) {
                Button {
                    vm.showSettings = true
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "gearshape")
                            .font(.system(size: 12.5))
                        Text("Settings")
                            .font(ZedFonts.ui(12.5))
                    }
                    .foregroundColor(p.muted)
                }
                .buttonStyle(.plain)

                Spacer()

                Text(transportBadge)
                    .font(ZedFonts.mono(10))
                    .foregroundColor(p.green)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 2)
                    .background(p.greenSurface, in: RoundedRectangle(cornerRadius: 3))

                Button {
                    vm.toggleTheme()
                } label: {
                    Image(systemName: p.isLight ? "moon.fill" : "sun.max.fill")
                        .font(.system(size: 11.5))
                        .foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
                .help("Toggle One Dark / One Light")
            }
            .padding(.horizontal, 12)
            .frame(height: 38)
            .overlay(alignment: .top) {
                Rectangle().fill(p.borderSoft).frame(height: 1)
            }
        }
        .frame(width: ZedMetrics.sidebarWidth)
        .background(p.surface)
        .overlay(alignment: .trailing) {
            Rectangle().fill(p.border).frame(width: 1)
        }
    }

    private var groupedFolders: [(String, [SessionModel])] {
        let nonPinned = vm.snapshot.sessions.filter { !$0.pinned && !$0.archived }
        var map: [String: [SessionModel]] = [:]
        var discovered: [String] = []
        for s in nonPinned {
            let f = s.folder ?? "General"
            if map[f] == nil {
                discovered.append(f)
            }
            map[f, default: []].append(s)
        }
        var ordered: [String] = []
        for f in vm.snapshot.folder_order where map[f] != nil && !ordered.contains(f) {
            ordered.append(f)
        }
        for f in discovered where !ordered.contains(f) {
            ordered.append(f)
        }
        return ordered.map { ($0, map[$0] ?? []) }
    }

    private func sectionHeader(icon: String, name: String, count: Int, collapsed: Bool, toggle: @escaping () -> Void) -> some View {
        let p = vm.palette
        return Button(action: toggle) {
            HStack(spacing: 5) {
                Image(systemName: collapsed ? "chevron.right" : "chevron.down")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundColor(p.faint)
                Image(systemName: icon)
                    .font(.system(size: 11))
                    .foregroundColor(p.faint)
                Text(name)
                    .font(ZedFonts.ui(12, weight: .medium))
                    .foregroundColor(p.muted)
                    .lineLimit(1)
                Spacer()
                Text("\(count)")
                    .font(ZedFonts.mono(10.5))
                    .foregroundColor(p.faint)
            }
            .padding(.horizontal, 6)
            .padding(.vertical, 5)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func folderHeader(name: String, count: Int) -> some View {
        let collapsed = collapsedFolders.contains(name)
        return sectionHeader(icon: "folder", name: name, count: count, collapsed: collapsed) {
            if collapsed { collapsedFolders.remove(name) } else { collapsedFolders.insert(name) }
        }
    }

    private func sessionRow(_ sess: SessionModel) -> some View {
        let p = vm.palette
        let selected = vm.snapshot.active_session_id == sess.id
        let hovered = hoveredSessionId == sess.id
        return HStack(spacing: 8) {
            if let img = BackendAssets.icon(for: sess.backend) {
                Image(nsImage: img)
                    .resizable()
                    .frame(width: 16, height: 16)
                    .clipShape(RoundedRectangle(cornerRadius: 3))
            } else {
                Image(systemName: "sparkles")
                    .font(.system(size: 12))
                    .foregroundColor(p.accent)
            }

            VStack(alignment: .leading, spacing: 1) {
                Text(sess.title)
                    .font(ZedFonts.ui(13, weight: selected ? .medium : .regular))
                    .foregroundColor(p.text)
                    .lineLimit(1)
                Text(subtitle(for: sess))
                    .font(ZedFonts.ui(11))
                    .foregroundColor(p.faint)
                    .lineLimit(1)
            }
            Spacer(minLength: 4)
            if sess.emergency_alert?.status == "active" {
                Circle().fill(p.danger).frame(width: 7, height: 7)
            } else if sess.running {
                Circle().fill(p.green).frame(width: 7, height: 7)
            } else if sess.isUnread {
                Circle().fill(p.accent).frame(width: 7, height: 7)
            }
        }
        .padding(.horizontal, 8)
        .frame(minHeight: ZedMetrics.sessionRowHeight)
        .background(
            RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact)
                .fill(selected ? p.surface3 : (hovered ? p.surface2 : Color.clear))
        )
        .contentShape(Rectangle())
        .onHover { inside in hoveredSessionId = inside ? sess.id : nil }
        .onTapGesture {
            vm.selectSession(sess.id)
        }
        .contextMenu {
            Button(sess.pinned ? "Unpin" : "Pin") {
                vm.dispatch(["type": "patch_session", "session_id": sess.id, "pinned": !sess.pinned])
            }
            Button("Open in Split Pane") {
                vm.splitPaneEnabled = true
                vm.selectSession(sess.id, secondary: true)
            }
            Button("Fork Chat") {
                vm.dispatch(["type": "fork_session", "source_session_id": sess.id])
            }
            if sess.archived {
                Button("Unarchive chat") {
                    vm.unarchiveSession(sess.id)
                }
            } else {
                Button("Archive") {
                    vm.archiveSession(sess.id)
                }
            }
            Divider()
            Button("Delete", role: .destructive) {
                vm.dispatch(["type": "delete_session", "session_id": sess.id])
            }
        }
    }

    private func subtitle(for sess: SessionModel) -> String {
        let b = sess.backend.capitalized
        if let m = sess.model, !m.isEmpty {
            if let e = sess.effort, !e.isEmpty {
                return "\(b) · \(m) · \(e)"
            }
            return "\(b) · \(m)"
        }
        return b
    }

    private func sidebarUtilityRow(icon: String, title: String, badge: String, action: @escaping () -> Void) -> some View {
        let p = vm.palette
        return Button(action: action) {
            HStack(spacing: 8) {
                Image(systemName: icon)
                    .font(.system(size: 12))
                    .foregroundColor(p.muted)
                    .frame(width: 16)
                Text(title)
                    .font(ZedFonts.ui(12.5))
                    .foregroundColor(p.text)
                Spacer()
                Text(badge)
                    .font(ZedFonts.mono(10))
                    .foregroundColor(p.faint)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(p.surface2.opacity(0.45), in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
        }
        .buttonStyle(.plain)
    }

    private func iconButton(_ systemName: String, help: String, action: @escaping () -> Void) -> some View {
        let p = vm.palette
        return Button(action: action) {
            Image(systemName: systemName)
                .font(.system(size: 12.5, weight: .medium))
                .foregroundColor(p.muted)
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(help)
    }

    private func statusDotColor(_ p: ZedPalette) -> Color {
        switch vm.snapshot.connection_state {
        case "online": return p.green
        case "connecting", "retrying", "degraded": return p.amber
        case "offline": return p.danger
        default: return p.accent
        }
    }

    private var shortServerAddress: String {
        let raw = vm.activeProfile?.server_url ?? "127.0.0.1:7850"
        return raw.replacingOccurrences(of: "http://", with: "")
            .replacingOccurrences(of: "https://", with: "")
    }

    private var transportBadge: String {
        let t = vm.snapshot.metrics.transport == "adk2quic" ? "QUIC" : "HTTP"
        let rtt = vm.snapshot.metrics.rtt_ms
        return rtt > 0 ? "\(t) · \(rtt)ms" : "\(t) · Zstd"
    }
}
