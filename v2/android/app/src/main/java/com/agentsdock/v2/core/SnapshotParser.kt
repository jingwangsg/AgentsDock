package com.agentsdock.v2.core

import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/**
 * AOSP `org.json.JSONObject.optString(key)` coerces JSON `null` to literal `"null"`.
 * Always guard with `!isNull(key)` via these helpers.
 */
fun JSONObject.optNullableString(key: String): String? {
    if (!has(key) || isNull(key)) return null
    val v = optString(key, "")
    return v.takeIf { it.isNotEmpty() }
}

fun JSONObject.optCleanString(key: String, fallback: String = ""): String {
    if (!has(key) || isNull(key)) return fallback
    return optString(key, fallback)
}

object SnapshotParser {
    fun parse(jsonStr: String): EngineSnapshotUi {
        val root = JSONObject(jsonStr)
        val profiles = parseArray(root.optJSONArray("profiles")) { o ->
            ServerProfileUi(
                id = o.optCleanString("id"),
                name = o.optCleanString("name", "Server"),
                serverUrl = o.optCleanString("server_url"),
                quicAddr = o.optNullableString("quic_addr"),
                certFingerprintSha256 = o.optNullableString("cert_fingerprint_sha256"),
                accessToken = o.optCleanString("access_token"),
                serverIdentity = o.optNullableString("server_identity"),
                sshHost = o.optNullableString("ssh_host"),
                hidden = o.optBoolean("hidden", false),
                preferredTransport = o.optCleanString("preferred_transport", "adk2quic"),
                bandwidthMode = o.optCleanString("bandwidth_mode", "auto")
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
                id = o.optCleanString("id"),
                title = o.optCleanString("title", "New chat"),
                folder = o.optNullableString("folder") ?: "General",
                cwd = o.optNullableString("cwd"),
                backend = o.optCleanString("backend", "claude"),
                model = o.optNullableString("model"),
                effort = o.optNullableString("effort"),
                permissionMode = o.optNullableString("permission_mode"),
                pinned = o.optBoolean("pinned", false),
                archived = archived,
                running = o.optBoolean("running", false),
                needsUserAction = o.optBoolean("needs_user_action", false),
                unread = !archived && (manualUnread || latestAgent > lastRead),
                latestEventSeq = o.optLong("latest_event_seq", 0),
                emergency = emObj?.let {
                    EmergencyAlertUi(
                        id = it.optCleanString("id"),
                        status = it.optCleanString("status"),
                        message = it.optCleanString("message")
                    )
                },
                goalObjective = goalObj?.takeIf { it.optCleanString("status") == "active" }
                    ?.optNullableString("objective")
            )
        }
        val folderOrder = parseStringArray(root.optJSONArray("folder_order"))

        val tlObj = root.optJSONObject("timeline")
        val rows = parseArrayIndexed(tlObj?.optJSONArray("rows")) { index, o ->
            val kind = o.optCleanString("kind")
            val seq = if (o.has("seq") && !o.isNull("seq")) o.optLong("seq", 0) else o.optLong("first_seq", 0)
            val eventId = o.optCleanString("event_id").ifEmpty { o.optCleanString("eventId") }
            val subId = o.optCleanString("subagent_id")
            val toolName = o.optCleanString("tool_name")
            val blobObj = o.optJSONObject("output_blob")
            TimelineRowUi(
                id = "$kind-$seq-$eventId-$subId-$toolName-$index",
                kind = kind,
                seq = seq,
                eventId = eventId,
                text = o.optCleanString("text"),
                summary = o.optCleanString("summary"),
                body = o.optCleanString("body"),
                toolName = toolName,
                inputPreview = o.optCleanString("input_preview"),
                outputPreview = o.optCleanString("output_preview"),
                outputBlob = blobObj?.let {
                    BlobRefUi(
                        sha256 = it.optCleanString("sha256"),
                        byteSize = it.optLong("byte_size", 0),
                        headPreview = it.optCleanString("head_preview"),
                        tailPreview = it.optCleanString("tail_preview")
                    )
                },
                status = o.optCleanString("status"),
                direction = o.optCleanString("direction"),
                peerTitle = o.optCleanString("peer_title"),
                preview = o.optCleanString("preview"),
                level = o.optCleanString("level"),
                message = o.optCleanString("message"),
                subagentId = subId,
                stepCount = o.optInt("step_count", 0),
                latestText = o.optCleanString("latest_text")
            )
        }

        val renderedMarkdown = parseMarkdownMap(root.optJSONObject("rendered_markdown_by_seq"))

        val queued = parseArray(root.optJSONArray("queued_turns")) { o ->
            QueuedTurnUi(
                id = o.optNullableString("queued_id") ?: o.optCleanString("id"),
                sessionId = o.optCleanString("session_id"),
                prompt = o.optCleanString("prompt"),
                position = o.optLong("position", 0),
                mode = o.optCleanString("mode", "queue")
            )
        }
        val pins = parseArray(root.optJSONArray("pins")) { o ->
            PinnedItemUi(
                id = o.optCleanString("id"),
                sessionId = o.optNullableString("sessionId") ?: o.optCleanString("session_id"),
                eventSeq = o.optLong("event_seq", 0),
                label = o.optNullableString("label") ?: o.optCleanString("title"),
                createdAt = o.optNullableString("createdAt") ?: o.optCleanString("created_at")
            )
        }
        val jobs = parseArray(root.optJSONArray("jobs")) { o ->
            JobUi(
                id = o.optCleanString("id"),
                title = o.optCleanString("title"),
                cron = o.optCleanString("cron_expression"),
                nextRun = o.optCleanString("next_run_at_iso"),
                enabled = o.optBoolean("enabled", true)
            )
        }
        val surfaces = parseArray(root.optJSONArray("surfaces")) { o ->
            SurfaceUi(
                id = o.optCleanString("id"),
                kind = o.optCleanString("kind", "terminal"),
                name = o.optNullableString("name"),
                folder = o.optCleanString("folder", "General"),
                cwd = o.optNullableString("cwd"),
                url = o.optNullableString("url")
            )
        }
        val groupChats = parseArray(root.optJSONArray("group_chats")) { o ->
            GroupChatUi(
                id = o.optCleanString("id"),
                title = o.optCleanString("title"),
                latestSeq = o.optLong("latest_seq", 0)
            )
        }
        val files = parseArray(root.optJSONArray("files")) { o ->
            AgentFileUi(
                id = o.optCleanString("id"),
                sessionId = o.optCleanString("session_id"),
                filename = o.optNullableString("filename") ?: o.optCleanString("name"),
                size = o.optLong("size", 0),
                contentType = o.optNullableString("content_type") ?: o.optCleanString("mime_type"),
                path = o.optNullableString("path")
            )
        }
        val canvases = parseArray(root.optJSONArray("canvases")) { o ->
            val name = o.optCleanString("name")
            val path = o.optCleanString("path")
            CanvasSummaryUi(
                id = o.optNullableString("id") ?: path.ifEmpty { name },
                name = name,
                path = path,
                title = o.optNullableString("title"),
                revision = o.optLong("revision", 0),
                size = o.optLong("size", 0),
                updatedAt = o.optCleanString("updated_at"),
                compiledBlobSha256 = o.optNullableString("compiled_blob_sha256"),
                sourceBlobSha256 = o.optNullableString("source_blob_sha256")
            )
        }
        val sideChats = parseArray(root.optJSONArray("side_chats")) { o ->
            SideChatThreadUi(
                id = o.optCleanString("id"),
                parentSessionId = o.optCleanString("parent_session_id"),
                question = o.optCleanString("question"),
                answer = o.optNullableString("answer"),
                status = o.optCleanString("status")
            )
        }
        val teamMail = parseArray(root.optJSONArray("team_mail")) { o ->
            TeamMailMessageUi(
                id = o.optCleanString("id"),
                teamId = o.optCleanString("team_id"),
                threadId = o.optCleanString("thread_id"),
                sender = o.optCleanString("sender"),
                recipient = o.optCleanString("recipient"),
                subject = o.optCleanString("subject"),
                body = o.optCleanString("body"),
                read = o.optBoolean("read", false)
            )
        }
        val securePeers = parseArray(root.optJSONArray("secure_peers")) { o ->
            SecurePeerUi(
                peerId = o.optCleanString("peer_id"),
                name = o.optCleanString("name"),
                publicKeyHex = o.optCleanString("public_key_hex"),
                status = o.optCleanString("status"),
                endpoint = o.optNullableString("endpoint")
            )
        }
        val termObj = root.optJSONObject("terminal")
        val terminal = termObj?.let { t ->
            val rCount = t.optInt("rows", 24).coerceAtLeast(1)
            val lines = MutableList(rCount) { "" }
            val diffs = parseArray(t.optJSONArray("changed_rows")) { row ->
                val idx = row.optInt("row", -1)
                val txt = row.optCleanString("text")
                if (idx in 0 until rCount) lines[idx] = txt
                TerminalRowDiffUi(row = idx, text = txt, attrs = row.optCleanString("attrs"))
            }
            TerminalSnapshotUi(
                sessionId = t.optCleanString("session_id"),
                cols = t.optInt("cols", 80),
                rows = rCount,
                cursorRow = t.optInt("cursor_row", 0),
                cursorCol = t.optInt("cursor_col", 0),
                cursorVisible = t.optBoolean("cursor_visible", true),
                generation = t.optLong("generation", 0),
                fullRefresh = t.optBoolean("full_refresh", true),
                changedRows = diffs,
                lines = lines
            )
        }
        val mObj = root.optJSONObject("metrics")
        val metrics = NetworkMetricsUi(
            transport = mObj?.optCleanString("transport", "adk2quic") ?: "adk2quic",
            bandwidthMode = mObj?.optCleanString("bandwidth_mode", "auto") ?: "auto",
            rttMs = mObj?.optInt("rtt_ms", 0) ?: 0,
            bytesRawIn = mObj?.optLong("bytes_raw_in", 0) ?: 0,
            bytesWireIn = mObj?.optLong("bytes_wire_in", 0) ?: 0
        )
        val hObj = root.optJSONObject("health")
        val health = hObj?.let { h ->
            HealthUi(
                ok = h.optBoolean("ok", false),
                serverIdentity = h.optNullableString("server_identity"),
                serverName = h.optNullableString("server_name"),
                serverInstanceId = h.optNullableString("server_instance_id"),
                serverVersion = h.optNullableString("server_version"),
                defaultBackend = h.optNullableString("default_backend"),
                defaultCwd = h.optNullableString("default_cwd"),
                quicPort = if (h.has("quic_port") && !h.isNull("quic_port")) h.optInt("quic_port") else null
            )
        }
        val catObj = root.optJSONObject("runtime_catalog")
        val runtimeCatalog = RuntimeCatalogUi(
            backends = parseArray(catObj?.optJSONArray("backends")) { b ->
                RuntimeBackendCatalogUi(
                    backend = b.optCleanString("backend"),
                    label = b.optCleanString("label"),
                    available = b.optBoolean("available", true),
                    defaultModel = b.optCleanString("default_model"),
                    defaultEffort = b.optCleanString("default_effort", "high"),
                    models = parseArray(b.optJSONArray("models")) { m ->
                        RuntimeOptionItemUi(
                            value = m.optCleanString("value"),
                            label = m.optCleanString("label"),
                            description = m.optNullableString("description")
                        )
                    },
                    efforts = parseArray(b.optJSONArray("efforts")) { e ->
                        RuntimeOptionItemUi(
                            value = e.optCleanString("value"),
                            label = e.optCleanString("label"),
                            description = e.optNullableString("description")
                        )
                    }
                )
            }
        )

        return EngineSnapshotUi(
            revision = root.optLong("revision", 0),
            theme = root.optCleanString("theme", "dark"),
            bandwidthMode = root.optCleanString("bandwidth_mode", "auto"),
            connectionState = root.optCleanString("connection_state", "cached"),
            activeProfileId = root.optNullableString("active_profile_id"),
            activeSessionId = root.optNullableString("active_session_id"),
            secondarySessionId = root.optNullableString("secondary_session_id"),
            profiles = profiles,
            sessions = sessions,
            folderOrder = folderOrder,
            timelineRows = rows,
            renderedMarkdownBySeq = renderedMarkdown,
            queuedTurns = queued,
            pins = pins,
            jobs = jobs,
            surfaces = surfaces,
            groupChats = groupChats,
            files = files,
            canvases = canvases,
            sideChats = sideChats,
            teamMail = teamMail,
            securePeers = securePeers,
            outboxCount = root.optInt("outbox_count", 0),
            draft = root.optCleanString("draft"),
            terminal = terminal,
            metrics = metrics,
            health = health,
            runtimeCatalog = runtimeCatalog,
            lastError = root.optNullableString("last_error")
        )
    }

