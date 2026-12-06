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
    public var first_seq: Int64?
    public var last_seq: Int64?
    public var step_count: Int?
    public var latest_text: String?
    public var peer_session_id: String?
    public var handoff_id: String?
    public var file_ids: [String]?
    public var editable: Bool?
    public var chat_refs: [String]?
    public var team_refs: [String]?

    public var id: String {
        "\(kind)-\(seq ?? first_seq ?? 0)-\(subagent_id ?? "")-\(tool_name ?? "")"
    }
}

public struct SemanticTimelineModel: Codable, Equatable, Sendable {
    public var rows: [TimelineRowModel]
    public var latest_seq: Int64
    public var active_run_id: String?

    public init(rows: [TimelineRowModel] = [], latest_seq: Int64 = 0, active_run_id: String? = nil) {
        self.rows = rows
        self.latest_seq = latest_seq
        self.active_run_id = active_run_id
    }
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
    public var block_index: Int
    public var block_hash: String
    public var block: RenderBlockModel
    public var id: String { "\(block_index)-\(block_hash)" }

    enum CodingKeys: String, CodingKey {
        case block_index
        case block_hash
        case block
    }

    public init(block_index: Int = 0, block_hash: String, block: RenderBlockModel) {
        self.block_index = block_index
        self.block_hash = block_hash
        self.block = block
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.block_index = try c.decodeIfPresent(Int.self, forKey: .block_index) ?? 0
        self.block_hash = try c.decode(String.self, forKey: .block_hash)
        self.block = try c.decode(RenderBlockModel.self, forKey: .block)
    }
}

public struct QueuedTurnModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var session_id: String
    public var prompt: String
    public var position: Int64
    public var mode: String
    public var created_at: String

    enum CodingKeys: String, CodingKey {
        case queued_id, id, session_id, prompt, position, mode, created_at
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decodeIfPresent(String.self, forKey: .queued_id)
            ?? (try c.decodeIfPresent(String.self, forKey: .id)) ?? ""
        session_id = try c.decodeIfPresent(String.self, forKey: .session_id) ?? ""
        prompt = try c.decodeIfPresent(String.self, forKey: .prompt) ?? ""
        position = try c.decodeIfPresent(Int64.self, forKey: .position) ?? 0
        mode = try c.decodeIfPresent(String.self, forKey: .mode) ?? "queue"
        created_at = try c.decodeIfPresent(String.self, forKey: .created_at) ?? ""
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .queued_id)
        try c.encode(session_id, forKey: .session_id)
        try c.encode(prompt, forKey: .prompt)
        try c.encode(position, forKey: .position)
        try c.encode(mode, forKey: .mode)
        try c.encode(created_at, forKey: .created_at)
    }
}

