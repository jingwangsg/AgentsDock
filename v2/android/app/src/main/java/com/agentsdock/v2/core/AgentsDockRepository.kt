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
                        val d = parsed.optJSONObject("data")
                        "Synced via ${d?.optCleanString("transport", "adk2") ?: "adk2"}"
                    } else {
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
                if (!closed.get()) {
                    pollNotificationsInternal()
                }
            }
        }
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
}
