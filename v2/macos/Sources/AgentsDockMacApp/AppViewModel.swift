import AgentsDockCoreSwift
import Foundation
import Observation
import SwiftUI

public enum CenterTab: String, CaseIterable {
    case chat = "Chat"
    case pinned = "PINNED"
    case terminal = "Terminal"
    case canvas = "Canvas"
}

public enum InspectorTab: String, CaseIterable {
    case filesGit = "Changes"
    case jobs = "Jobs"
    case sideChat = "Side"
    case team = "Team"
    case metrics = "Perf"
}

public struct DispatchOutcome {
    public let ok: Bool
    public let data: Any?
    public let error: String?
}

public struct EngineNotificationItem: Identifiable, Equatable {
    public let id: String
    public let kind: String
    public let title: String
    public let message: String
    public let sessionId: String?
}

@MainActor
@Observable
public final class AppViewModel {
    private static let outboxMutatingCommands: Set<String> = [
        "create_session", "patch_session", "delete_session", "send_turn", "stop_session",
        "reorder_queue", "delete_queued_turn", "edit_queued_turn", "steer_queued_turn",
        "rewind_session", "fork_session", "mark_read", "raise_emergency", "acknowledge_emergency",
        "set_goal", "clear_goal", "add_pin", "remove_pin", "create_job", "delete_job", "toggle_job",
        "create_folder", "rename_folder", "handover_session", "upsert_file", "delete_file",
        "create_surface", "delete_surface", "create_group_chat", "create_side_chat",
        "set_folder_order", "secure_peer_generate_invite", "send_team_mail",
    ]

    public let core: AgentsDockCoreBridge?
    public let tokenStore: TokenStore
    public var snapshot: EngineSnapshotModel
    public var sidebarVisible: Bool = true
    public var inspectorVisible: Bool = false
    public var splitPaneEnabled: Bool = false
    public var centerTab: CenterTab = .chat
    public var inspectorTab: InspectorTab = .filesGit
    public var showSettings: Bool = false
    public var showNewChat: Bool = false
    public var showSearch: Bool = false
    public var searchQuery: String = ""
    public var searchHits: [SearchHitModel] = []
    public var draftText: String = ""
    public var secondaryDraftText: String = ""
    public var expandedBlobs: [String: String] = [:]
    public var loadingBlobs: Set<String> = []
    public var blobErrors: [String: String] = [:]
    public var statusMessage: String? = nil
    public var isSyncing: Bool = false
    public var gitStatusOutput: String = ""
    public var gitLoading: Bool = false
    public var gitError: String? = nil
    public var exportedContent: String? = nil
    public var canvasURLString: String = ""
    public var selectedCanvasId: String? = nil
    public var activeTerminalSurfaceId: String? = nil
    public var lastGeneratedInvite: String? = nil
    public var notifications: [EngineNotificationItem] = []

    private var pendingResync: Bool = false
    private var searchTask: Task<Void, Never>? = nil
    private var searchVersion: UInt64 = 0
    private var notificationPollTask: Task<Void, Never>? = nil

    public var palette: ZedPalette { ZedPalette.forTheme(snapshot.theme) }

    public var activeSession: SessionModel? {
        guard let id = snapshot.active_session_id else { return nil }
        return snapshot.sessions.first { $0.id == id }
    }

    public var secondarySession: SessionModel? {
        guard let id = snapshot.secondary_session_id else { return nil }
        return snapshot.sessions.first { $0.id == id }
    }

    public var activeProfile: ServerProfileModel? {
        guard let id = snapshot.active_profile_id else { return snapshot.profiles.first }
        return snapshot.profiles.first { $0.id == id }
    }

    public var effectiveBannerMessage: String? {
        if let msg = statusMessage, !msg.isEmpty { return msg }
        if let err = snapshot.last_error, !err.isEmpty { return err }
        return nil
    }

