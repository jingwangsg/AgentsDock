import CAgentsDockCore
import Foundation

public enum AgentsDockCoreError: Error, LocalizedError {
    case failedToInitialize
    case invalidJSON
    case commandFailed(String)

    public var errorDescription: String? {
        switch self {
        case .failedToInitialize: return "Failed to initialize Rust agentsdock-core engine"
        case .invalidJSON: return "Failed to decode JSON from Rust agentsdock-core"
        case .commandFailed(let msg): return msg
        }
    }
}

/// Safe Swift 6 wrapper around the Rust `agentsdock-core` C ABI.
/// All SQLite WAL+FTS5 storage, QUIC+Stateful Zstd transport, Markdown AST parsing,
/// and VT100 terminal emulation execute inside Rust off the main UI thread.
public final class AgentsDockCoreBridge: @unchecked Sendable {
    private let handle: OpaquePointer
    private let lock = NSLock()
    private let decoder = JSONDecoder()

    public init(dbPath: String = ":memory:") throws {
        guard let ptr = dbPath.withCString({ adk_engine_create($0) }) else {
            throw AgentsDockCoreError.failedToInitialize
        }
        self.handle = ptr
    }

    deinit {
        adk_engine_destroy(handle)
    }

    public var revision: UInt64 {
        adk_engine_revision(handle)
    }

    @discardableResult
    public func dispatchRaw(_ payload: [String: Any]) throws -> [String: Any] {
        let data = try JSONSerialization.data(withJSONObject: payload, options: [])
        guard let jsonString = String(data: data, encoding: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        lock.lock()
        let rawPtr = jsonString.withCString { adk_engine_dispatch_json(handle, $0) }
        lock.unlock()
        guard let rawPtr else {
            throw AgentsDockCoreError.invalidJSON
        }
        defer { adk_string_free(rawPtr) }
        let outStr = String(cString: rawPtr)
        guard let outData = outStr.data(using: .utf8),
              let obj = try JSONSerialization.jsonObject(with: outData) as? [String: Any]
        else {
            throw AgentsDockCoreError.invalidJSON
        }
        if let ok = obj["ok"] as? Bool, !ok {
            throw AgentsDockCoreError.commandFailed((obj["error"] as? String) ?? "unknown error")
        }
        return obj
    }

    public func snapshot() throws -> EngineSnapshotModel {
        lock.lock()
        let rawPtr = adk_engine_snapshot_json(handle)
        lock.unlock()
        guard let rawPtr else {
            throw AgentsDockCoreError.invalidJSON
        }
        defer { adk_string_free(rawPtr) }
        let str = String(cString: rawPtr)
        guard let data = str.data(using: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        return try decoder.decode(EngineSnapshotModel.self, from: data)
    }

    public func pollNotifications() -> [[String: Any]] {
        lock.lock()
        let rawPtr = adk_engine_poll_notifications_json(handle)
        lock.unlock()
        guard let rawPtr else { return [] }
        defer { adk_string_free(rawPtr) }
        let str = String(cString: rawPtr)
        guard let data = str.data(using: .utf8),
              let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else { return [] }
        return arr
    }

    // Typed convenience methods
    public func createSession(
        title: String,
        backend: String = "claude",
        folder: String? = "General",
        cwd: String? = nil,
        model: String? = nil,
        effort: String? = nil
    ) throws -> String {
        var cmd: [String: Any] = ["type": "create_session", "title": title, "backend": backend]
        if let folder { cmd["folder"] = folder }
        if let cwd { cmd["cwd"] = cwd }
        if let model { cmd["model"] = model }
        if let effort { cmd["effort"] = effort }
        let res = try dispatchRaw(cmd)
        let data = res["data"] as? [String: Any]
        return (data?["id"] as? String) ?? ""
    }

    public func sendTurn(sessionId: String, prompt: String, mode: String = "start") throws {
        _ = try dispatchRaw([
            "type": "send_turn",
            "session_id": sessionId,
            "prompt": prompt,
            "mode": mode,
        ])
    }

    public func selectSession(_ sessionId: String?, secondaryPane: Bool = false) throws {
        var cmd: [String: Any] = ["type": "select_session", "secondary_pane": secondaryPane]
        if let sessionId { cmd["session_id"] = sessionId }
        _ = try dispatchRaw(cmd)
    }

    public func searchHistory(query: String, sessionId: String? = nil) throws -> [SearchHitModel] {
        var cmd: [String: Any] = ["type": "search_history", "query": query]
        if let sessionId { cmd["session_id"] = sessionId }
        let res = try dispatchRaw(cmd)
        let rawData = try JSONSerialization.data(withJSONObject: res["data"] ?? [])
        return try decoder.decode([SearchHitModel].self, from: rawData)
    }

    public func expandBlob(sha256: String) throws -> String {
        let res = try dispatchRaw(["type": "expand_blob", "sha256": sha256])
        let data = res["data"] as? [String: Any]
        return (data?["text"] as? String) ?? ""
    }

    public func syncNow() throws -> [String: Any] {
        try dispatchRaw(["type": "sync_now"])
    }
}
