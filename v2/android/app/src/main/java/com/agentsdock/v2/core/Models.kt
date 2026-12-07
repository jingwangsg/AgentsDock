package com.agentsdock.v2.core

data class ServerProfileUi(
    val id: String,
    val name: String,
    val serverUrl: String,
    val quicAddr: String?,
    val certFingerprintSha256: String? = null,
    val accessToken: String = "",
    val serverIdentity: String? = null,
    val sshHost: String? = null,
    val hidden: Boolean = false,
    val preferredTransport: String = "adk2quic",
    val bandwidthMode: String = "auto"
)

data class EmergencyAlertUi(
    val id: String,
    val status: String,
    val message: String
)

data class SessionUi(
    val id: String,
    val title: String,
    val folder: String,
    val cwd: String?,
    val backend: String,
    val model: String?,
    val effort: String?,
    val permissionMode: String?,
    val pinned: Boolean,
    val archived: Boolean,
    val running: Boolean,
    val needsUserAction: Boolean = false,
    val unread: Boolean,
    val latestEventSeq: Long,
    val emergency: EmergencyAlertUi?,
    val goalObjective: String?
)

data class BlobRefUi(
    val sha256: String,
    val byteSize: Long,
    val headPreview: String,
    val tailPreview: String
)

data class TimelineRowUi(
    val id: String,
    val kind: String,
    val seq: Long,
    val eventId: String = "",
    val text: String,
    val summary: String,
    val body: String,
    val toolName: String,
    val inputPreview: String,
    val outputPreview: String,
    val outputBlob: BlobRefUi?,
    val status: String,
    val direction: String,
    val peerTitle: String,
    val preview: String = "",
    val level: String,
    val message: String = "",
    val subagentId: String,
    val stepCount: Int,
    val latestText: String = ""
)

data class RenderInlineUi(
    val kind: String,
    val text: String = "",
    val code: String = "",
    val label: String = "",
    val url: String = "",
    val prefix: String = "",
    val target: String = "",
    val latex: String = ""
)

data class RenderBlockUi(
    val kind: String,
    val level: Int = 1,
    val inlines: List<RenderInlineUi> = emptyList(),
    val language: String = "",
    val code: String = "",
    val headers: List<String> = emptyList(),
    val rows: List<List<String>> = emptyList(),
    val ordered: Boolean = false,
    val items: List<List<RenderInlineUi>> = emptyList(),
    val text: String = "",
    val latex: String = ""
)

data class CachedMarkdownBlockUi(
    val blockIndex: Int,
    val blockHash: String,
    val block: RenderBlockUi
) {
    val id: String get() = "$blockIndex-$blockHash"
}

data class QueuedTurnUi(
    val id: String,
    val sessionId: String = "",
    val prompt: String,
    val position: Long,
    val mode: String
)

data class PinnedItemUi(
    val id: String,
    val sessionId: String,
    val eventSeq: Long,
    val label: String,
    val createdAt: String = ""
)

data class JobUi(
    val id: String,
    val title: String,
    val cron: String,
    val nextRun: String,
    val enabled: Boolean = true
)

data class SurfaceUi(
    val id: String,
    val kind: String,
    val name: String?,
    val folder: String,
    val cwd: String?,
    val url: String?
)

data class GroupChatUi(
    val id: String,
    val title: String,
    val latestSeq: Long
)

data class AgentFileUi(
    val id: String,
    val sessionId: String,
    val filename: String,
    val size: Long,
    val contentType: String,
    val path: String? = null
)

data class CanvasSummaryUi(
    val id: String,
    val name: String,
    val path: String,
    val title: String?,
    val revision: Long,
    val size: Long,
    val updatedAt: String,
    val compiledBlobSha256: String? = null,
    val sourceBlobSha256: String? = null
) {
    val displayTitle: String
        get() = title?.takeIf { it.isNotBlank() }
            ?: name.takeIf { it.isNotBlank() }
            ?: path.ifBlank { "Canvas" }
}

data class SideChatThreadUi(
    val id: String,
    val parentSessionId: String,
    val question: String,
    val answer: String?,
    val status: String
)

