package com.agentsdock.v2.core

import org.json.JSONArray
import org.json.JSONObject

data class ServerProfileUi(
    val id: String,
    val name: String,
    val serverUrl: String,
    val quicAddr: String?,
    val accessToken: String,
    val bandwidthMode: String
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
    val level: String,
    val subagentId: String,
    val stepCount: Int
)

data class QueuedTurnUi(
    val id: String,
    val prompt: String,
    val position: Long,
    val mode: String
)

data class PinnedItemUi(
    val id: String,
    val sessionId: String,
    val eventSeq: Long,
    val label: String
)

data class JobUi(
    val id: String,
    val title: String,
    val cron: String,
    val nextRun: String
)

data class TerminalSnapshotUi(
    val cols: Int,
    val rows: Int,
    val cursorRow: Int,
    val cursorCol: Int,
    val lines: List<String>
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
    val snippet: String
)

data class EngineSnapshotUi(
    val revision: Long = 0,
    val theme: String = "dark",
    val bandwidthMode: String = "auto",
    val connectionState: String = "cached",
    val activeProfileId: String? = null,
    val activeSessionId: String? = null,
    val profiles: List<ServerProfileUi> = emptyList(),
    val sessions: List<SessionUi> = emptyList(),
    val timelineRows: List<TimelineRowUi> = emptyList(),
    val queuedTurns: List<QueuedTurnUi> = emptyList(),
    val pins: List<PinnedItemUi> = emptyList(),
    val jobs: List<JobUi> = emptyList(),
    val outboxCount: Int = 0,
    val draft: String = "",
    val terminal: TerminalSnapshotUi? = null,
    val metrics: NetworkMetricsUi = NetworkMetricsUi("adk2quic", "auto", 0, 0, 0)
) {
    val activeSession: SessionUi?
        get() = sessions.firstOrNull { it.id == activeSessionId }

    val activeProfile: ServerProfileUi?
        get() = profiles.firstOrNull { it.id == activeProfileId } ?: profiles.firstOrNull()
}