    fun searchHitKey(index: Int, hit: SearchHitUi): String =
        "${hit.sessionId}:${hit.eventSeq}:${hit.eventId}:$index"

    fun parseSearchHits(resultJson: String): List<SearchHitUi> {
        val obj = JSONObject(resultJson)
        val data = obj.optJSONArray("data") ?: return emptyList()
        return parseArray(data) { o ->
            SearchHitUi(
                sessionId = o.optCleanString("session_id"),
                sessionTitle = o.optCleanString("session_title"),
                eventSeq = o.optLong("event_seq", 0),
                snippet = o.optCleanString("snippet"),
                eventId = o.optCleanString("event_id").ifEmpty { o.optCleanString("eventId") }
            )
        }
    }

    fun parseNotifications(jsonStr: String): List<EngineNotificationUi> {
        val arr = try {
            JSONArray(jsonStr)
        } catch (_: Throwable) {
            return emptyList()
        }
        return parseArray(arr) { o ->
            val kind = o.optCleanString("kind", "info")
            val sid = o.optNullableString("session_id")
            val title = when (kind) {
                "emergency" -> "Emergency · ${o.optNullableString("title") ?: sid ?: "Chat"}"
                "turn_finished" -> "Turn finished · ${o.optNullableString("title") ?: sid ?: "Chat"}"
                "server_identity_mismatch" -> "Server identity mismatch"
                "outbox_dead_letter" -> "Action rejected (${o.optCleanString("action")})"
                else -> kind
            }
            val msg = when (kind) {
                "turn_finished" -> "Completed turn #${o.optLong("seq", 0)}"
                "server_identity_mismatch" ->
                    "Expected ${o.optCleanString("expected")}, got ${o.optCleanString("actual")}"
                else -> o.optNullableString("message") ?: o.optCleanString("error")
            }
            EngineNotificationUi(
                id = UUID.randomUUID().toString(),
                kind = kind,
                title = title,
                message = msg,
                sessionId = sid
            )
        }
    }

