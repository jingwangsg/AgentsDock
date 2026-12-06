import AgentsDockCoreSwift
import AppKit
import SwiftUI

@main
struct AgentsDockV2MacApp: App {
    @State private var vm = AppViewModel()

    init() {
        ZedFonts.registerBundledFonts()
    }

    var body: some Scene {
        WindowGroup("AgentsDock") {
            RootWorkspaceView(vm: vm)
                .preferredColorScheme(vm.palette.isLight ? .light : .dark)
                .frame(minWidth: 960, minHeight: 620)
                .onAppear {
                    vm.syncAsync()
                }
                .onReceive(NotificationCenter.default.publisher(for: NSApplication.willTerminateNotification)) { _ in
                    vm.handleAppWillTerminate()
                }
        }
        .windowStyle(.titleBar)
        .commands {
            CommandGroup(replacing: .newItem) {
                Button("New Chat") { vm.showNewChat = true }
                    .keyboardShortcut("n", modifiers: .command)
            }
            CommandMenu("Workspace") {
                Button("Search History") {
                    if !vm.sidebarVisible {
                        vm.sidebarVisible = true
                        vm.showSearch = true
                    } else {
                        vm.showSearch.toggle()
                    }
                }
                .keyboardShortcut("k", modifiers: .command)
                Button("Toggle Sidebar") { vm.sidebarVisible.toggle() }
                    .keyboardShortcut("s", modifiers: [.command, .control])
                Button("Toggle Inspector") { vm.inspectorVisible.toggle() }
                    .keyboardShortcut("i", modifiers: .command)
                Button("Toggle Split Pane") { vm.splitPaneEnabled.toggle() }
                    .keyboardShortcut("\\", modifiers: .command)
                Button("Sync Now") { vm.syncAsync() }
                    .keyboardShortcut("r", modifiers: [.command, .shift])
                Divider()
                Button("Toggle One Dark / One Light") { vm.toggleTheme() }
                    .keyboardShortcut("t", modifiers: [.command, .shift])
            }
        }
    }
}

struct RootWorkspaceView: View {
    @Bindable var vm: AppViewModel

    var body: some View {
        let p = vm.palette
        // load-bearing: keep primary ChatWorkspaceView mounted unconditionally in the outer HStack
        // so toggling splitPaneEnabled never destroys WKWebView/TerminalGridNSView/timeline state.
        HStack(spacing: 0) {
            if vm.sidebarVisible {
                SidebarView(vm: vm)
            }

            ChatWorkspaceView(vm: vm)

            if vm.splitPaneEnabled {
                Rectangle().fill(p.border).frame(width: 1)
                SecondaryPaneView(vm: vm)
            }

            if vm.inspectorVisible {
                InspectorPanelView(vm: vm)
            }
        }
        .background(p.surface)
        .sheet(isPresented: $vm.showSettings) {
            SettingsSheetView(vm: vm)
        }
        .sheet(isPresented: $vm.showNewChat) {
            NewChatSheetView(vm: vm)
        }
        .sheet(isPresented: Binding(
            get: { vm.exportedContent != nil },
            set: { if !$0 { vm.exportedContent = nil } }
        )) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text("Exported Transcript").font(ZedFonts.ui(14, weight: .semibold)).foregroundColor(p.text)
                    Spacer()
                    Button("Copy") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(vm.exportedContent ?? "", forType: .string)
                    }
                    Button("Close") { vm.exportedContent = nil }
                }
                ScrollView {
                    Text(vm.exportedContent ?? "")
                        .font(ZedFonts.mono(12))
                        .foregroundColor(p.text)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            .padding(16)
            .frame(width: 640, height: 480)
            .background(p.surface)
        }
    }
}

struct SecondaryPaneView: View {
    @Bindable var vm: AppViewModel

    var body: some View {
        let p = vm.palette
        let sec = vm.secondarySession
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 1) {
                    Text(sec?.title ?? "Split Pane")
                        .font(ZedFonts.ui(13.5, weight: .semibold))
                        .foregroundColor(p.text)
                        .lineLimit(1)
                    if let sec {
                        Text("\(sec.backend.capitalized) · \(sec.running ? "Running" : "Idle")")
                            .font(ZedFonts.mono(10.5))
                            .foregroundColor(p.faint)
                    }
                }
                Spacer()
                if let sec {
                    Button("Focus Primary") {
                        vm.selectSession(sec.id)
                    }
                    .buttonStyle(.plain)
                    .font(ZedFonts.ui(11.5, weight: .medium))
                    .foregroundColor(p.accent)
                }
                Button {
                    vm.splitPaneEnabled = false
                } label: {
                    Image(systemName: "xmark").foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 12)
            .frame(height: 48)
            .background(p.surface)
            .overlay(alignment: .bottom) { Rectangle().fill(p.border).frame(height: 1) }

            if let sec {
                NativeTimelineView(vm: vm, isSecondary: true)

                if sec.archived {
                    HStack(spacing: 8) {
                        Text("Archived chat (read-only)")
                            .font(ZedFonts.ui(12))
                            .foregroundColor(p.muted)
                        Spacer()
                        Button("Unarchive chat") {
                            vm.unarchiveSession(sec.id)
                        }
                        .buttonStyle(.plain)
                        .font(ZedFonts.ui(12, weight: .semibold))
                        .foregroundColor(p.accent)
                    }
                    .padding(10)
                    .background(p.bg)
                    .overlay(alignment: .top) { Rectangle().fill(p.border).frame(height: 1) }
                } else {
                    HStack(spacing: 8) {
                        TextField("Reply in split pane...", text: $vm.secondaryDraftText, axis: .vertical)
                            .textFieldStyle(.plain)
                            .font(ZedFonts.ui(13))
                            .foregroundColor(p.text)
                            .lineLimit(1...4)
                            .onSubmit {
                                vm.sendSecondaryDraft(mode: sec.running ? "queue" : "start")
                            }
                        if sec.running {
                            Button("Queue") {
                                vm.sendSecondaryDraft(mode: "queue")
                            }
                            .buttonStyle(.plain)
                            .font(ZedFonts.ui(11.5, weight: .medium))
                            .foregroundColor(p.amber)
                            .padding(.horizontal, 8)
                            .padding(.vertical, 4)
                            .background(p.amberSurface, in: RoundedRectangle(cornerRadius: 4))

                            Button {
                                vm.dispatch(["type": "stop_session", "session_id": sec.id])
                            } label: {
                                Image(systemName: "stop.fill")
                                    .font(.system(size: 10))
                                    .foregroundColor(.white)
                                    .frame(width: 24, height: 22)
                                    .background(p.danger, in: RoundedRectangle(cornerRadius: 4))
                            }
                            .buttonStyle(.plain)
                        } else {
                            Button {
                                vm.sendSecondaryDraft(mode: "start")
                            } label: {
                                Image(systemName: "arrow.up")
                                    .font(.system(size: 11, weight: .bold))
                                    .foregroundColor(p.textOnAccent)
                                    .frame(width: 24, height: 22)
                                    .background(p.accent, in: RoundedRectangle(cornerRadius: 4))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(10)
                    .background(p.bg)
                    .overlay(alignment: .top) { Rectangle().fill(p.border).frame(height: 1) }
                }
            } else {
                VStack(spacing: 8) {
                    Text("Right-click any chat in the sidebar and choose 'Open in Split Pane'.")
                        .font(ZedFonts.ui(12.5))
                        .foregroundColor(p.muted)
                        .multilineTextAlignment(.center)
                }
                .padding(20)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(p.surface)
    }
}