    public init(dbPath: String? = nil, tokenStore: TokenStore = KeychainTokenStore(), enablePolling: Bool = true) {
        self.tokenStore = tokenStore
        let resolvedPath: String
        if let dbPath {
            resolvedPath = dbPath
        } else if let appSupportBase = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first {
            let appSupport = appSupportBase.appendingPathComponent("AgentsDockV2", isDirectory: true)
            try? FileManager.default.createDirectory(at: appSupport, withIntermediateDirectories: true)
            resolvedPath = appSupport.appendingPathComponent("state.sqlite3").path
        } else {
            resolvedPath = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("agentsdock_v2.sqlite3").path
        }

        do {
            let bridge = try AgentsDockCoreBridge(dbPath: resolvedPath)
            let initial = try bridge.snapshot()
            self.core = bridge
            self.snapshot = initial
            self.draftText = initial.draft
            self.statusMessage = initial.last_error
            injectStoredKeychainTokens(profiles: initial.profiles)
            if enablePolling {
                startNotificationPolling()
            }
        } catch {
            self.core = nil
            self.snapshot = .empty
            self.statusMessage = "Failed to open local database: \(error.localizedDescription)"
        }
    }

    private func injectStoredKeychainTokens(profiles: [ServerProfileModel]) {
        guard let core else { return }
        for prof in profiles {
            if let token = tokenStore.readToken(profileId: prof.id), !token.isEmpty {
                var hydrated = prof
                hydrated.access_token = token
                _ = try? core.dispatchRaw(["type": "upsert_profile", "profile": encodeToDict(hydrated)])
            }
        }
    }

    public func readStoredToken(for profileId: String) -> String {
        tokenStore.readToken(profileId: profileId) ?? ""
    }

    public func persistActiveDraft() {
        guard let core, let cur = snapshot.active_session_id else { return }
        _ = try? core.dispatchRaw(["type": "set_draft", "session_id": cur, "text": draftText])
    }

    public func handleAppWillTerminate() {
        notificationPollTask?.cancel()
        persistActiveDraft()
        // Scrub runtime tokens out of SQLite on clean exit; macOS Keychain remains canonical store.
        guard let core else { return }
        for prof in snapshot.profiles {
            if tokenStore.readToken(profileId: prof.id) != nil {
                var scrubbed = prof
                scrubbed.access_token = ""
                _ = try? core.dispatchRaw(["type": "upsert_profile", "profile": encodeToDict(scrubbed)])
            }
        }
    }

    public func refreshSnapshot() {
        guard let core else { return }
        do {
            let snap = try core.snapshot()
            let prevProfileId = self.snapshot.active_profile_id
            let prevSid = self.snapshot.active_session_id
            let prevSecSid = self.snapshot.secondary_session_id
            self.snapshot = snap

            if prevProfileId != snap.active_profile_id {
                resetProfileScopedUIState(draft: snap.draft, lastError: snap.last_error)
            } else {
                if prevSid != snap.active_session_id {
                    self.draftText = snap.draft
                    self.selectedCanvasId = nil
                }
                if prevSecSid != snap.secondary_session_id {
                    self.secondaryDraftText = ""
                }
            }
        } catch {
            statusMessage = "Snapshot failed: \(error.localizedDescription)"
        }
    }

    @discardableResult
    public func dispatch(_ cmd: [String: Any], syncIfOutboxMutating: Bool = true) -> DispatchOutcome {
        guard let core else {
            let msg = "Engine is not initialized"
            statusMessage = msg
            return DispatchOutcome(ok: false, data: nil, error: msg)
        }
        do {
            let res = try core.dispatchRaw(cmd)
            let data = res["data"]
            refreshSnapshot()
            pollNotifications()
            if syncIfOutboxMutating,
               let type = cmd["type"] as? String,
               Self.outboxMutatingCommands.contains(type) {
                syncAsync()
            }
            return DispatchOutcome(ok: true, data: data, error: nil)
        } catch {
            let msg = error.localizedDescription
            statusMessage = msg
            return DispatchOutcome(ok: false, data: nil, error: msg)
        }
    }