public struct PinnedItemModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var session_id: String
    public var event_seq: Int64
    public var label: String
    public var created_at: String

    enum CodingKeys: String, CodingKey {
        case id, sessionId, session_id, event_seq, label, title, createdAt, created_at
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decodeIfPresent(String.self, forKey: .id) ?? ""
        session_id = try c.decodeIfPresent(String.self, forKey: .sessionId)
            ?? (try c.decodeIfPresent(String.self, forKey: .session_id)) ?? ""
        event_seq = try c.decodeIfPresent(Int64.self, forKey: .event_seq) ?? 0
        label = try c.decodeIfPresent(String.self, forKey: .label)
            ?? (try c.decodeIfPresent(String.self, forKey: .title)) ?? ""
        if let str = try? c.decodeIfPresent(String.self, forKey: .createdAt) {
            created_at = str
        } else if let ms = try? c.decodeIfPresent(Int64.self, forKey: .createdAt) {
            created_at = String(ms)
        } else if let str = try? c.decodeIfPresent(String.self, forKey: .created_at) {
            created_at = str
        } else if let ms = try? c.decodeIfPresent(Int64.self, forKey: .created_at) {
            created_at = String(ms)
        } else {
            created_at = ""
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(session_id, forKey: .sessionId)
        try c.encode(event_seq, forKey: .event_seq)
        try c.encode(label, forKey: .label)
        try c.encode(created_at, forKey: .createdAt)
    }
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

public struct AgentFileModel: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var session_id: String
    public var filename: String
    public var size: UInt64
    public var content_type: String
    public var sha256: String?
    public var thumbnail_blob_sha256: String?
    public var created_at: String
    public var path: String?
    public var source_path: String?
    public var kind: String?
    public var title: String?
    public var text: String?
    public var source: String?
    public var event_id: String?
    public var seq: Int64?
    public var event_seq: Int64?

    enum CodingKeys: String, CodingKey {
        case id, session_id, filename, name, size, content_type, mime_type
        case sha256, thumbnail_blob_sha256, created_at, path, source_path
        case kind, title, text, source, event_id, seq, event_seq
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decodeIfPresent(String.self, forKey: .id) ?? ""
        session_id = try c.decodeIfPresent(String.self, forKey: .session_id) ?? ""
        filename = try c.decodeIfPresent(String.self, forKey: .filename)
            ?? (try c.decodeIfPresent(String.self, forKey: .name)) ?? ""
        size = try c.decodeIfPresent(UInt64.self, forKey: .size) ?? 0
        content_type = try c.decodeIfPresent(String.self, forKey: .content_type)
            ?? (try c.decodeIfPresent(String.self, forKey: .mime_type)) ?? ""
        sha256 = try c.decodeIfPresent(String.self, forKey: .sha256)
        thumbnail_blob_sha256 = try c.decodeIfPresent(String.self, forKey: .thumbnail_blob_sha256)
        created_at = try c.decodeIfPresent(String.self, forKey: .created_at) ?? ""
        path = try c.decodeIfPresent(String.self, forKey: .path)
        source_path = try c.decodeIfPresent(String.self, forKey: .source_path)
        kind = try c.decodeIfPresent(String.self, forKey: .kind)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        text = try c.decodeIfPresent(String.self, forKey: .text)
        source = try c.decodeIfPresent(String.self, forKey: .source)
        event_id = try c.decodeIfPresent(String.self, forKey: .event_id)
        seq = try c.decodeIfPresent(Int64.self, forKey: .seq)
        event_seq = try c.decodeIfPresent(Int64.self, forKey: .event_seq)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(session_id, forKey: .session_id)
        try c.encode(filename, forKey: .filename)
        try c.encode(size, forKey: .size)
        try c.encode(content_type, forKey: .content_type)
        try c.encodeIfPresent(sha256, forKey: .sha256)
        try c.encodeIfPresent(thumbnail_blob_sha256, forKey: .thumbnail_blob_sha256)
        try c.encode(created_at, forKey: .created_at)
        try c.encodeIfPresent(path, forKey: .path)
        try c.encodeIfPresent(source_path, forKey: .source_path)
        try c.encodeIfPresent(kind, forKey: .kind)
        try c.encodeIfPresent(title, forKey: .title)
        try c.encodeIfPresent(text, forKey: .text)
        try c.encodeIfPresent(source, forKey: .source)
        try c.encodeIfPresent(event_id, forKey: .event_id)
        try c.encodeIfPresent(seq, forKey: .seq)
        try c.encodeIfPresent(event_seq, forKey: .event_seq)
    }
}

public struct CanvasSummaryModel: Codable, Identifiable, Equatable, Sendable {
    public var name: String
    public var path: String
    public var revision: UInt64
    public var size: UInt64
    public var updated_at: String
    public var canvas_id: String?
    public var session_id: String?
    public var title: String?
    public var compiled_blob_sha256: String?
    public var source_blob_sha256: String?

    public var id: String {
        if let cid = canvas_id, !cid.isEmpty { return cid }
        return path.isEmpty ? name : path
    }

    public var displayTitle: String {
        if let t = title, !t.isEmpty { return t }
        return name.isEmpty ? path : name
    }

    enum CodingKeys: String, CodingKey {
        case name, path, revision, size, updated_at
        case canvas_id = "id"
        case session_id, title, compiled_blob_sha256, source_blob_sha256
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
        path = try c.decodeIfPresent(String.self, forKey: .path) ?? ""
        revision = try c.decodeIfPresent(UInt64.self, forKey: .revision) ?? 0
        size = try c.decodeIfPresent(UInt64.self, forKey: .size) ?? 0
        updated_at = try c.decodeIfPresent(String.self, forKey: .updated_at) ?? ""
        canvas_id = try c.decodeIfPresent(String.self, forKey: .canvas_id)
        session_id = try c.decodeIfPresent(String.self, forKey: .session_id)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        compiled_blob_sha256 = try c.decodeIfPresent(String.self, forKey: .compiled_blob_sha256)
        source_blob_sha256 = try c.decodeIfPresent(String.self, forKey: .source_blob_sha256)
    }
}

