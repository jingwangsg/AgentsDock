import AgentsDockCoreSwift
import SwiftUI

public struct SettingsSheetView: View {
    @Bindable var vm: AppViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var name = "Remote Hub"
    @State private var httpUrl = "http://127.0.0.1:7851"
    @State private var quicAddr = "127.0.0.1:7852"
    @State private var token = ""
    @State private var fingerprint = ""

    public var body: some View {
        let p = vm.palette
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("Settings · Servers & Performance")
                    .font(ZedFonts.ui(15, weight: .semibold))
                    .foregroundColor(p.text)
                Spacer()
                Button("Done") { dismiss() }
                    .buttonStyle(.plain)
                    .font(ZedFonts.ui(12.5, weight: .medium))
                    .foregroundColor(p.accent)
            }

            // Saved profiles
            VStack(alignment: .leading, spacing: 6) {
                Text("SAVED SERVERS")
                    .font(ZedFonts.ui(10.5, weight: .semibold))
                    .foregroundColor(p.faint)
                ForEach(vm.snapshot.profiles) { prof in
                    let active = vm.snapshot.active_profile_id == prof.id
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(prof.name).font(ZedFonts.ui(13, weight: .medium)).foregroundColor(p.text)
                            Text("\(prof.server_url)\(prof.quic_addr.map { " · QUIC \($0)" } ?? "")")
                                .font(ZedFonts.mono(11)).foregroundColor(p.faint)
                        }
                        Spacer()
                        if active {
                            Text("Active")
                                .font(ZedFonts.ui(11, weight: .semibold))
                                .foregroundColor(p.green)
                        } else {
                            Button("Switch") {
                                vm.dispatch(["type": "select_profile", "profile_id": prof.id])
                                vm.syncAsync()
                            }
                            .buttonStyle(.plain)
                            .foregroundColor(p.accent)
                        }
                    }
                    .padding(8)
                    .background(active ? p.surface3 : p.bg, in: RoundedRectangle(cornerRadius: 4))
                    .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
                }
            }

            Divider()

            // Add / Update server profile
            VStack(alignment: .leading, spacing: 6) {
                Text("ADD SERVER PROFILE")
                    .font(ZedFonts.ui(10.5, weight: .semibold))
                    .foregroundColor(p.faint)
                fieldRow("Name", $name, p)
                fieldRow("HTTP URL", $httpUrl, p)
                fieldRow("QUIC Addr (optional)", $quicAddr, p)
                fieldRow("Access Token", $token, p)
                fieldRow("QUIC Cert SHA-256 (optional)", $fingerprint, p)

                HStack {
                    Button("Save & Connect") {
                        let id = "srv_\(UUID().uuidString.prefix(8).lowercased())"
                        var prof: [String: Any] = [
                            "id": id,
                            "name": name,
                            "server_url": httpUrl,
                            "access_token": token,
                            "hidden": false,
                            "preferred_transport": quicAddr.isEmpty ? "legacyhttpws" : "adk2quic",
                            "bandwidth_mode": vm.snapshot.bandwidth_mode,
                        ]
                        if !quicAddr.isEmpty { prof["quic_addr"] = quicAddr }
                        if !fingerprint.isEmpty { prof["cert_fingerprint_sha256"] = fingerprint }
                        vm.dispatch(["type": "upsert_profile", "profile": prof])
                        vm.dispatch(["type": "select_profile", "profile_id": id])
                        vm.syncAsync()
                    }
                    .buttonStyle(.plain)
                    .font(ZedFonts.ui(12.5, weight: .semibold))
                    .foregroundColor(p.textOnAccent)
                    .padding(.horizontal, 12).padding(.vertical, 6)
                    .background(p.accent, in: RoundedRectangle(cornerRadius: 4))

                    Spacer()

                    Button(p.isLight ? "Switch to One Dark" : "Switch to One Light") {
                        vm.toggleTheme()
                    }
                    .buttonStyle(.plain)
                    .font(ZedFonts.ui(12))
                    .foregroundColor(p.muted)
                }
            }
        }
        .padding(18)
        .frame(width: 520)
        .background(p.surface)
    }

    private func fieldRow(_ label: String, _ binding: Binding<String>, _ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).font(ZedFonts.ui(11)).foregroundColor(p.muted)
            TextField(label, text: binding)
                .textFieldStyle(.plain)
                .font(ZedFonts.mono(12))
                .foregroundColor(p.text)
                .padding(7)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
        }
    }
}

public struct NewChatSheetView: View {
    @Bindable var vm: AppViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var title = ""
    @State private var backend = "claude"
    @State private var folder = "General"
    @State private var cwd = FileManager.default.currentDirectoryPath
    @State private var model = "Opus 4.8"
    @State private var effort = "high"

    public var body: some View {
        let p = vm.palette
        VStack(alignment: .leading, spacing: 12) {
            Text("New Agent Chat")
                .font(ZedFonts.ui(15, weight: .semibold))
                .foregroundColor(p.text)

            HStack(spacing: 6) {
                ForEach(["claude", "codex", "cursor", "gemini", "opencode"], id: \.self) { b in
                    let active = backend == b
                    Button {
                        backend = b
                    } label: {
                        HStack(spacing: 4) {
                            if let img = BackendAssets.icon(for: b) {
                                Image(nsImage: img).resizable().frame(width: 14, height: 14)
                            }
                            Text(b.capitalized).font(ZedFonts.ui(12, weight: active ? .semibold : .regular))
                        }
                        .foregroundColor(active ? p.textOnAccent : p.text)
                        .padding(.horizontal, 8).padding(.vertical, 5)
                        .background(active ? p.accent : p.bg, in: RoundedRectangle(cornerRadius: 4))
                        .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                }
            }

            TextField("Title (optional)", text: $title).textFieldStyle(.plain).font(ZedFonts.ui(13))
                .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            TextField("Folder", text: $folder).textFieldStyle(.plain).font(ZedFonts.ui(12.5))
                .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            TextField("Working directory", text: $cwd).textFieldStyle(.plain).font(ZedFonts.mono(12))
                .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            HStack {
                TextField("Model", text: $model).textFieldStyle(.plain).font(ZedFonts.mono(12))
                    .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                TextField("Effort", text: $effort).textFieldStyle(.plain).font(ZedFonts.mono(12))
                    .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            }

            HStack {
                Button("Cancel") { dismiss() }.buttonStyle(.plain).foregroundColor(p.muted)
                Spacer()
                Button("Create Chat") {
                    vm.createNewChat(title: title, backend: backend, folder: folder, cwd: cwd, model: model, effort: effort)
                    dismiss()
                }
                .buttonStyle(.plain)
                .font(ZedFonts.ui(12.5, weight: .semibold))
                .foregroundColor(p.textOnAccent)
                .padding(.horizontal, 14).padding(.vertical, 6)
                .background(p.accent, in: RoundedRectangle(cornerRadius: 4))
            }
        }
        .padding(18)
        .frame(width: 480)
        .background(p.surface)
    }
}