    @discardableResult
    public func saveProfile(_ profile: ServerProfileModel, accessToken: String?, select: Bool = false) -> Bool {
        let existing = snapshot.profiles.first { $0.id == profile.id }
        let activeEndpointChanged = snapshot.active_profile_id == profile.id
            && existing.map { $0.server_url != profile.server_url || $0.quic_addr != profile.quic_addr } == true
        let resolvedToken: String
        if let accessToken {
            do {
                try tokenStore.saveToken(accessToken, profileId: profile.id)
            } catch {
                statusMessage = "Keychain save warning: \(error.localizedDescription)"
            }
            resolvedToken = accessToken
        } else {
            resolvedToken = tokenStore.readToken(profileId: profile.id) ?? ""
        }
        var withToken = profile
        withToken.access_token = resolvedToken
        let outcome = dispatch(["type": "upsert_profile", "profile": encodeToDict(withToken)], syncIfOutboxMutating: false)
        guard outcome.ok else { return false }
        if activeEndpointChanged {
            resetProfileScopedUIState(draft: snapshot.draft, lastError: snapshot.last_error)
        }
        if select {
            return selectProfile(profile.id)
        }
        syncAsync()
        return true
    }

    private func resetProfileScopedUIState(draft: String, lastError: String?) {
        searchTask?.cancel()
        searchVersion &+= 1
        searchQuery = ""
        searchHits = []
        draftText = draft
        secondaryDraftText = ""
        canvasURLString = ""
        selectedCanvasId = nil
        activeTerminalSurfaceId = nil
        exportedContent = nil
        gitStatusOutput = ""
        gitError = nil
        lastGeneratedInvite = nil
        expandedBlobs = [:]
        loadingBlobs = []
        blobErrors = [:]
        statusMessage = lastError
    }

    @discardableResult
    public func selectProfile(_ profileId: String) -> Bool {
        persistActiveDraft()
        if let prof = snapshot.profiles.first(where: { $0.id == profileId }),
           let token = tokenStore.readToken(profileId: profileId), !token.isEmpty {
            var hydrated = prof
            hydrated.access_token = token
            _ = try? core?.dispatchRaw(["type": "upsert_profile", "profile": encodeToDict(hydrated)])
        }
        let outcome = dispatch(["type": "select_profile", "profile_id": profileId], syncIfOutboxMutating: false)
        if outcome.ok {
            syncAsync()
        }
        return outcome.ok
    }

    @discardableResult
    public func deleteProfile(_ profileId: String) -> Bool {
        persistActiveDraft()
        let outcome = dispatch(["type": "delete_profile", "profile_id": profileId], syncIfOutboxMutating: false)
        if outcome.ok {
            try? tokenStore.deleteToken(profileId: profileId)
            syncAsync()
        }
        return outcome.ok
    }

    public func selectSession(_ id: String?, secondary: Bool = false) {
        if !secondary {
            persistActiveDraft()
        }
        var cmd: [String: Any] = ["type": "select_session", "secondary_pane": secondary]
        if let id {
            cmd["session_id"] = id
        } else {
            cmd["session_id"] = NSNull()
        }
        let outcome = dispatch(cmd, syncIfOutboxMutating: false)
        if outcome.ok, id != nil {
            syncAsync()
        }
    }

    public func archiveSession(_ sessionId: String) {
        let wasActive = snapshot.active_session_id == sessionId
        let outcome = dispatch(["type": "patch_session", "session_id": sessionId, "archived": true])
        if outcome.ok && wasActive {
            let nextActive = snapshot.sessions.first { !$0.archived && $0.id != sessionId }?.id
            selectSession(nextActive)
        }
    }

    public func unarchiveSession(_ sessionId: String) {
        dispatch(["type": "patch_session", "session_id": sessionId, "archived": false])
    }

    @discardableResult
    public func createNewChat(
        title: String,
        backend: String = "claude",
        folder: String = "General",
        cwd: String = "",
        model: String = "",
        effort: String = "high"
    ) -> Bool {
        persistActiveDraft()
        var cmd: [String: Any] = [
            "type": "create_session",
            "title": title.isEmpty ? "New chat" : title,
            "backend": backend,
            "folder": folder.isEmpty ? "General" : folder,
            "effort": effort,
        ]
        if !cwd.isEmpty { cmd["cwd"] = cwd }
        if !model.isEmpty { cmd["model"] = model }
        return dispatch(cmd).ok
    }