object SnapshotParser {
    fun parse(jsonStr: String): EngineSnapshotUi {
        val root = JSONObject(jsonStr)
        val profiles = parseArray(root.optJSONArray("profiles")) { o ->
            ServerProfileUi(
                id = o.optString("id"),
                name = o.optString("name"),
                serverUrl = o.optString("server_url"),
                quicAddr = o.optString("quic_addr").ifEmpty { null },
                accessToken = o.optString("access_token"),
                bandwidthMode = o.optString("bandwidth_mode", "auto")
            )
        }
        val sessions = parseArray(root.optJSONArray("sessions")) { o ->
            val emObj = o.optJSONObject("emergency_alert")
            val goalObj = o.optJSONObject("goal")
            val latestAgent = o.optLong("latest_agent_event_seq", 0)
            val lastRead = o.optLong("last_read_agent_event_seq", 0)
            val archived = o.optBoolean("archived", false)
            val manualUnread = o.optBoolean("manual_unread", false)
            SessionUi(
                id = o.optString("id"),
                title = o.optString("title", "New chat"),
                folder = o.optString("folder", "General").ifEmpty { "General" },
                cwd = o.optString("cwd").ifEmpty { null },
                backend = o.optString("backend", "claude"),
                model = o.optString("model").ifEmpty { null },
                effort = o.optString("effort").ifEmpty { null },
                permissionMode = o.optString("permission_mode").ifEmpty { null },
                pinned = o.optBoolean("pinned", false),
                archived = archived,
                running = o.optBoolean("running", false),
                unread = !archived && (manualUnread || latestAgent > lastRead),
                latestEventSeq = o.optLong("latest_event_seq", 0),
                emergency = emObj?.let {
                    EmergencyAlertUi(
                        id = it.optString("id"),
                        status = it.optString("status"),
                        message = it.optString("message")
                    )
                },
                goalObjective = goalObj?.takeIf { it.optString("status") == "active" }?.optString("objective")
            )
        }
        val tlObj = root.optJSONObject("timeline")
        val rows = parseArray(tlObj?.optJSONArray("rows")) { o ->
            val kind = o.optString("kind")
            val seq = o.optLong("seq", 0)
            val subId = o.optString("subagent_id")
            val blobObj = o.optJSONObject("output_blob")
            TimelineRowUi(
                id = "$kind-$seq-$subId-${o.optString("tool_name")}",
                kind = kind,
                seq = seq,
                text = o.optString("text"),
                summary = o.optString("summary"),
                body = o.optString("body"),
                toolName = o.optString("tool_name"),
                inputPreview = o.optString("input_preview"),
                outputPreview = o.optString("output_preview"),
                outputBlob = blobObj?.let {
                    BlobRefUi(
                        sha256 = it.optString("sha256"),
                        byteSize = it.optLong("byte_size", 0),
                        headPreview = it.optString("head_preview"),
                        tailPreview = it.optString("tail_preview")
                    )
                },
                status = o.optString("status"),
                direction = o.optString("direction"),
                peerTitle = o.optString("peer_title"),
                level = o.optString("level"),
                subagentId = subId,
                stepCount = o.optInt("step_count", 0)
            )
        }
        val queued = parseArray(root.optJSONArray("queued_turns")) { o ->
            QueuedTurnUi(
                id = o.optString("id"),
                prompt = o.optString("prompt"),
                position = o.optLong("position", 0),
                mode = o.optString("mode", "queue")
            )
        }
        val pins = parseArray(root.optJSONArray("pins")) { o ->
            PinnedItemUi(
                id = o.optString("id"),
                sessionId = o.optString("session_id"),
                eventSeq = o.optLong("event_seq", 0),
                label = o.optString("label")
            )
        }
        val jobs = parseArray(root.optJSONArray("jobs")) { o ->
            JobUi(
                id = o.optString("id"),
                title = o.optString("title"),
                cron = o.optString("cron_expression"),
                nextRun = o.optString("next_run_at_iso")
            )
        }
        val termObj = root.optJSONObject("terminal")
        val terminal = termObj?.let { t ->
            val rCount = t.optInt("rows", 24).coerceAtLeast(1)
            val lines = MutableList(rCount) { "" }
            val changed = t.optJSONArray("changed_rows")
            if (changed != null) {
                for (i in 0 until changed.length()) {
                    val row = changed.getJSONObject(i)
                    val idx = row.optInt("row", -1)
                    if (idx in 0 until rCount) {
                        lines[idx] = row.optString("text")
                    }
                }
            }
            TerminalSnapshotUi(
                cols = t.optInt("cols", 80),
                rows = rCount,
                cursorRow = t.optInt("cursor_row", 0),
                cursorCol = t.optInt("cursor_col", 0),
                lines = lines
            )
        }
        val mObj = root.optJSONObject("metrics")
        val metrics = NetworkMetricsUi(
            transport = mObj?.optString("transport", "adk2quic") ?: "adk2quic",
            bandwidthMode = mObj?.optString("bandwidth_mode", "auto") ?: "auto",
            rttMs = mObj?.optInt("rtt_ms", 0) ?: 0,
            bytesRawIn = mObj?.optLong("bytes_raw_in", 0) ?: 0,
            bytesWireIn = mObj?.optLong("bytes_wire_in", 0) ?: 0
        )

        return EngineSnapshotUi(
            revision = root.optLong("revision", 0),
            theme = root.optString("theme", "dark"),
            bandwidthMode = root.optString("bandwidth_mode", "auto"),
            connectionState = root.optString("connection_state", "cached"),
            activeProfileId = root.optString("active_profile_id").ifEmpty { null },
            activeSessionId = root.optString("active_session_id").ifEmpty { null },
            profiles = profiles,
            sessions = sessions,
            timelineRows = rows,
            queuedTurns = queued,
            pins = pins,
            jobs = jobs,
            outboxCount = root.optInt("outbox_count", 0),
            draft = root.optString("draft"),
            terminal = terminal,
            metrics = metrics
        )
    }

    fun parseSearchHits(resultJson: String): List<SearchHitUi> {
        val obj = JSONObject(resultJson)
        val data = obj.optJSONArray("data") ?: return emptyList()
        return parseArray(data) { o ->
            SearchHitUi(
                sessionId = o.optString("session_id"),
                sessionTitle = o.optString("session_title"),
                eventSeq = o.optLong("event_seq", 0),
                snippet = o.optString("snippet")
            )
        }
    }

    private inline fun <T> parseArray(arr: JSONArray?, mapper: (JSONObject) -> T): List<T> {
        if (arr == null) return emptyList()
        val out = ArrayList<T>(arr.length())
        for (i in 0 until arr.length()) {
            val item = arr.optJSONObject(i) ?: continue
            out.add(mapper(item))
        }
        return out
    }
}
