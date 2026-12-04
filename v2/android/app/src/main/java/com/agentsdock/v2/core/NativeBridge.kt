package com.agentsdock.v2.core

/**
 * Direct JNI bridge to Rust `libagentsdock_core.so` (compiled from `agentsdock-android-jni`).
 * Replaces React Native JS bridge + AsyncStorage with native Rust SQLite WAL+FTS5,
 * QUIC + Stateful Zstd transport, incremental Markdown AST, and VT100 terminal diffing.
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

    @JvmStatic external fun nativeCreate(dbPath: String): Long
    @JvmStatic external fun nativeDestroy(handle: Long)
    @JvmStatic external fun nativeDispatchJson(handle: Long, commandJson: String): String
    @JvmStatic external fun nativeSnapshotJson(handle: Long): String
    @JvmStatic external fun nativeRevision(handle: Long): Long
    @JvmStatic external fun nativePollNotificationsJson(handle: Long): String
}