    public func sendDraft(mode: String = "start") {
        let prompt = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty else { return }
        if activeSession?.archived == true {
            statusMessage = "Unarchive this chat before sending new messages."
            return
        }
        guard let sid = snapshot.active_session_id else {
            guard createNewChat(title: String(prompt.prefix(40))),
                  let newSid = snapshot.active_session_id
            else { return }
            let outcome = dispatch(["type": "send_turn", "session_id": newSid, "prompt": prompt, "mode": mode])
            if outcome.ok {
                draftText = ""
            }
            return
        }
        let outcome = dispatch(["type": "send_turn", "session_id": sid, "prompt": prompt, "mode": mode])
        if outcome.ok {
            draftText = ""
        }
    }

    public func sendSecondaryDraft(mode: String = "start") {
        let prompt = secondaryDraftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty, let sid = snapshot.secondary_session_id else { return }
        if secondarySession?.archived == true {
            statusMessage = "Unarchive this chat before sending new messages."
            return
        }
        let outcome = dispatch(["type": "send_turn", "session_id": sid, "prompt": prompt, "mode": mode])
        if outcome.ok {
            secondaryDraftText = ""
        }
    }

    public func syncAsync() {
        guard let core else { return }
        if isSyncing {
            pendingResync = true
            return
        }
        isSyncing = true
        pendingResync = false
        let startedProfileId = snapshot.active_profile_id
        Task.detached(priority: .userInitiated) {
            let result: Result<[String: Any], Error> = Result {
                try core.syncNow()
            }
            await MainActor.run {
                self.isSyncing = false
                if self.snapshot.active_profile_id == startedProfileId {
                    switch result {
                    case .success:
                        self.statusMessage = nil
                    case .failure(let err):
                        self.statusMessage = "Offline / cached (\(err.localizedDescription))"
                    }
                }
                self.refreshSnapshot()
                self.pollNotifications()
                if self.pendingResync {
                    self.pendingResync = false
                    self.syncAsync()
                }
            }
        }
    }

    public func pollNotifications() {
        guard let core else { return }
        let rawNotes = core.pollNotifications()
        guard !rawNotes.isEmpty else { return }
        for note in rawNotes {
            let kind = (note["kind"] as? String) ?? "info"
            let sessionId = note["session_id"] as? String
            let title: String
            let message: String
            switch kind {
            case "emergency":
                title = "Emergency · \((note["title"] as? String) ?? sessionId ?? "Chat")"
                message = (note["message"] as? String) ?? "Emergency alert raised"
            case "turn_finished":
                title = "Turn finished · \((note["title"] as? String) ?? sessionId ?? "Chat")"
                message = "Completed turn #\(note["seq"] ?? "")"
            case "server_identity_mismatch":
                title = "Server identity mismatch"
                message = "Expected \(note["expected"] ?? "?"), got \(note["actual"] ?? "?")"
            case "outbox_dead_letter":
                title = "Action rejected (\(note["action"] ?? ""))"
                message = (note["error"] as? String) ?? "Server rejected queued command"
            default:
                title = kind
                message = (note["message"] as? String) ?? (note["error"] as? String) ?? ""
            }
            let item = EngineNotificationItem(
                id: UUID().uuidString,
                kind: kind,
                title: title,
                message: message,
                sessionId: sessionId
            )
            notifications.append(item)
            if notifications.count > 20 {
                notifications.removeFirst(notifications.count - 20)
            }
        }
    }

    public func dismissNotification(_ id: String) {
        notifications.removeAll { $0.id == id }
    }