    private fun parseMarkdownMap(obj: JSONObject?): Map<Long, List<CachedMarkdownBlockUi>> {
        if (obj == null) return emptyMap()
        val out = LinkedHashMap<Long, List<CachedMarkdownBlockUi>>()
        val keys = obj.keys()
        while (keys.hasNext()) {
            val key = keys.next()
            val seq = key.toLongOrNull() ?: continue
            val arr = obj.optJSONArray(key) ?: continue
            val list = ArrayList<CachedMarkdownBlockUi>(arr.length())
            for (i in 0 until arr.length()) {
                val item = arr.optJSONObject(i) ?: continue
                val blk = item.optJSONObject("block") ?: continue
                list.add(
                    CachedMarkdownBlockUi(
                        blockIndex = i,
                        blockHash = item.optCleanString("block_hash"),
                        block = parseRenderBlock(blk)
                    )
                )
            }
            out[seq] = list
        }
        return out
    }

    private fun parseRenderBlock(o: JSONObject): RenderBlockUi {
        val rowsArr = o.optJSONArray("rows")
        val tableRows = if (rowsArr != null) {
            (0 until rowsArr.length()).mapNotNull { r ->
                rowsArr.optJSONArray(r)?.let { parseStringArray(it) }
            }
        } else emptyList()

        val itemsArr = o.optJSONArray("items")
        val listItems = if (itemsArr != null) {
            (0 until itemsArr.length()).mapNotNull { idx ->
                itemsArr.optJSONArray(idx)?.let { parseInlines(it) }
            }
        } else emptyList()

        return RenderBlockUi(
            kind = o.optCleanString("kind"),
            level = o.optInt("level", 1),
            inlines = parseInlines(o.optJSONArray("inlines")),
            language = o.optCleanString("language"),
            code = o.optCleanString("code"),
            headers = parseStringArray(o.optJSONArray("headers")),
            rows = tableRows,
            ordered = o.optBoolean("ordered", false),
            items = listItems,
            text = o.optCleanString("text"),
            latex = o.optCleanString("latex")
        )
    }

    private fun parseInlines(arr: JSONArray?): List<RenderInlineUi> =
        parseArray(arr) { i ->
            RenderInlineUi(
                kind = i.optCleanString("kind", "text"),
                text = i.optCleanString("text"),
                code = i.optCleanString("code"),
                label = i.optCleanString("label"),
                url = i.optCleanString("url"),
                prefix = i.optCleanString("prefix"),
                target = i.optCleanString("target"),
                latex = i.optCleanString("latex")
            )
        }

    private fun parseStringArray(arr: JSONArray?): List<String> {
        if (arr == null) return emptyList()
        val out = ArrayList<String>(arr.length())
        for (i in 0 until arr.length()) {
            if (!arr.isNull(i)) {
                out.add(arr.optString(i, ""))
            }
        }
        return out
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

    private inline fun <T> parseArrayIndexed(arr: JSONArray?, mapper: (Int, JSONObject) -> T): List<T> {
        if (arr == null) return emptyList()
        val out = ArrayList<T>(arr.length())
        for (i in 0 until arr.length()) {
            val item = arr.optJSONObject(i) ?: continue
            out.add(mapper(i, item))
        }
        return out
    }
}