public struct HealthModel: Codable, Equatable, Sendable {
    public var ok: Bool
    public var server_identity: String?
    public var server_name: String?
    public var server_instance_id: String?
    public var server_version: String?
    public var api_contract_version: UInt32?
    public var global_lsn: UInt64?
    public var quic_port: UInt16?
    public var active: [String]?
    public var active_count: Int?
    public var active_sessions: [String]?
    public var default_backend: String?
    public var default_cwd: String?
    public var auth_required: Bool?
    public var managed_updates: Bool?
    public var websocket_runtime: Bool?

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        server_identity = try c.decodeIfPresent(String.self, forKey: .server_identity)
        server_name = try c.decodeIfPresent(String.self, forKey: .server_name)
        server_instance_id = try c.decodeIfPresent(String.self, forKey: .server_instance_id)
        server_version = try c.decodeIfPresent(String.self, forKey: .server_version)
        api_contract_version = try c.decodeIfPresent(UInt32.self, forKey: .api_contract_version)
        global_lsn = try c.decodeIfPresent(UInt64.self, forKey: .global_lsn)
        quic_port = try c.decodeIfPresent(UInt16.self, forKey: .quic_port)
        active = try c.decodeIfPresent([String].self, forKey: .active)
        active_count = try c.decodeIfPresent(Int.self, forKey: .active_count)
        active_sessions = try c.decodeIfPresent([String].self, forKey: .active_sessions)
        default_backend = try c.decodeIfPresent(String.self, forKey: .default_backend)
        default_cwd = try c.decodeIfPresent(String.self, forKey: .default_cwd)
        auth_required = try c.decodeIfPresent(Bool.self, forKey: .auth_required)
        managed_updates = try c.decodeIfPresent(Bool.self, forKey: .managed_updates)
        websocket_runtime = try c.decodeIfPresent(Bool.self, forKey: .websocket_runtime)
    }
}

public struct RuntimeOptionItemModel: Codable, Equatable, Sendable {
    public var value: String
    public var label: String
    public var description: String?
}

public struct RuntimeBackendCatalogModel: Codable, Equatable, Sendable {
    public var backend: String
    public var label: String
    public var available: Bool
    public var default_model: String
    public var default_effort: String
    public var models: [RuntimeOptionItemModel]
    public var efforts: [RuntimeOptionItemModel]
    public var permission_modes: [RuntimeOptionItemModel]
}

public struct RuntimeCatalogModel: Codable, Equatable, Sendable {
    public var backends: [RuntimeBackendCatalogModel]

    public init(backends: [RuntimeBackendCatalogModel] = []) {
        self.backends = backends
    }

    public func catalog(for backend: String) -> RuntimeBackendCatalogModel? {
        backends.first { $0.backend.lowercased() == backend.lowercased() }
    }
}

public struct TerminalRowDiffModel: Codable, Equatable, Sendable {
    public var row: UInt16
    public var text: String
    public var attrs: String

    public init(row: UInt16, text: String, attrs: String = "") {
        self.row = row
        self.text = text
        self.attrs = attrs
    }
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

    public init(
        session_id: String,
        cols: UInt16,
        rows: UInt16,
        cursor_row: UInt16,
        cursor_col: UInt16,
        cursor_visible: Bool,
        generation: UInt64,
        full_refresh: Bool,
        changed_rows: [TerminalRowDiffModel]
    ) {
        self.session_id = session_id
        self.cols = cols
        self.rows = rows
        self.cursor_row = cursor_row
        self.cursor_col = cursor_col
        self.cursor_visible = cursor_visible
        self.generation = generation
        self.full_refresh = full_refresh
        self.changed_rows = changed_rows
    }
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

