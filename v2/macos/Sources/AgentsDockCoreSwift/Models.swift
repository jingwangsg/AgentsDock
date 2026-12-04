import Foundation

public struct ServerProfileModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var name: String
    public var server_url: String
    public var quic_addr: String?
    public var cert_fingerprint_sha256: String?
    public var access_token: String
    public var server_identity: String?
    public var ssh_host: String?
    public var hidden: Bool
    public var preferred_transport: String
    public var bandwidth_mode: String

    public init(
        id: String,
        name: String,
        server_url: String,
        quic_addr: String? = nil,
        cert_fingerprint_sha256: String? = nil,
        access_token: String = "",
        server_identity: String? = nil,
        ssh_host: String? = nil,
        hidden: Bool = false,
        preferred_transport: String = "adk2quic",
        bandwidth_mode: String = "auto"
    ) {
        self.id = id
        self.name = name
        self.server_url = server_url
        self.quic_addr = quic_addr
        self.cert_fingerprint_sha256 = cert_fingerprint_sha256
        self.access_token = access_token
        self.server_identity = server_identity
        self.ssh_host = ssh_host
        self.hidden = hidden
        self.preferred_transport = preferred_transport
        self.bandwidth_mode = bandwidth_mode
    }
}

public struct EmergencyAlertModel: Codable, Equatable, Sendable {
    public var id: String
    public var status: String
    public var severity: String
    public var message: String
    public var raised_at: String
    public var acknowledged_at: String?
}

public struct GoalStateModel: Codable, Equatable, Sendable {
    public var backend: String
    public var objective: String
    public var status: String
    public var token_budget: UInt64?
    public var tokens_used: UInt64
    public var time_budget_seconds: UInt64?
    public var time_used_seconds: UInt64
    public var iterations: UInt32
}

public struct SessionModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var title: String
    public var folder: String?
    public var cwd: String?
    public var backend: String
    public var model: String?
    public var effort: String?
    public var permission_mode: String?
    public var pinned: Bool
    public var archived: Bool
    public var running: Bool
    public var needs_user_action: Bool
    public var latest_event_seq: Int64
    public var latest_agent_event_seq: Int64
    public var last_read_agent_event_seq: Int64
    public var manual_unread: Bool
    public var updated_at: String?
    public var emergency_alert: EmergencyAlertModel?
    public var goal: GoalStateModel?

    public var isUnread: Bool {
        !archived && (manual_unread || latest_agent_event_seq > last_read_agent_event_seq)
    }
}

public struct BlobRefModel: Codable, Equatable, Sendable {
    public var sha256: String
    public var byte_size: UInt64
    public var head_preview: String
    public var tail_preview: String
    public var mime_type: String?
}

public struct TimelineRowModel: Codable, Identifiable, Equatable, Sendable {
    public var kind: String
    public var seq: Int64?
    public var placement_seq: Int64?
    public var ts: String?
    public var run_id: String?
    public var text: String?
    public var summary: String?
    public var body: String?
    public var backend: String?
    public var partial: Bool?
    public var collapsed_by_default: Bool?
    public var tool_name: String?
    public var input_preview: String?
    public var output_preview: String?
    public var output_blob: BlobRefModel?
    public var status: String?
    public var direction: String?
    public var peer_title: String?
    public var preview: String?
    public var level: String?
    public var message: String?
    public var subagent_id: String?
    public var step_count: Int?
    public var latest_text: String?
    public var chat_refs: [String]?
    public var team_refs: [String]?

    public var id: String {
        "\(kind)-\(seq ?? 0)-\(subagent_id ?? "")-\(tool_name ?? "")"
    }
}

public struct SemanticTimelineModel: Codable, Equatable, Sendable {
    public var rows: [TimelineRowModel]
    public var latest_seq: Int64
    public var active_run_id: String?
}

public struct RenderInlineModel: Codable, Equatable, Sendable {
    public var kind: String
    public var text: String?
    public var code: String?
    public var label: String?
    public var url: String?
    public var prefix: String?
    public var target: String?
    public var latex: String?
}

