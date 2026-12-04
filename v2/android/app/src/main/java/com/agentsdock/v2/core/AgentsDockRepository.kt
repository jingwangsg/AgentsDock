package com.agentsdock.v2.core

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import org.json.JSONObject

/**
 * Coroutine-backed Repository driving Android Compose UI from the shared Rust `agentsdock-core` engine.
 * All SQLite WAL+FTS5 reads/writes, QUIC sync, and VT100 parsing run on Dispatchers.IO off the Main thread.
 */
class AgentsDockRepository(dbPath: String) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val handle: Long
    private val _snapshot = MutableStateFlow(EngineSnapshotUi())
    val snapshot: StateFlow<EngineSnapshotUi> = _snapshot.asStateFlow()

    private val _searchHits = MutableStateFlow<List<SearchHitUi>>(emptyList())
    val searchHits: StateFlow<List<SearchHitUi>> = _searchHits.asStateFlow()

    private val _expandedBlobs = MutableStateFlow<Map<String, String>>(emptyMap())
    val expandedBlobs: StateFlow<Map<String, String>> = _expandedBlobs.asStateFlow()

    private val _statusLine = MutableStateFlow<String?>(null)
    val statusLine: StateFlow<String?> = _statusLine.asStateFlow()

    init {
        NativeBridge.ensureLoaded()
        handle = NativeBridge.nativeCreate(dbPath)
        require(handle != 0L) { "Failed to initialize Rust agentsdock-core handle" }
        refreshSync()

        // Configure default profile to point at the Rust Hub v2 (10.0.2.2:7851 on Android emulator, or LAN/Tailscale IP)
        val cur = _snapshot.value
        if (cur.profiles.size == 1 && cur.profiles[0].serverUrl == "http://127.0.0.1:7850") {
            val profile = JSONObject().apply {
                put("id", "default")
                put("name", "Rust Hub v2 (7851)")
                put("server_url", "http://10.0.2.2:7851")
                put("quic_addr", "10.0.2.2:7852")
                put("access_token", "")
                put("hidden", false)
                put("preferred_transport", "adk2quic")
                put("bandwidth_mode", "auto")
            }
            dispatchSync(JSONObject().apply {
                put("type", "upsert_profile")
                put("profile", profile)
            })
        }
    }

    fun dispatchSync(cmd: JSONObject): JSONObject {
        val raw = NativeBridge.nativeDispatchJson(handle, cmd.toString())
        val parsed = JSONObject(raw)
        if (!parsed.optBoolean("ok", false)) {
            _statusLine.value = parsed.optString("error", "Command failed")
        }
        refreshSync()
        return parsed
    }

    fun dispatchAsync(cmd: JSONObject, thenSync: Boolean = false) {
        scope.launch {
            dispatchSync(cmd)
            if (thenSync) syncNowInternal()
        }
    }

    fun refreshSync() {
        val json = NativeBridge.nativeSnapshotJson(handle)
        _snapshot.value = SnapshotParser.parse(json)
    }

    fun syncNow() {
        scope.launch { syncNowInternal() }
    }

    private fun syncNowInternal() {
        val raw = NativeBridge.nativeDispatchJson(handle, JSONObject().put("type", "sync_now").toString())
        val parsed = JSONObject(raw)
        _statusLine.value = if (parsed.optBoolean("ok", false)) {
            val d = parsed.optJSONObject("data")
            "Synced via ${d?.optString("transport", "adk2") ?: "adk2"}"
        } else {
            "Offline / cached (${parsed.optString("error")})"
        }
        refreshSync()
    }

    fun createSession(title: String, backend: String = "claude", folder: String = "General") {
        dispatchAsync(
            JSONObject().apply {
                put("type", "create_session")
                put("title", title.ifBlank { "New chat" })
                put("backend", backend)
                put("folder", folder.ifBlank { "General" })
            },
            thenSync = true
        )
    }

    fun selectSession(sessionId: String) {
        dispatchAsync(JSONObject().apply {
            put("type", "select_session")
            put("session_id", sessionId)
        })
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

    fun stopSession(sessionId: String) {
        dispatchAsync(JSONObject().apply {
            put("type", "stop_session")
            put("session_id", sessionId)
        }, thenSync = true)
    }

    fun search(query: String) {
        if (query.isBlank()) {
            _searchHits.value = emptyList()
            return
        }
        scope.launch {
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
        if (_expandedBlobs.value.containsKey(sha256)) return
        scope.launch {
            val raw = NativeBridge.nativeDispatchJson(
                handle,
                JSONObject().apply {
                    put("type", "expand_blob")
                    put("sha256", sha256)
                }.toString()
            )
            val parsed = JSONObject(raw)
            val text = parsed.optJSONObject("data")?.optString("text") ?: "[Unavailable offline]"
            _expandedBlobs.value = _expandedBlobs.value + (sha256 to text)
        }
    }

    fun feedTerminal(sessionId: String, text: String) {
        dispatchAsync(JSONObject().apply {
            put("type", "terminal_feed")
            put("session_id", sessionId)
            put("data_utf8", text)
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
        NativeBridge.nativeDestroy(handle)
    }
}
