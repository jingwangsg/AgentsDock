import CAgentsDockCore
import Foundation

public enum AgentsDockCoreError: Error, LocalizedError {
    case failedToInitialize
    case failedToInitializeFleet
    case invalidJSON
    case commandFailed(String)

    public var errorDescription: String? {
        switch self {
        case .failedToInitialize: return "Failed to initialize Rust agentsdock-core engine"
        case .failedToInitializeFleet: return "Failed to initialize Rust fleet aggregator"
        case .invalidJSON: return "Failed to decode JSON from Rust agentsdock-core"
        case .commandFailed(let msg): return msg
        }
    }
}

/// Safe Swift 6 wrapper around the Rust `agentsdock-core` C ABI.
/// Rust `AgentsDockEngine` is internally thread-safe (`Send + Sync`); FFI calls never hold
/// a Swift `NSLock` across blocking network I/O (`sync_now`, `quicSyncDelta`, remote git/terminal).
public final class AgentsDockCoreBridge: @unchecked Sendable {
    private let handle: OpaquePointer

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
        let rawPtr = jsonString.withCString { adk_engine_dispatch_json(handle, $0) }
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

    public func dispatchResult(_ payload: [String: Any]) -> Result<[String: Any], Error> {
        Result { try dispatchRaw(payload) }
    }

    public func snapshot() throws -> EngineSnapshotModel {
        let rawPtr = adk_engine_snapshot_json(handle)
        guard let rawPtr else {
            throw AgentsDockCoreError.invalidJSON
        }
        defer { adk_string_free(rawPtr) }
        let str = String(cString: rawPtr)
        guard let data = str.data(using: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        return try JSONDecoder().decode(EngineSnapshotModel.self, from: data)
    }

    public func pollNotifications() -> [[String: Any]] {
        let rawPtr = adk_engine_poll_notifications_json(handle)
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
        if let sessionId {
            cmd["session_id"] = sessionId
        } else {
            cmd["session_id"] = NSNull()
        }
        _ = try dispatchRaw(cmd)
    }

    public func searchHistory(query: String, sessionId: String? = nil) throws -> [SearchHitModel] {
        var cmd: [String: Any] = ["type": "search_history", "query": query]
        if let sessionId { cmd["session_id"] = sessionId }
        let res = try dispatchRaw(cmd)
        let rawData = try JSONSerialization.data(withJSONObject: res["data"] ?? [])
        return try JSONDecoder().decode([SearchHitModel].self, from: rawData)
    }

    public func expandBlob(sha256: String) throws -> String {
        let res = try dispatchRaw(["type": "expand_blob", "sha256": sha256])
        let data = res["data"] as? [String: Any]
        return (data?["text"] as? String) ?? ""
    }

    public func syncNow() throws -> [String: Any] {
        try dispatchRaw(["type": "sync_now"])
    }

    // MARK: - Direct ADK2 QUIC Delta Sync C-ABI

    public static func quicSyncDeltaJSON(
        profileJSON: String,
        clientLsn: UInt64 = 0,
        cursorsJSON: String = "[]"
    ) throws -> [String: Any] {
        let rawPtr: UnsafeMutablePointer<CChar>? = profileJSON.withCString { profPtr in
            cursorsJSON.withCString { cursPtr in
                adk_quic_sync_delta_json(profPtr, clientLsn, cursPtr)
            }
        }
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
        return obj
    }

    public static func quicSyncDelta(
        profile: ServerProfileModel,
        clientLsn: UInt64 = 0,
        cursors: [(String, Int64)] = []
    ) throws -> [String: Any] {
        let profData = try JSONEncoder().encode(profile)
        guard let profJSON = String(data: profData, encoding: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        let cursorPayload: [[Any]] = cursors.map { [$0.0, $0.1] }
        let cursData = try JSONSerialization.data(withJSONObject: cursorPayload, options: [])
        guard let cursJSON = String(data: cursData, encoding: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        return try quicSyncDeltaJSON(profileJSON: profJSON, clientLsn: clientLsn, cursorsJSON: cursJSON)
    }
}

/// Safe Swift 6 wrapper around the Rust `FleetAggregator` C ABI (`adk_fleet_*`).
public final class AgentsDockFleetBridge: @unchecked Sendable {
    private let handle: OpaquePointer

    public init() throws {
        guard let ptr = adk_fleet_create() else {
            throw AgentsDockCoreError.failedToInitializeFleet
        }
        self.handle = ptr
    }

    deinit {
        adk_fleet_destroy(handle)
    }

    public func ingestJSON(serverId: String, sessionsJSON: String) throws -> [String: Any] {
        let rawPtr: UnsafeMutablePointer<CChar>? = serverId.withCString { srvPtr in
            sessionsJSON.withCString { sessPtr in
                adk_fleet_ingest_json(handle, srvPtr, sessPtr)
            }
        }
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
        if let err = obj["error"] as? String {
            throw AgentsDockCoreError.commandFailed(err)
        }
        return obj
    }

    public func ingest(serverId: String, sessions: [SessionModel]) throws -> [String: Any] {
        let data = try JSONEncoder().encode(sessions)
        guard let json = String(data: data, encoding: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        return try ingestJSON(serverId: serverId, sessionsJSON: json)
    }

    public func queryJSON(filterJSON: String) throws -> [String: Any] {
        let rawPtr = filterJSON.withCString { adk_fleet_query_json(handle, $0) }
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
        if let err = obj["error"] as? String {
            throw AgentsDockCoreError.commandFailed(err)
        }
        return obj
    }

    public func query(filter: String = "all", limit: Int = 200) throws -> [String: Any] {
        let data = try JSONSerialization.data(
            withJSONObject: ["filter": filter, "limit": limit],
            options: []
        )
        guard let json = String(data: data, encoding: .utf8) else {
            throw AgentsDockCoreError.invalidJSON
        }
        return try queryJSON(filterJSON: json)
    }

    @discardableResult
    public func removeSession(serverId: String, sessionId: String) -> Bool {
        serverId.withCString { srvPtr in
            sessionId.withCString { sidPtr in
                adk_fleet_remove_session(handle, srvPtr, sidPtr)
            }
        }
    }
}
