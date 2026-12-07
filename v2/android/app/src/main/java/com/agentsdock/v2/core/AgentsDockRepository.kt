package com.agentsdock.v2.core

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Coroutine-backed Repository driving Android Compose UI from the shared Rust `agentsdock-core` engine.
 * All SQLite WAL+FTS5 reads/writes, QUIC sync, and VT100 parsing run on Dispatchers.IO off the Main thread.
 */
class AgentsDockRepository(
    dbPath: String,
    private val tokenStore: TokenStore = InMemoryTokenStore()
) {
    private val scopeJob = SupervisorJob()
    private val scope = CoroutineScope(scopeJob + Dispatchers.IO)
    private val handle: Long
    private val closed = AtomicBoolean(false)
    private val syncing = AtomicBoolean(false)
    private val pendingSync = AtomicBoolean(false)
    private val foreground = AtomicBoolean(true)
    private val quicPushHealthy = AtomicBoolean(false)
    private var consecutiveFailures = 0
    private val snapshotLock = Any()

    private val _snapshot = MutableStateFlow(EngineSnapshotUi())
    val snapshot: StateFlow<EngineSnapshotUi> = _snapshot.asStateFlow()

    private val _searchHits = MutableStateFlow<List<SearchHitUi>>(emptyList())
    val searchHits: StateFlow<List<SearchHitUi>> = _searchHits.asStateFlow()

    private val _expandedBlobs = MutableStateFlow<Map<String, String>>(emptyMap())
    val expandedBlobs: StateFlow<Map<String, String>> = _expandedBlobs.asStateFlow()

    private val _loadingBlobs = MutableStateFlow<Set<String>>(emptySet())
    val loadingBlobs: StateFlow<Set<String>> = _loadingBlobs.asStateFlow()

    private val _blobErrors = MutableStateFlow<Map<String, String>>(emptyMap())
    val blobErrors: StateFlow<Map<String, String>> = _blobErrors.asStateFlow()

    private val _notifications = MutableStateFlow<List<EngineNotificationUi>>(emptyList())
    val notifications: StateFlow<List<EngineNotificationUi>> = _notifications.asStateFlow()

    private val _statusLine = MutableStateFlow<String?>(null)
    val statusLine: StateFlow<String?> = _statusLine.asStateFlow()

    init {
        NativeBridge.ensureLoaded()
        handle = NativeBridge.nativeCreate(dbPath)
        require(handle != 0L) { "Failed to initialize Rust agentsdock-core handle" }
        refreshSync()
        injectStoredKeystoreTokens(_snapshot.value.profiles)
        startNotificationPolling()
        startQuicPushListener()
        startAdaptiveAutoSync()
    }

    fun setForeground(active: Boolean) {
        val was = foreground.getAndSet(active)
        if (active && !was) {
            consecutiveFailures = 0
            syncNow()
        }
    }

    private fun injectStoredKeystoreTokens(profiles: List<ServerProfileUi>) {
        if (closed.get()) return
        for (prof in profiles) {
            val token = tokenStore.readToken(prof.id) ?: continue
            val obj = profileToJson(prof, token)
            NativeBridge.nativeDispatchJson(
                handle,
                JSONObject().put("type", "upsert_profile").put("profile", obj).toString()
            )
        }
    }

    fun readStoredToken(profileId: String): String =
        tokenStore.readToken(profileId) ?: ""

    fun dispatchSync(cmd: JSONObject): JSONObject {
        if (closed.get()) {
            return JSONObject().put("ok", false).put("error", "repository closed")
        }
        val raw = NativeBridge.nativeDispatchJson(handle, cmd.toString())
        val parsed = JSONObject(raw)
        if (!parsed.optBoolean("ok", false)) {
            _statusLine.value = parsed.optCleanString("error", "Command failed")
        }
        refreshSync()
        pollNotificationsInternal()
        return parsed
    }

    fun dispatchAsync(cmd: JSONObject, thenSync: Boolean = false) {
        if (closed.get()) return
        scope.launch {
            if (closed.get()) return@launch
            val res = dispatchSync(cmd)
            if (thenSync && res.optBoolean("ok", false)) {
                syncNowInternal()
            }
        }
    }

    fun refreshSync() {
        if (closed.get()) return
        val json = NativeBridge.nativeSnapshotJson(handle)
        val parsed = SnapshotParser.parse(json)
        synchronized(snapshotLock) {
            val prevProfileId = _snapshot.value.activeProfileId
            if (parsed.revision >= _snapshot.value.revision || prevProfileId != parsed.activeProfileId) {
                _snapshot.value = parsed
                if (prevProfileId != null && prevProfileId != parsed.activeProfileId) {
                    _searchHits.value = emptyList()
                    _expandedBlobs.value = emptyMap()
                    _loadingBlobs.value = emptySet()
                    _blobErrors.value = emptyMap()
                }
            }
        }
    }

    fun syncNow() {
        if (closed.get()) return
        scope.launch { syncNowInternal() }
    }

    private fun syncNowInternal() {
        if (closed.get()) return
        if (!syncing.compareAndSet(false, true)) {
            pendingSync.set(true)
            return
        }
        try {
            do {
                pendingSync.set(false)
                if (closed.get()) break
                val startedProfileId = _snapshot.value.activeProfileId
                val raw = NativeBridge.nativeDispatchJson(handle, JSONObject().put("type", "sync_now").toString())
                val parsed = JSONObject(raw)
                if (_snapshot.value.activeProfileId == startedProfileId) {
                    _statusLine.value = if (parsed.optBoolean("ok", false)) {
                        consecutiveFailures = 0
                        val d = parsed.optJSONObject("data")
                        "Synced via ${d?.optCleanString("transport", "adk2") ?: "adk2"}"
                    } else {
                        consecutiveFailures = (consecutiveFailures + 1).coerceAtMost(5)
                        "Offline / cached (${parsed.optCleanString("error", "unreachable")})"
                    }
                }
                refreshSync()
                pollNotificationsInternal()
            } while (pendingSync.get() && !closed.get())
        } finally {
            syncing.set(false)
        }
    }

    private fun pollNotificationsInternal() {
        if (closed.get()) return
        val raw = NativeBridge.nativePollNotificationsJson(handle)
        val parsed = SnapshotParser.parseNotifications(raw)
        if (parsed.isNotEmpty()) {
            _notifications.value = (_notifications.value + parsed).takeLast(20)
        }
    }

    fun dismissNotification(id: String) {
        _notifications.value = _notifications.value.filterNot { it.id == id }
    }

    private fun startNotificationPolling() {
        scope.launch {
            while (isActive && !closed.get()) {
                delay(5000L)
                if (!closed.get() && foreground.get()) {
                    pollNotificationsInternal()
                }
            }
        }
    }

    private fun startQuicPushListener() {
        scope.launch {
            while (isActive && !closed.get()) {
                val snap = _snapshot.value
                val activeProfile = snap.profiles.firstOrNull { it.id == snap.activeProfileId }
                val effectiveQuicAddr = resolveEffectiveQuicAddr(activeProfile, snap.health)
                if (!foreground.get() || activeProfile == null || effectiveQuicAddr == null) {
                    quicPushHealthy.set(false)
                    delay(2_000L)
                    continue
                }
                val token = tokenStore.readToken(activeProfile.id) ?: activeProfile.accessToken
                val effectiveProfile = if (activeProfile.quicAddr.isNullOrBlank()) {
                    activeProfile.copy(quicAddr = effectiveQuicAddr)
                } else {
                    activeProfile
                }
                val profJson = profileToJson(effectiveProfile, token).toString()
                val activeSid = snap.activeSession?.id ?: ""
                val raw = try {
                    NativeBridge.nativeWaitQuicPushEventJson(profJson, activeSid, 1_200L)
                } catch (_: Throwable) {
                    quicPushHealthy.set(false)
                    delay(3_000L)
                    continue
                }
                val parsed = try {
                    JSONObject(raw)
                } catch (_: Throwable) {
                    quicPushHealthy.set(false)
                    delay(3_000L)
                    continue
                }
                if (parsed.optBoolean("ok", false)) {
                    quicPushHealthy.set(true)
                    if (!parsed.optBoolean("timeout", false) && parsed.optString("kind", "") != "heartbeat") {
                        syncNowInternal()
                    }
                } else {
                    quicPushHealthy.set(false)
                    delay(3_000L)
                }
            }
        }
    }

    private fun startAdaptiveAutoSync() {
        scope.launch {
            while (isActive && !closed.get()) {
                val snap = _snapshot.value
                val baseMs = when {
                    !foreground.get() -> 15_000L
                    quicPushHealthy.get() -> 30_000L
                    snap.activeSession?.running == true -> 1_500L
                    else -> 6_000L
                }
                val delayMs = if (consecutiveFailures > 0) {
                    (3_000L shl (consecutiveFailures - 1).coerceAtMost(3)).coerceAtMost(30_000L)
                } else {
                    baseMs
                }
                delay(delayMs)
                if (!closed.get() && foreground.get() && _snapshot.value.profiles.isNotEmpty()) {
                    syncNowInternal()
                }
            }
        }
    }

    fun selectProfile(profileId: String) {
        if (closed.get()) return
        consecutiveFailures = 0
        scope.launch {
            if (closed.get()) return@launch
            val res = dispatchSync(JSONObject().put("type", "select_profile").put("profile_id", profileId))
            if (res.optBoolean("ok", false)) {
                syncNowInternal()
            }
        }
    }

    fun deleteProfile(profileId: String) {
        if (closed.get()) return
        tokenStore.deleteToken(profileId)
        dispatchAsync(JSONObject().put("type", "delete_profile").put("profile_id", profileId), thenSync = false)
    }

    fun importPairingUrl(raw: String): Boolean {
        val parsed = PairingUrlParser.parse(raw) ?: return false
        val id = "paired-" + parsed.serverUrl.hashCode().toUInt().toString(16)
        val existing = _snapshot.value.profiles.firstOrNull {
            it.serverUrl.trimEnd('/') == parsed.serverUrl.trimEnd('/')
        }
        val profile = ServerProfileUi(
            id = existing?.id ?: id,
            name = parsed.name,
            serverUrl = parsed.serverUrl,
            quicAddr = parsed.quicAddr,
            certFingerprintSha256 = parsed.certFingerprintSha256,
            accessToken = "",
            serverIdentity = existing?.serverIdentity,
            preferredTransport = if (parsed.quicAddr != null) "adk2quic" else "adk2quic",
            bandwidthMode = _snapshot.value.bandwidthMode
        )
        consecutiveFailures = 0
        saveProfile(profile, accessToken = parsed.accessToken, select = true)
        return true
    }

    fun patchSession(
        sessionId: String,
        title: String? = null,
        pinned: Boolean? = null,
        archived: Boolean? = null,
        manualUnread: Boolean? = null,
        folder: String? = null
    ) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "patch_session")
                put("session_id", sessionId)
                if (title != null) put("title", title)
                if (pinned != null) put("pinned", pinned)
                if (archived != null) put("archived", archived)
                if (manualUnread != null) put("manual_unread", manualUnread)
                if (folder != null) put("folder", folder)
            },
            thenSync = true
        )
    }

    fun deleteSession(sessionId: String) {
        dispatchAsync(
            JSONObject().put("type", "delete_session").put("session_id", sessionId),
            thenSync = true
        )
    }

    fun forkSession(sessionId: String, title: String? = null) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "fork_session")
                put("source_session_id", sessionId)
                if (!title.isNullOrBlank()) put("title", title)
            },
            thenSync = true
        )
    }

    fun markRead(sessionId: String) {
        dispatchAsync(
            JSONObject().put("type", "mark_read").put("session_id", sessionId),
            thenSync = true
        )
    }

    fun steerQueuedTurn(sessionId: String, queuedId: String) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "steer_queued_turn")
                put("session_id", sessionId)
                put("queued_id", queuedId)
            },
            thenSync = true
        )
    }

    fun addPin(sessionId: String, eventSeq: Long, label: String) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "add_pin")
                put("session_id", sessionId)
                put("event_seq", eventSeq)
                put("label", label.ifBlank { "Pinned #$eventSeq" })
            },
            thenSync = true
        )
    }

    fun removePin(sessionId: String, pinId: String) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "remove_pin")
                put("session_id", sessionId)
                put("pin_id", pinId)
            },
            thenSync = true
        )
    }

    fun toggleJob(jobId: String, enabled: Boolean) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "toggle_job")
                put("job_id", jobId)
                put("enabled", enabled)
            },
            thenSync = true
        )
    }

    fun createSurface(kind: String, name: String, url: String? = null, folder: String = "General") {
        dispatchAsync(
            JSONObject().apply {
                put("type", "create_surface")
                put("kind", kind)
                put("folder", folder)
                if (name.isNotBlank()) put("name", name.trim())
                if (!url.isNullOrBlank()) put("url", url.trim())
            },
            thenSync = true
        )
    }

    fun saveProfile(profile: ServerProfileUi, accessToken: String?, select: Boolean = false) {
        if (closed.get()) return
        val resolvedToken = if (accessToken != null) {
            tokenStore.saveToken(profile.id, accessToken)
            accessToken
        } else {
            tokenStore.readToken(profile.id) ?: ""
        }
        val profJson = profileToJson(profile, resolvedToken)
        scope.launch {
            if (closed.get()) return@launch
            val upsertRes = dispatchSync(
                JSONObject().put("type", "upsert_profile").put("profile", profJson)
            )
            if (upsertRes.optBoolean("ok", false)) {
                if (select) {
                    dispatchSync(JSONObject().put("type", "select_profile").put("profile_id", profile.id))
                }
                syncNowInternal()
            }
        }
    }

    fun createSession(
        title: String,
        backend: String = "claude",
        folder: String = "General",
        cwd: String = "",
        model: String = "",
        effort: String = "high"
    ) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "create_session")
                put("title", title.ifBlank { "New chat" })
                put("backend", backend)
                put("folder", folder.ifBlank { "General" })
                if (cwd.isNotBlank()) put("cwd", cwd.trim())
                if (model.isNotBlank()) put("model", model.trim())
                if (effort.isNotBlank()) put("effort", effort.trim())
            },
            thenSync = true
        )
    }

    fun selectSession(sessionId: String, previousSessionId: String? = null, draftToPersist: String? = null) {
        if (closed.get()) return
        scope.launch {
            if (closed.get()) return@launch
            if (!previousSessionId.isNullOrBlank() && draftToPersist != null) {
                NativeBridge.nativeDispatchJson(
                    handle,
                    JSONObject().apply {
                        put("type", "set_draft")
                        put("session_id", previousSessionId)
                        put("text", draftToPersist)
                    }.toString()
                )
            }
            val res = dispatchSync(JSONObject().apply {
                put("type", "select_session")
                put("session_id", sessionId)
            })
            if (res.optBoolean("ok", false)) {
                syncNowInternal()
            }
        }
    }

    fun setDraft(sessionId: String, text: String) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "set_draft")
                put("session_id", sessionId)
                put("text", text)
            },
            thenSync = false
        )
    }

    fun sendTurn(sessionId: String, prompt: String, mode: String = "start") {
        if (prompt.isBlank()) return
        dispatchAsync(
            JSONObject().apply {
                put("type", "send_turn")
                put("session_id", sessionId)
                put("prompt", prompt)
                put("mode", mode)
            },
            thenSync = true
        )
    }

    fun reorderQueue(sessionId: String, queuedId: String, newIndex: Int) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "reorder_queue")
                put("session_id", sessionId)
                put("queued_id", queuedId)
                put("new_index", newIndex)
            },
            thenSync = true
        )
    }

    fun deleteQueuedTurn(sessionId: String, queuedId: String) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "delete_queued_turn")
                put("session_id", sessionId)
                put("queued_id", queuedId)
            },
            thenSync = true
        )
    }

    fun stopSession(sessionId: String) {
        dispatchAsync(
            JSONObject().apply {
                put("type", "stop_session")
                put("session_id", sessionId)
            },
            thenSync = true
        )
    }

    fun search(query: String) {
        if (query.isBlank()) {
            _searchHits.value = emptyList()
            return
        }
        if (closed.get()) return
        scope.launch {
            if (closed.get()) return@launch
            val raw = NativeBridge.nativeDispatchJson(
                handle,
                JSONObject().apply {
                    put("type", "search_history")
                    put("query", query)
                }.toString()
            )
            _searchHits.value = SnapshotParser.parseSearchHits(raw)
        }
    }

    fun expandBlob(sha256: String) {
        if (closed.get()) return
        if (_expandedBlobs.value.containsKey(sha256) || _loadingBlobs.value.contains(sha256)) return
        _loadingBlobs.value = _loadingBlobs.value + sha256
        _blobErrors.value = _blobErrors.value - sha256
        scope.launch {
            if (closed.get()) return@launch
            val raw = NativeBridge.nativeDispatchJson(
                handle,
                JSONObject().apply {
                    put("type", "expand_blob")
                    put("sha256", sha256)
                }.toString()
            )
            val parsed = JSONObject(raw)
            _loadingBlobs.value = _loadingBlobs.value - sha256
            if (parsed.optBoolean("ok", false)) {
                val text = parsed.optJSONObject("data")?.optNullableString("text")
                if (text != null) {
                    _expandedBlobs.value = _expandedBlobs.value + (sha256 to text)
                    _blobErrors.value = _blobErrors.value - sha256
                } else {
                    _blobErrors.value = _blobErrors.value + (sha256 to "Empty blob response")
                }
            } else {
                // Never permanently cache offline blob errors so retry succeeds when back online.
                val err = parsed.optCleanString("error", "Unavailable offline")
                _blobErrors.value = _blobErrors.value + (sha256 to err)
            }
        }
    }

    fun feedTerminal(sessionId: String, text: String) {
        dispatchAsync(JSONObject().apply {
            put("type", "terminal_feed")
            put("session_id", sessionId)
            put("data_utf8", text)
        })
    }

    fun resizeTerminal(sessionId: String, cols: Int, rows: Int) {
        dispatchAsync(JSONObject().apply {
            put("type", "terminal_resize")
            put("session_id", sessionId)
            put("cols", cols.coerceIn(20, 400))
            put("rows", rows.coerceIn(6, 160))
        })
    }

    fun selectTerminalSurface(surfaceId: String?) {
        dispatchAsync(buildSelectTerminalSurfaceCommand(surfaceId))
    }

    fun toggleTheme() {
        val next = if (_snapshot.value.theme == "light") "dark" else "light"
        dispatchAsync(JSONObject().apply {
            put("type", "set_theme")
            put("theme", next)
        })
    }

    fun setBandwidthMode(mode: String) {
        dispatchAsync(JSONObject().apply {
            put("type", "set_bandwidth_mode")
            put("mode", mode)
        })
    }

    fun close() {
        if (!closed.compareAndSet(false, true)) return
        // load-bearing: cancel and drain all background IO coroutines BEFORE destroying the JNI handle.
        scopeJob.cancel()
        runBlocking {
            withTimeoutOrNull(1500L) {
                scopeJob.join()
            }
        }
        // Scrub runtime tokens from SQLite on clean teardown; AndroidKeyStore remains canonical store.
        for (prof in _snapshot.value.profiles) {
            if (tokenStore.readToken(prof.id) != null) {
                val scrubbed = profileToJson(prof, "")
                NativeBridge.nativeDispatchJson(
                    handle,
                    JSONObject().put("type", "upsert_profile").put("profile", scrubbed).toString()
                )
            }
        }
        NativeBridge.nativeDestroy(handle)
    }

    private fun profileToJson(prof: ServerProfileUi, accessToken: String): JSONObject =
        JSONObject().apply {
            put("id", prof.id)
            put("name", prof.name)
            put("server_url", prof.serverUrl)
            if (!prof.quicAddr.isNullOrBlank()) put("quic_addr", prof.quicAddr)
            if (!prof.certFingerprintSha256.isNullOrBlank()) put("cert_fingerprint_sha256", prof.certFingerprintSha256)
            put("access_token", accessToken)
            if (!prof.serverIdentity.isNullOrBlank()) put("server_identity", prof.serverIdentity)
            if (!prof.sshHost.isNullOrBlank()) put("ssh_host", prof.sshHost)
            put("hidden", prof.hidden)
            put("preferred_transport", prof.preferredTransport)
            put("bandwidth_mode", prof.bandwidthMode)
        }

    companion object {
        fun buildSelectTerminalSurfaceCommand(surfaceId: String?): JSONObject =
            JSONObject().apply {
                put("type", "select_terminal_surface")
                val clean = surfaceId?.trim()?.takeIf { it.isNotEmpty() }
                if (clean == null) {
                    put("surface_id", JSONObject.NULL)
                } else {
                    put("surface_id", clean)
                }
            }

        fun resolveEffectiveQuicAddr(profile: ServerProfileUi?, health: HealthUi?): String? {
            if (profile == null) return null
            val explicit = profile.quicAddr?.trim()?.takeIf { it.isNotEmpty() }
            if (explicit != null) return explicit
            val quicPort = health?.quicPort?.takeIf { it in 1..65535 } ?: return null
            val rawUrl = profile.serverUrl.trim().takeIf { it.isNotEmpty() } ?: return null
            val host = try {
                java.net.URI(rawUrl).host?.trim()?.takeIf { it.isNotEmpty() }
            } catch (_: Throwable) {
                null
            } ?: return null
            return if (host.contains(':') && !host.startsWith("[")) "[$host]:$quicPort" else "$host:$quicPort"
        }
    }
}
