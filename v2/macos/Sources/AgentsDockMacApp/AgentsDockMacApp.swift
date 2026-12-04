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
        }
        .windowStyle(.titleBar)
        .commands {
            CommandGroup(replacing: .newItem) {
                Button("New Chat") { vm.showNewChat = true }
                    .keyboardShortcut("n", modifiers: .command)
            }
            CommandMenu("Workspace") {
                Button("Search History") { vm.showSearch.toggle() }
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
        HStack(spacing: 0) {
            if vm.sidebarVisible {
                SidebarView(vm: vm)
            }

            if vm.splitPaneEnabled {
                HStack(spacing: 0) {
                    ChatWorkspaceView(vm: vm)
                    Rectangle().fill(p.border).frame(width: 1)
                    SecondaryPaneSummaryView(vm: vm)
                }
            } else {
                ChatWorkspaceView(vm: vm)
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

struct SecondaryPaneSummaryView: View {
    @Bindable var vm: AppViewModel

    var body: some View {
        let p = vm.palette
        let sec = vm.snapshot.sessions.first { $0.id == vm.snapshot.secondary_session_id }
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(sec?.title ?? "Split Pane")
                    .font(ZedFonts.ui(14, weight: .semibold))
                    .foregroundColor(p.text)
                Spacer()
                Button {
                    vm.splitPaneEnabled = false
                } label: {
                    Image(systemName: "xmark").foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
            }
            .padding(12)
            .overlay(alignment: .bottom) { Rectangle().fill(p.border).frame(height: 1) }

            if let sec {
                Text("Secondary session: \(sec.id) · \(sec.backend.capitalized)")
                    .font(ZedFonts.mono(12))
                    .foregroundColor(p.muted)
                    .padding(.horizontal, 12)
                Button("Focus in Primary Pane") {
                    vm.selectSession(sec.id)
                }
                .padding(.horizontal, 12)
            } else {
                Text("Right-click any chat in the sidebar and choose 'Open in Split Pane'.")
                    .font(ZedFonts.ui(12.5))
                    .foregroundColor(p.muted)
                    .padding(12)
            }
            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(p.surface)
    }
}