data class TeamMailMessageUi(
    val id: String,
    val teamId: String,
    val threadId: String,
    val sender: String,
    val recipient: String,
    val subject: String,
    val body: String,
    val read: Boolean
)

data class SecurePeerUi(
    val peerId: String,
    val name: String,
    val publicKeyHex: String,
    val status: String,
    val endpoint: String?
)

data class HealthUi(
    val ok: Boolean,
    val serverIdentity: String?,
    val serverName: String?,
    val serverInstanceId: String?,
    val serverVersion: String?,
    val defaultBackend: String?,
    val defaultCwd: String?,
    val quicPort: Int?
)

data class RuntimeOptionItemUi(
    val value: String,
    val label: String,
    val description: String? = null
)

data class RuntimeBackendCatalogUi(
    val backend: String,
    val label: String,
    val available: Boolean,
    val defaultModel: String,
    val defaultEffort: String,
    val models: List<RuntimeOptionItemUi>,
    val efforts: List<RuntimeOptionItemUi>
)

data class RuntimeCatalogUi(
    val backends: List<RuntimeBackendCatalogUi> = emptyList()
) {
    fun forBackend(backend: String): RuntimeBackendCatalogUi? =
        backends.firstOrNull { it.backend.equals(backend, ignoreCase = true) }
}

data class TerminalRowDiffUi(
    val row: Int,
    val text: String,
    val attrs: String = ""
)

data class TerminalSnapshotUi(
    val sessionId: String = "",
    val cols: Int,
    val rows: Int,
    val cursorRow: Int,
    val cursorCol: Int,
    val cursorVisible: Boolean = true,
    val generation: Long = 0,
    val fullRefresh: Boolean = true,
    val changedRows: List<TerminalRowDiffUi> = emptyList(),
    val lines: List<String> = emptyList()
)

data class NetworkMetricsUi(
    val transport: String,
    val bandwidthMode: String,
    val rttMs: Int,
    val bytesRawIn: Long,
    val bytesWireIn: Long
)

data class SearchHitUi(
    val sessionId: String,
    val sessionTitle: String,
    val eventSeq: Long,
    val snippet: String,
    val eventId: String = ""
)

data class EngineNotificationUi(
    val id: String,
    val kind: String,
    val title: String,
    val message: String,
    val sessionId: String? = null
)

data class EngineSnapshotUi(
    val revision: Long = 0,
    val theme: String = "dark",
    val bandwidthMode: String = "auto",
    val connectionState: String = "cached",
    val activeProfileId: String? = null,
    val activeSessionId: String? = null,
    val secondarySessionId: String? = null,
    val profiles: List<ServerProfileUi> = emptyList(),
    val sessions: List<SessionUi> = emptyList(),
    val folderOrder: List<String> = emptyList(),
    val timelineRows: List<TimelineRowUi> = emptyList(),
    val renderedMarkdownBySeq: Map<Long, List<CachedMarkdownBlockUi>> = emptyMap(),
    val queuedTurns: List<QueuedTurnUi> = emptyList(),
    val pins: List<PinnedItemUi> = emptyList(),
    val jobs: List<JobUi> = emptyList(),
    val surfaces: List<SurfaceUi> = emptyList(),
    val groupChats: List<GroupChatUi> = emptyList(),
    val files: List<AgentFileUi> = emptyList(),
    val canvases: List<CanvasSummaryUi> = emptyList(),
    val sideChats: List<SideChatThreadUi> = emptyList(),
    val teamMail: List<TeamMailMessageUi> = emptyList(),
    val securePeers: List<SecurePeerUi> = emptyList(),
    val outboxCount: Int = 0,
    val draft: String = "",
    val terminal: TerminalSnapshotUi? = null,
    val metrics: NetworkMetricsUi = NetworkMetricsUi("adk2quic", "auto", 0, 0, 0),
    val health: HealthUi? = null,
    val runtimeCatalog: RuntimeCatalogUi = RuntimeCatalogUi(),
    val lastError: String? = null
) {
    val activeSession: SessionUi?
        get() = sessions.firstOrNull { it.id == activeSessionId }

    val activeProfile: ServerProfileUi?
        get() = profiles.firstOrNull { it.id == activeProfileId } ?: profiles.firstOrNull()
}
