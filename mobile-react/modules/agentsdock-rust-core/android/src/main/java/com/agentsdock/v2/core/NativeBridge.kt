package com.agentsdock.v2.core

import android.util.Log

/**
 * JNI declarations matching Rust cdylib `libagentsdock_core.so` (`agentsdock-android-jni`).
 * Package name `com.agentsdock.v2.core` is load-bearing because JNI symbol names encode it.
 */
object NativeBridge {
  private const val TAG = "AgentsDockRustCore"

  @Volatile
  var loaded: Boolean = false
    private set

  @Volatile
  var loadError: String? = null
    private set

  init {
    try {
      System.loadLibrary("agentsdock_core")
      loaded = true
      Log.i(TAG, "Loaded libagentsdock_core.so (${nativeVersion()})")
    } catch (t: Throwable) {
      loaded = false
      loadError = t.message ?: t.javaClass.simpleName
      Log.w(TAG, "libagentsdock_core.so unavailable: $loadError")
    }
  }

  @JvmStatic external fun nativeVersion(): String
  @JvmStatic external fun nativeCreate(dbPath: String): Long
  @JvmStatic external fun nativeDestroy(handle: Long)
  @JvmStatic external fun nativeDispatchJson(handle: Long, commandJson: String): String
  @JvmStatic external fun nativeSnapshotJson(handle: Long): String
  @JvmStatic external fun nativeRevision(handle: Long): Long
  @JvmStatic external fun nativePollNotificationsJson(handle: Long): String
  @JvmStatic external fun nativeFleetCreate(): Long
  @JvmStatic external fun nativeFleetDestroy(handle: Long)
  @JvmStatic external fun nativeFleetRemoveSession(handle: Long, serverId: String, sessionId: String)
  @JvmStatic external fun nativeFleetIngestJson(handle: Long, serverId: String, sessionsJson: String): String
  @JvmStatic external fun nativeFleetQueryJson(handle: Long, filterJson: String): String
  @JvmStatic external fun nativeQuicSyncDeltaJson(profileJson: String, clientLsn: Long, cursorsJson: String): String
  @JvmStatic external fun nativeSuspendTransport(): Long
}
