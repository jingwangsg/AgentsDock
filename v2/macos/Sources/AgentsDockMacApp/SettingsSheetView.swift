import AgentsDockCoreSwift
import SwiftUI

public struct SettingsSheetView: View {
    @Bindable var vm: AppViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var editingProfileId: String? = nil
    @State private var name = "Local Hub"
    @State private var httpUrl = "http://127.0.0.1:7850"
    @State private var quicAddr = ""
    @State private var token = ""
    @State private var fingerprint = ""
    @State private var preservedServerIdentity: String? = nil
    @State private var preservedSshHost: String? = nil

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

            // Saved profiles (switch / edit / delete)
            VStack(alignment: .leading, spacing: 6) {
                Text("SAVED SERVERS")
                    .font(ZedFonts.ui(10.5, weight: .semibold))
                    .foregroundColor(p.faint)
                ForEach(vm.snapshot.profiles) { prof in
                    let active = vm.snapshot.active_profile_id == prof.id
                    HStack(spacing: 8) {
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
                                vm.selectProfile(prof.id)
                            }
                            .buttonStyle(.plain)
                            .font(ZedFonts.ui(11.5, weight: .medium))
                            .foregroundColor(p.accent)
                        }
                        Button("Edit") {
                            beginEditing(prof)
                        }
                        .buttonStyle(.plain)
                        .font(ZedFonts.ui(11.5))
                        .foregroundColor(p.muted)
                        Button {
                            if editingProfileId == prof.id {
                                resetForm()
                            }
                            vm.deleteProfile(prof.id)
                        } label: {
                            Image(systemName: "trash")
                                .font(.system(size: 11))
                                .foregroundColor(p.danger)
                        }
                        .buttonStyle(.plain)
                        .help("Delete server profile")
                    }
                    .padding(8)
                    .background(active ? p.surface3 : p.bg, in: RoundedRectangle(cornerRadius: 4))
                    .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
                }
            }

            Divider()

            // Add / Update server profile (tokens stored in macOS Keychain via SecureField)
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(editingProfileId == nil ? "ADD SERVER PROFILE" : "EDIT SERVER PROFILE")
                        .font(ZedFonts.ui(10.5, weight: .semibold))
                        .foregroundColor(p.faint)
                    Spacer()
                    if editingProfileId != nil {
                        Button("Cancel Edit") { resetForm() }
                            .buttonStyle(.plain)
                            .font(ZedFonts.ui(11))
                            .foregroundColor(p.muted)
                    }
                }
                fieldRow("Name", $name, p)
                fieldRow("HTTP URL", $httpUrl, p)
                fieldRow("QUIC Addr (optional)", $quicAddr, p)
                secureFieldRow("Access Token (stored in macOS Keychain)", $token, p)
                fieldRow("QUIC Cert SHA-256 (optional)", $fingerprint, p)

                HStack {
                    Button(editingProfileId == nil ? "Save & Connect" : "Update & Connect") {
                        let id = editingProfileId ?? "srv_\(UUID().uuidString.prefix(8).lowercased())"
                        let trimmedUrl = httpUrl.trimmingCharacters(in: .whitespacesAndNewlines)
                        let trimmedQuic = quicAddr.trimmingCharacters(in: .whitespacesAndNewlines)
                        let trimmedFp = fingerprint.trimmingCharacters(in: .whitespacesAndNewlines)
                        let profile = ServerProfileModel(
                            id: id,
                            name: name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "Server" : name.trimmingCharacters(in: .whitespacesAndNewlines),
                            server_url: trimmedUrl.isEmpty ? "http://127.0.0.1:7850" : trimmedUrl,
                            quic_addr: trimmedQuic.isEmpty ? nil : trimmedQuic,
                            cert_fingerprint_sha256: trimmedFp.isEmpty ? nil : trimmedFp,
                            access_token: "",
                            server_identity: editingProfileId != nil ? preservedServerIdentity : nil,
                            ssh_host: editingProfileId != nil ? preservedSshHost : nil,
                            hidden: false,
                            preferred_transport: trimmedQuic.isEmpty ? "legacyhttpws" : "adk2quic",
                            bandwidth_mode: vm.snapshot.bandwidth_mode
                        )
                        if vm.saveProfile(profile, accessToken: token, select: true) {
                            resetForm()
                        }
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
        .frame(width: 540)
        .background(p.surface)
    }

    private func beginEditing(_ prof: ServerProfileModel) {
        editingProfileId = prof.id
        name = prof.name
        httpUrl = prof.server_url
        quicAddr = prof.quic_addr ?? ""
        fingerprint = prof.cert_fingerprint_sha256 ?? ""
        preservedServerIdentity = prof.server_identity
        preservedSshHost = prof.ssh_host
        token = vm.readStoredToken(for: prof.id)
    }

    private func resetForm() {
        editingProfileId = nil
        name = "Local Hub"
        httpUrl = "http://127.0.0.1:7850"
        quicAddr = ""
        token = ""
        fingerprint = ""
        preservedServerIdentity = nil
        preservedSshHost = nil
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

    private func secureFieldRow(_ label: String, _ binding: Binding<String>, _ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).font(ZedFonts.ui(11)).foregroundColor(p.muted)
            SecureField(label, text: binding)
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
    @State private var cwd = ""
    @State private var model = ""
    @State private var effort = "high"

    private var currentBackendCatalog: RuntimeBackendCatalogModel? {
        vm.snapshot.runtime_catalog.catalog(for: backend)
    }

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
                        applyCatalogDefaults(for: b)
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
            TextField("Working directory (server default if blank)", text: $cwd).textFieldStyle(.plain).font(ZedFonts.mono(12))
                .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            HStack {
                TextField("Model (server default if blank)", text: $model).textFieldStyle(.plain).font(ZedFonts.mono(12))
                    .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                TextField("Effort", text: $effort).textFieldStyle(.plain).font(ZedFonts.mono(12))
                    .padding(8).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            }

            if let cat = currentBackendCatalog, !cat.models.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(cat.models, id: \.value) { opt in
                            let selected = model == opt.value
                            Button(opt.label) {
                                model = opt.value
                            }
                            .buttonStyle(.plain)
                            .font(ZedFonts.ui(11, weight: selected ? .semibold : .regular))
                            .foregroundColor(selected ? p.textOnAccent : p.muted)
                            .padding(.horizontal, 7).padding(.vertical, 3)
                            .background(selected ? p.accent : p.surface2, in: RoundedRectangle(cornerRadius: 4))
                        }
                    }
                }
            }

            HStack {
                Button("Cancel") { dismiss() }.buttonStyle(.plain).foregroundColor(p.muted)
                Spacer()
                Button("Create Chat") {
                    if vm.createNewChat(title: title, backend: backend, folder: folder, cwd: cwd, model: model, effort: effort) {
                        dismiss()
                    }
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
        .onAppear {
            cwd = vm.snapshot.health?.default_cwd ?? ""
            if let defBackend = vm.snapshot.health?.default_backend, !defBackend.isEmpty {
                backend = defBackend
            }
            applyCatalogDefaults(for: backend)
        }
    }

    private func applyCatalogDefaults(for targetBackend: String) {
        if let cat = vm.snapshot.runtime_catalog.catalog(for: targetBackend) {
            model = cat.default_model
            effort = cat.default_effort.isEmpty ? "high" : cat.default_effort
        } else {
            model = ""
            effort = "high"
        }
    }
}