    public static let empty = NetworkMetricsModel(
        transport: "adk2quic",
        bandwidth_mode: "auto",
        rtt_ms: 0,
        estimated_bps: 0,
        bytes_raw_in: 0,
        bytes_wire_in: 0,
        bytes_raw_out: 0,
        bytes_wire_out: 0,
        frames_coalesced: 0,
        reconnect_count: 0
    )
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
    public var secondary_timeline: SemanticTimelineModel
    public var secondary_rendered_markdown_by_seq: [String: [CachedMarkdownBlockModel]]
    public var queued_turns: [QueuedTurnModel]
    public var pins: [PinnedItemModel]
    public var jobs: [JobModel]
    public var surfaces: [SurfaceModel]
    public var group_chats: [GroupChatModel]
    public var files: [AgentFileModel]
    public var canvases: [CanvasSummaryModel]
    public var side_chats: [SideChatThreadModel]
    public var team_mail: [TeamMailMessageModel]
    public var secure_peers: [SecurePeerModel]
    public var outbox_count: Int
    public var draft: String
    public var terminal: TerminalScreenSnapshotModel?
    public var metrics: NetworkMetricsModel
    public var health: HealthModel?
    public var runtime_catalog: RuntimeCatalogModel
    public var last_error: String?

    public static let empty = EngineSnapshotModel(
        revision: 0,
        theme: "dark",
        bandwidth_mode: "auto",
        connection_state: "offline",
        active_profile_id: nil,
        active_session_id: nil,
        secondary_session_id: nil,
        profiles: [],
        sessions: [],
        folder_order: [],
        timeline: SemanticTimelineModel(),
        rendered_markdown_by_seq: [:],
        secondary_timeline: SemanticTimelineModel(),
        secondary_rendered_markdown_by_seq: [:],
        queued_turns: [],
        pins: [],
        jobs: [],
        surfaces: [],
        group_chats: [],
        files: [],
        canvases: [],
        side_chats: [],
        team_mail: [],
        secure_peers: [],
        outbox_count: 0,
        draft: "",
        terminal: nil,
        metrics: .empty,
        health: nil,
        runtime_catalog: RuntimeCatalogModel(),
        last_error: nil
    )

