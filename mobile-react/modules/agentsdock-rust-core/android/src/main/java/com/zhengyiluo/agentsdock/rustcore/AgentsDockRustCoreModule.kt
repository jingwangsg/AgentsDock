package com.zhengyiluo.agentsdock.rustcore

import android.content.Context
import android.util.Log
import com.agentsdock.v2.core.NativeBridge
import expo.modules.kotlin.functions.Coroutine
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

private const val MODULE_NAME = "AgentsDockRustCore"
private const val TAG = "AgentsDockRustCore"

class AgentsDockRustCoreModule : Module() {
  private val lock = Any()
  @Volatile private var engineHandle: Long = 0L
  @Volatile private var fleetHandle: Long = 0L
  @Volatile private var dbPath: String = ""

  override fun definition() = ModuleDefinition {
    Name(MODULE_NAME)

    Function("isAvailable") {
      NativeBridge.loaded
    }

    Function("readBundledAsset") { assetPath: String ->
      if (!assetPath.startsWith("webview/") || assetPath.contains("..") || assetPath.contains('\\')) {
        return@Function null
      }
      runCatching {
        context.assets.open(assetPath).bufferedReader(Charsets.UTF_8).use { it.readText() }
      }.getOrNull()
    }

    AsyncFunction("getStatusAsync") Coroutine { ->
      withContext(Dispatchers.IO) {
        val loaded = NativeBridge.loaded
        if (loaded) ensureHandles()
        mapOf(
          "available" to loaded,
          "version" to if (loaded) runCatching { NativeBridge.nativeVersion() }.getOrDefault("") else "",
          "error" to (NativeBridge.loadError ?: ""),
          "dbPath" to dbPath,
        )
      }
    }

    AsyncFunction("quicSyncDeltaAsync") Coroutine { profileJson: String, clientLsn: Double, cursorsJson: String ->
      withContext(Dispatchers.IO) {
        if (!NativeBridge.loaded) {
          """{"ok":false,"error":"native library unavailable"}"""
        } else {
          NativeBridge.nativeQuicSyncDeltaJson(profileJson, clientLsn.toLong().coerceAtLeast(0L), cursorsJson)
        }
      }
    }

    AsyncFunction("fleetIngestAsync") Coroutine { serverId: String, sessionsJson: String ->
      withContext(Dispatchers.IO) {
        val handle = ensureFleetHandle()
        if (handle == 0L) {
          """{"error":"fleet unavailable"}"""
        } else {
          NativeBridge.nativeFleetIngestJson(handle, serverId, sessionsJson)
        }
      }
    }

    AsyncFunction("fleetQueryAsync") Coroutine { filterJson: String ->
      withContext(Dispatchers.IO) {
        val handle = ensureFleetHandle()
        if (handle == 0L) {
          """{"error":"fleet unavailable","total":0,"items":[]}"""
        } else {
          NativeBridge.nativeFleetQueryJson(handle, filterJson)
        }
      }
    }

    AsyncFunction("fleetRemoveSessionAsync") Coroutine { serverId: String, sessionId: String ->
      withContext(Dispatchers.IO) {
        val handle = fleetHandle
        if (handle == 0L || !NativeBridge.loaded) {
          false
        } else {
          runCatching {
            NativeBridge.nativeFleetRemoveSession(handle, serverId, sessionId)
            true
          }.getOrDefault(false)
        }
      }
    }

    AsyncFunction("engineDispatchAsync") Coroutine { commandJson: String ->
      withContext(Dispatchers.IO) {
        val handle = ensureEngineHandle()
        if (handle == 0L) {
          """{"ok":false,"error":"engine unavailable","revision":0}"""
        } else {
          NativeBridge.nativeDispatchJson(handle, commandJson)
        }
      }
    }

    AsyncFunction("engineSnapshotAsync") Coroutine { ->
      withContext(Dispatchers.IO) {
        val handle = ensureEngineHandle()
        if (handle == 0L) {
          """{"error":"engine unavailable"}"""
        } else {
          NativeBridge.nativeSnapshotJson(handle)
        }
      }
    }

    AsyncFunction("suspendTransportAsync") Coroutine { ->
      withContext(Dispatchers.IO) {
        if (!NativeBridge.loaded) 0L else runCatching { NativeBridge.nativeSuspendTransport() }.getOrDefault(0L)
      }
    }

    OnActivityEntersBackground {
      if (NativeBridge.loaded) {
        runCatching { NativeBridge.nativeSuspendTransport() }
      }
    }

    OnDestroy {
      if (NativeBridge.loaded) {
        runCatching { NativeBridge.nativeSuspendTransport() }
      }
      synchronized(lock) {
        if (engineHandle != 0L) {
          runCatching { NativeBridge.nativeDestroy(engineHandle) }
          engineHandle = 0L
        }
        if (fleetHandle != 0L) {
          runCatching { NativeBridge.nativeFleetDestroy(fleetHandle) }
          fleetHandle = 0L
        }
      }
    }
  }

  private val context: Context
    get() = requireNotNull(appContext.reactContext) { "React application context is unavailable" }

  private fun ensureHandles() {
    ensureEngineHandle()
    ensureFleetHandle()
  }

  private fun ensureEngineHandle(): Long {
    if (!NativeBridge.loaded) return 0L
    if (engineHandle != 0L) return engineHandle
    return synchronized(lock) {
      if (engineHandle == 0L) {
        val file = File(context.filesDir, "agentsdock_rust_core.sqlite3")
        dbPath = file.absolutePath
        engineHandle = NativeBridge.nativeCreate(dbPath)
        Log.i(TAG, "Opened Rust SQLite WAL/FTS5 engine at $dbPath (handle=$engineHandle)")
      }
      engineHandle
    }
  }

  private fun ensureFleetHandle(): Long {
    if (!NativeBridge.loaded) return 0L
    if (fleetHandle != 0L) return fleetHandle
    return synchronized(lock) {
      if (fleetHandle == 0L) {
        fleetHandle = NativeBridge.nativeFleetCreate()
      }
      fleetHandle
    }
  }
}
