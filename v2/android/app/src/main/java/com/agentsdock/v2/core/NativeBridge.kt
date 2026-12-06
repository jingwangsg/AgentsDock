package com.agentsdock.v2.core

/**
 * Direct JNI bridge to Rust `libagentsdock_core.so` (compiled from `agentsdock-android-jni`).
 * Matches all 14 `Java_com_agentsdock_v2_core_NativeBridge_*` exports in `agentsdock-android-jni/src/lib.rs`.
 */
object NativeBridge {
    @Volatile
    private var libraryLoaded = false

    fun ensureLoaded() {
        if (!libraryLoaded) {
            synchronized(this) {
                if (!libraryLoaded) {
                    System.loadLibrary("agentsdock_core")
                    libraryLoaded = true
                }
            }
        }
    }

    // Engine lifecycle & commands (7)
    @JvmStatic external fun nativeVersion(): String
    @JvmStatic external fun nativeCreate(dbPath: String): Long
    @JvmStatic external fun nativeDestroy(handle: Long)
    @JvmStatic external fun nativeDispatchJson(handle: Long, commandJson: String): String
    @JvmStatic external fun nativeSnapshotJson(handle: Long): String
    @JvmStatic external fun nativeRevision(handle: Long): Long
    @JvmStatic external fun nativePollNotificationsJson(handle: Long): String

    // Fleet aggregator (5)
    @JvmStatic external fun nativeFleetCreate(): Long
    @JvmStatic external fun nativeFleetDestroy(handle: Long)
    @JvmStatic external fun nativeFleetRemoveSession(handle: Long, serverId: String, sessionId: String)
    @JvmStatic external fun nativeFleetIngestJson(handle: Long, serverId: String, sessionsJson: String): String
    @JvmStatic external fun nativeFleetQueryJson(handle: Long, filterJson: String): String

    // Direct ADK2 QUIC delta sync & live push stream (2)
    @JvmStatic external fun nativeQuicSyncDeltaJson(profileJson: String, clientLsn: Long, cursorsJson: String): String
    @JvmStatic external fun nativeWaitQuicPushEventJson(profileJson: String, sessionId: String, timeoutMs: Long): String
}