    public init(
        revision: UInt64,
        theme: String,
        bandwidth_mode: String,
        connection_state: String,
        active_profile_id: String?,
        active_session_id: String?,
        secondary_session_id: String?,
        profiles: [ServerProfileModel],
        sessions: [SessionModel],
        folder_order: [String],
        timeline: SemanticTimelineModel,
        rendered_markdown_by_seq: [String: [CachedMarkdownBlockModel]],
        secondary_timeline: SemanticTimelineModel,
        secondary_rendered_markdown_by_seq: [String: [CachedMarkdownBlockModel]],
        queued_turns: [QueuedTurnModel],
        pins: [PinnedItemModel],
        jobs: [JobModel],
        surfaces: [SurfaceModel],
        group_chats: [GroupChatModel],
        files: [AgentFileModel],
        canvases: [CanvasSummaryModel],
        side_chats: [SideChatThreadModel],
        team_mail: [TeamMailMessageModel],
        secure_peers: [SecurePeerModel],
        outbox_count: Int,
        draft: String,
        terminal: TerminalScreenSnapshotModel?,
        metrics: NetworkMetricsModel,
        health: HealthModel?,
        runtime_catalog: RuntimeCatalogModel,
        last_error: String?
    ) {
        self.revision = revision
        self.theme = theme
        self.bandwidth_mode = bandwidth_mode
        self.connection_state = connection_state
        self.active_profile_id = active_profile_id
        self.active_session_id = active_session_id
        self.secondary_session_id = secondary_session_id
        self.profiles = profiles
        self.sessions = sessions
        self.folder_order = folder_order
        self.timeline = timeline
        self.rendered_markdown_by_seq = rendered_markdown_by_seq
        self.secondary_timeline = secondary_timeline
        self.secondary_rendered_markdown_by_seq = secondary_rendered_markdown_by_seq
        self.queued_turns = queued_turns
        self.pins = pins
        self.jobs = jobs
        self.surfaces = surfaces
        self.group_chats = group_chats
        self.files = files
        self.canvases = canvases
        self.side_chats = side_chats
        self.team_mail = team_mail
        self.secure_peers = secure_peers
        self.outbox_count = outbox_count
        self.draft = draft
        self.terminal = terminal
        self.metrics = metrics
        self.health = health
        self.runtime_catalog = runtime_catalog
        self.last_error = last_error
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        revision = try c.decodeIfPresent(UInt64.self, forKey: .revision) ?? 0
        theme = try c.decodeIfPresent(String.self, forKey: .theme) ?? "dark"
        bandwidth_mode = try c.decodeIfPresent(String.self, forKey: .bandwidth_mode) ?? "auto"
        connection_state = try c.decodeIfPresent(String.self, forKey: .connection_state) ?? "cached"
        active_profile_id = try c.decodeIfPresent(String.self, forKey: .active_profile_id)
        active_session_id = try c.decodeIfPresent(String.self, forKey: .active_session_id)
        secondary_session_id = try c.decodeIfPresent(String.self, forKey: .secondary_session_id)
        profiles = try c.decodeIfPresent([ServerProfileModel].self, forKey: .profiles) ?? []
        sessions = try c.decodeIfPresent([SessionModel].self, forKey: .sessions) ?? []
        folder_order = try c.decodeIfPresent([String].self, forKey: .folder_order) ?? []
        timeline = try c.decodeIfPresent(SemanticTimelineModel.self, forKey: .timeline) ?? SemanticTimelineModel()
        let rawPrimaryMd = try c.decodeIfPresent([String: [CachedMarkdownBlockModel]].self, forKey: .rendered_markdown_by_seq) ?? [:]
        rendered_markdown_by_seq = Self.indexedMarkdownMap(rawPrimaryMd)
        secondary_timeline = try c.decodeIfPresent(SemanticTimelineModel.self, forKey: .secondary_timeline) ?? SemanticTimelineModel()
        let rawSecondaryMd = try c.decodeIfPresent([String: [CachedMarkdownBlockModel]].self, forKey: .secondary_rendered_markdown_by_seq) ?? [:]
        secondary_rendered_markdown_by_seq = Self.indexedMarkdownMap(rawSecondaryMd)
        queued_turns = try c.decodeIfPresent([QueuedTurnModel].self, forKey: .queued_turns) ?? []
        pins = try c.decodeIfPresent([PinnedItemModel].self, forKey: .pins) ?? []
        jobs = try c.decodeIfPresent([JobModel].self, forKey: .jobs) ?? []
        surfaces = try c.decodeIfPresent([SurfaceModel].self, forKey: .surfaces) ?? []
        group_chats = try c.decodeIfPresent([GroupChatModel].self, forKey: .group_chats) ?? []
        files = try c.decodeIfPresent([AgentFileModel].self, forKey: .files) ?? []
        canvases = try c.decodeIfPresent([CanvasSummaryModel].self, forKey: .canvases) ?? []
        side_chats = try c.decodeIfPresent([SideChatThreadModel].self, forKey: .side_chats) ?? []
        team_mail = try c.decodeIfPresent([TeamMailMessageModel].self, forKey: .team_mail) ?? []
        secure_peers = try c.decodeIfPresent([SecurePeerModel].self, forKey: .secure_peers) ?? []
        outbox_count = try c.decodeIfPresent(Int.self, forKey: .outbox_count) ?? 0
        draft = try c.decodeIfPresent(String.self, forKey: .draft) ?? ""
        terminal = try c.decodeIfPresent(TerminalScreenSnapshotModel.self, forKey: .terminal)
        metrics = try c.decodeIfPresent(NetworkMetricsModel.self, forKey: .metrics) ?? .empty
        health = try c.decodeIfPresent(HealthModel.self, forKey: .health)
        runtime_catalog = try c.decodeIfPresent(RuntimeCatalogModel.self, forKey: .runtime_catalog) ?? RuntimeCatalogModel()
        last_error = try c.decodeIfPresent(String.self, forKey: .last_error)
    }

    private static func indexedMarkdownMap(
        _ raw: [String: [CachedMarkdownBlockModel]]
    ) -> [String: [CachedMarkdownBlockModel]] {
        var out: [String: [CachedMarkdownBlockModel]] = [:]
        out.reserveCapacity(raw.count)
        for (seqKey, blocks) in raw {
            out[seqKey] = blocks.enumerated().map { idx, item in
                CachedMarkdownBlockModel(block_index: idx, block_hash: item.block_hash, block: item.block)
            }
        }
        return out
    }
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