public struct RenderBlockModel: Codable, Equatable, Sendable {
    public var kind: String
    public var level: Int?
    public var inlines: [RenderInlineModel]?
    public var language: String?
    public var code: String?
    public var line_count: Int?
    public var headers: [String]?
    public var rows: [[String]]?
    public var ordered: Bool?
    public var items: [[RenderInlineModel]]?
    public var text: String?
    public var latex: String?
}

public struct CachedMarkdownBlockModel: Codable, Identifiable, Equatable, Sendable {
    public var block_hash: String
    public var block: RenderBlockModel
    public var id: String { block_hash }
}

public struct QueuedTurnModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var session_id: String
    public var prompt: String
    public var position: Int64
    public var mode: String
    public var created_at: String
}

public struct PinnedItemModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var session_id: String
    public var event_seq: Int64
    public var label: String
    public var created_at: String
}

public struct JobModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var session_id: String
    public var title: String
    public var prompt: String
    public var cron_expression: String?
    public var enabled: Bool
    public var context_mode: String
    public var next_run_at_iso: String?
}

public struct SurfaceModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var kind: String
    public var name: String?
    public var folder: String
    public var cwd: String?
    public var url: String?
}

public struct GroupChatModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var title: String
    public var latest_seq: Int64
}

public struct SideChatThreadModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var parent_session_id: String
    public var question: String
    public var answer: String?
    public var status: String
}

public struct TeamMailMessageModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var team_id: String
    public var thread_id: String
    public var sender: String
    public var recipient: String
    public var subject: String
    public var body: String
    public var read: Bool
}

public struct SecurePeerModel: Codable, Identifiable, Equatable, Sendable {
    public var peer_id: String
    public var name: String
    public var public_key_hex: String
    public var status: String
    public var endpoint: String?
    public var id: String { peer_id }
}

public struct TerminalRowDiffModel: Codable, Equatable, Sendable {
    public var row: UInt16
    public var text: String
    public var attrs: String
}

public struct TerminalScreenSnapshotModel: Codable, Equatable, Sendable {
    public var session_id: String
    public var cols: UInt16
    public var rows: UInt16
    public var cursor_row: UInt16
    public var cursor_col: UInt16
    public var cursor_visible: Bool
    public var generation: UInt64
    public var full_refresh: Bool
    public var changed_rows: [TerminalRowDiffModel]
}

public struct NetworkMetricsModel: Codable, Equatable, Sendable {
    public var transport: String
    public var bandwidth_mode: String
    public var rtt_ms: UInt32
    public var estimated_bps: UInt64
    public var bytes_raw_in: UInt64
    public var bytes_wire_in: UInt64
    public var bytes_raw_out: UInt64
    public var bytes_wire_out: UInt64
    public var frames_coalesced: UInt64
    public var reconnect_count: UInt64
}

public struct EngineSnapshotModel: Codable, Equatable, Sendable {
    public var revision: UInt64
    public var theme: String
    public var bandwidth_mode: String
    public var connection_state: String
    public var active_profile_id: String?
    public var active_session_id: String?
    public var secondary_session_id: String?
    public var profiles: [ServerProfileModel]
    public var sessions: [SessionModel]
    public var folder_order: [String]
    public var timeline: SemanticTimelineModel
    public var rendered_markdown_by_seq: [String: [CachedMarkdownBlockModel]]
    public var queued_turns: [QueuedTurnModel]
    public var pins: [PinnedItemModel]
    public var jobs: [JobModel]
    public var surfaces: [SurfaceModel]
    public var group_chats: [GroupChatModel]
    public var side_chats: [SideChatThreadModel]
    public var team_mail: [TeamMailMessageModel]
    public var secure_peers: [SecurePeerModel]
    public var outbox_count: Int
    public var draft: String
    public var terminal: TerminalScreenSnapshotModel?
    public var metrics: NetworkMetricsModel
}

public struct SearchHitModel: Codable, Identifiable, Equatable, Sendable {
    public var session_id: String
    public var session_title: String
    public var event_seq: Int64
    public var event_type: String
    public var snippet: String
    public var id: String { "\(session_id)-\(event_seq)" }
}

public struct EngineCommandResultModel: Codable, Sendable {
    public var ok: Bool
    public var error: String?
    public var revision: UInt64
}
