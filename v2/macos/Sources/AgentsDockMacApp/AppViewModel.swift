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

@MainActor
@Observable
public final class AppViewModel {
    public let core: AgentsDockCoreBridge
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
    public var expandedBlobs: [String: String] = [:]
    public var statusMessage: String? = nil
    public var isSyncing: Bool = false
    public var gitSnapshotJson: String = ""
    public var exportedContent: String? = nil
    public var canvasURLString: String = ""

    public var palette: ZedPalette {
        ZedPalette.forTheme(snapshot.theme)
    }

    public var activeSession: SessionModel? {
        guard let id = snapshot.active_session_id else { return nil }
        return snapshot.sessions.first { $0.id == id }
    }

    public var activeProfile: ServerProfileModel? {
        guard let id = snapshot.active_profile_id else { return snapshot.profiles.first }
        return snapshot.profiles.first { $0.id == id }
    }

    public init(dbPath: String? = nil) {
        let resolvedPath: String
        if let dbPath {
            resolvedPath = dbPath
        } else {
            let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
                .appendingPathComponent("AgentsDockV2", isDirectory: true)
            try? FileManager.default.createDirectory(at: appSupport, withIntermediateDirectories: true)
            resolvedPath = appSupport.appendingPathComponent("state.sqlite3").path
        }

        let bridge = try! AgentsDockCoreBridge(dbPath: resolvedPath)
        self.core = bridge
        self.snapshot = try! bridge.snapshot()
        self.draftText = self.snapshot.draft

        // Point default Local Hub at port 7851 (QUIC 7852) if brand new DB
        if self.snapshot.profiles.count == 1,
           let first = self.snapshot.profiles.first,
           first.server_url == "http://127.0.0.1:7850" {
            let hub = ServerProfileModel(
                id: "default",
                name: "Rust Hub v2 (7851)",
                server_url: "http://localhost:7851",
                quic_addr: "127.0.0.1:7852",
                access_token: "",
                preferred_transport: "adk2quic",
                bandwidth_mode: "auto"
            )
            try? bridge.dispatchRaw([
                "type": "upsert_profile",
                "profile": encodeToDict(hub),
            ])
            refreshSnapshot()
        }
    }

    public func refreshSnapshot() {
        if let snap = try? core.snapshot() {
            let prevSid = self.snapshot.active_session_id
            self.snapshot = snap
            if prevSid != snap.active_session_id {
                self.draftText = snap.draft
            }
        }
    }

    public func dispatch(_ cmd: [String: Any]) {
        do {
            _ = try core.dispatchRaw(cmd)
            refreshSnapshot()
        } catch {
            statusMessage = error.localizedDescription
        }
    }

    public func selectSession(_ id: String?, secondary: Bool = false) {
        if let cur = snapshot.active_session_id, !secondary {
            try? core.dispatchRaw(["type": "set_draft", "session_id": cur, "text": draftText])
        }
        dispatch(["type": "select_session", "session_id": id as Any, "secondary_pane": secondary])
    }

    public func createNewChat(
        title: String,
        backend: String = "claude",
        folder: String = "General",
        cwd: String = "",
        model: String = "",
        effort: String = "high"
    ) {
        var cmd: [String: Any] = [
            "type": "create_session",
            "title": title.isEmpty ? "New chat" : title,
            "backend": backend,
            "folder": folder.isEmpty ? "General" : folder,
            "effort": effort,
        ]
        if !cwd.isEmpty { cmd["cwd"] = cwd }
        if !model.isEmpty { cmd["model"] = model }
        dispatch(cmd)
        syncAsync()
    }

    public func sendDraft(mode: String = "start") {
        let prompt = draftText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty else { return }
        guard let sid = snapshot.active_session_id else {
            createNewChat(title: String(prompt.prefix(40)))
            if let newSid = snapshot.active_session_id {
                dispatch(["type": "send_turn", "session_id": newSid, "prompt": prompt, "mode": mode])
                draftText = ""
                syncAsync()
            }
            return
        }
        dispatch(["type": "send_turn", "session_id": sid, "prompt": prompt, "mode": mode])
        draftText = ""
        syncAsync()
    }

    public func syncAsync() {
        guard !isSyncing else { return }
        isSyncing = true
        let bridge = self.core
        Task.detached(priority: .userInitiated) {
            let result: Result<[String: Any], Error> = Result {
                try bridge.syncNow()
            }
            await MainActor.run {
                self.isSyncing = false
                switch result {
                case .success:
                    self.statusMessage = nil
                case .failure(let err):
                    self.statusMessage = "Offline / cached (\(err.localizedDescription))"
                }
                self.refreshSnapshot()
            }
        }
    }

    public func runSearch() {
        let q = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        if q.isEmpty {
            searchHits = []
            return
        }
        let bridge = self.core
        Task.detached(priority: .userInitiated) {
            let hits = (try? bridge.searchHistory(query: q)) ?? []
            await MainActor.run {
                self.searchHits = hits
            }
        }
    }

    public func expandBlob(_ sha256: String) {
        if expandedBlobs[sha256] != nil { return }
        let bridge = self.core
        Task.detached(priority: .userInitiated) {
            let text = (try? bridge.expandBlob(sha256: sha256)) ?? "[Blob unavailable offline]"
            await MainActor.run {
                self.expandedBlobs[sha256] = text
            }
        }
    }

    public func sendTerminalInput(_ text: String) {
        guard let sid = snapshot.active_session_id else { return }
        dispatch(["type": "terminal_feed", "session_id": sid, "data_utf8": text])
    }

    public func toggleTheme() {
        let next = snapshot.theme == "light" ? "dark" : "light"
        dispatch(["type": "set_theme", "theme": next])
    }

    public func setBandwidthMode(_ mode: String) {
        dispatch(["type": "set_bandwidth_mode", "mode": mode])
    }

    public func exportActive(format: String) {
        guard let sid = snapshot.active_session_id else { return }
        if let res = try? core.dispatchRaw(["type": "export_session", "session_id": sid, "format": format]),
           let data = res["data"] as? [String: Any],
           let content = data["content"] as? String {
            self.exportedContent = content
        }
    }
}

private func encodeToDict<T: Encodable>(_ value: T) -> [String: Any] {
    guard let data = try? JSONEncoder().encode(value),
          let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    else { return [:] }
    return obj
}