    private func startNotificationPolling() {
        notificationPollTask?.cancel()
        notificationPollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(5))
                guard !Task.isCancelled, let self else { break }
                self.pollNotifications()
            }
        }
    }

    public func runSearch() {
        searchVersion &+= 1
        searchTask?.cancel()
        let q = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        if q.isEmpty {
            searchHits = []
            return
        }
        guard let core else { return }
        let version = searchVersion
        let startedProfileId = snapshot.active_profile_id
        searchTask = Task.detached(priority: .userInitiated) {
            let hits = (try? core.searchHistory(query: q)) ?? []
            guard !Task.isCancelled else { return }
            await MainActor.run {
                guard self.searchVersion == version,
                      self.snapshot.active_profile_id == startedProfileId
                else { return }
                self.searchHits = hits
            }
        }
    }

    public func expandBlob(_ sha256: String) {
        guard let core else { return }
        if expandedBlobs[sha256] != nil || loadingBlobs.contains(sha256) { return }
        loadingBlobs.insert(sha256)
        blobErrors.removeValue(forKey: sha256)
        let startedProfileId = snapshot.active_profile_id
        Task.detached(priority: .userInitiated) {
            let result: Result<String, Error> = Result {
                try core.expandBlob(sha256: sha256)
            }
            await MainActor.run {
                guard self.snapshot.active_profile_id == startedProfileId else { return }
                self.loadingBlobs.remove(sha256)
                switch result {
                case .success(let text):
                    self.expandedBlobs[sha256] = text
                    self.blobErrors.removeValue(forKey: sha256)
                case .failure(let err):
                    // Never permanently cache offline errors so retry works once online.
                    self.blobErrors[sha256] = err.localizedDescription
                }
            }
        }
    }

    public func refreshGitSnapshot(repoPath: String) {
        guard let core else {
            gitError = "Engine not initialized"
            return
        }
        gitLoading = true
        gitError = nil
        let startedProfileId = snapshot.active_profile_id
        let sid = snapshot.active_session_id
        var cmd: [String: Any] = ["type": "git_snapshot", "repo_path": repoPath]
        if let sid { cmd["session_id"] = sid }
        Task.detached(priority: .userInitiated) {
            let result: Result<String, Error> = Result {
                let res = try core.dispatchRaw(cmd)
                guard let data = res["data"] else {
                    throw AgentsDockCoreError.invalidJSON
                }
                let raw = try JSONSerialization.data(withJSONObject: data, options: .prettyPrinted)
                guard let str = String(data: raw, encoding: .utf8) else {
                    throw AgentsDockCoreError.invalidJSON
                }
                return str
            }
            await MainActor.run {
                guard self.snapshot.active_profile_id == startedProfileId else { return }
                self.gitLoading = false
                switch result {
                case .success(let str):
                    self.gitStatusOutput = str
                    self.gitError = nil
                case .failure(let err):
                    self.gitError = err.localizedDescription
                    self.statusMessage = "Git snapshot failed: \(err.localizedDescription)"
                }
            }
        }
    }

    public func sendTerminalInput(_ text: String) {
        guard let sid = snapshot.active_session_id ?? activeTerminalSurfaceId else { return }
        dispatch(["type": "terminal_feed", "session_id": sid, "data_utf8": text], syncIfOutboxMutating: false)
    }

    public func resizeTerminal(cols: Int, rows: Int) {
        guard let sid = snapshot.active_session_id ?? activeTerminalSurfaceId else { return }
        dispatch([
            "type": "terminal_resize",
            "session_id": sid,
            "cols": max(20, min(400, cols)),
            "rows": max(6, min(160, rows)),
        ], syncIfOutboxMutating: false)
    }

    public func toggleTheme() {
        let next = snapshot.theme == "light" ? "dark" : "light"
        dispatch(["type": "set_theme", "theme": next], syncIfOutboxMutating: false)
    }

    public func setBandwidthMode(_ mode: String) {
        dispatch(["type": "set_bandwidth_mode", "mode": mode], syncIfOutboxMutating: false)
    }

    public func exportActive(format: String) {
        guard let core, let sid = snapshot.active_session_id else { return }
        let startedProfileId = snapshot.active_profile_id
        Task.detached(priority: .userInitiated) {
            let result: Result<String, Error> = Result {
                let res = try core.dispatchRaw(["type": "export_session", "session_id": sid, "format": format])
                guard let data = res["data"] as? [String: Any],
                      let content = data["content"] as? String
                else {
                    throw AgentsDockCoreError.invalidJSON
                }
                return content
            }
            await MainActor.run {
                guard self.snapshot.active_profile_id == startedProfileId else { return }
                switch result {
                case .success(let content):
                    self.exportedContent = content
                case .failure(let err):
                    self.statusMessage = "Export failed: \(err.localizedDescription)"
                }
            }
        }
    }
}

private func encodeToDict<T: Encodable>(_ value: T) -> [String: Any] {
    guard let data = try? JSONEncoder().encode(value),
          let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    else { return [:] }
    return obj
}
