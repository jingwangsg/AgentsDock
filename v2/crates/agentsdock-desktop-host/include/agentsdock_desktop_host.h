#ifndef AGENTSDOCK_DESKTOP_HOST_H
#define AGENTSDOCK_DESKTOP_HOST_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Starts an authenticated loopback desktop bridge (127.0.0.1:0) serving renderer_dir,
 * ADK2 QUIC + SQLite WAL caching via agentsdock-core, live Hub WebSocket streaming,
 * media/canvas scheme proxying, and the full window.agentsDock IPC surface.
 *
 * Returns a newly allocated UTF-8 JSON string:
 *   {"ok":true,"handle":1,"port":54321,"bridge_token":"..."}
 * or {"ok":false,"error":"..."}.
 * Caller must free the returned string with agentsdock_desktop_host_free_string().
 */
char *agentsdock_desktop_host_start(
    const char *user_data_dir,
    const char *renderer_dir,
    const char *initial_hub_url,
    const char *initial_token
);

/* Stops the loopback server and background Hub/QUIC tasks for handle. */
void agentsdock_desktop_host_stop(uint64_t handle);

/* Suspends (suspended != 0) or resumes (suspended == 0) background Hub/QUIC/WebSocket
 * streams (e.g. across macOS sleep/wake). Returns 1 if handle exists, 0 otherwise.
 */
int32_t agentsdock_desktop_host_set_suspended(uint64_t handle, int32_t suspended);

/* Broadcasts a native host event (e.g. native:menu, native:close-request,
 * native:secure-peer-invite, native:notification) to all connected WKWebView subscribers.
 * Returns 1 on success, 0 if handle is unknown.
 */
int32_t agentsdock_desktop_host_push_event(
    uint64_t handle,
    const char *event_name,
    const char *payload_json
);

/* Admits a user-selected file path (e.g. from NSOpenPanel) for upload via files:upload
 * and files:stage-native-batch. Returns 1 on success, 0 otherwise.
 */
int32_t agentsdock_desktop_host_admit_upload_path(
    uint64_t handle,
    const char *path
);

/* Stores a one-time short-lived secret (120s TTL) bound to purpose and returns an opaque
 * UTF-8 handle string, or NULL on error.
 * Caller must free the returned string with agentsdock_desktop_host_free_string().
 */
char *agentsdock_desktop_host_store_ephemeral_secret(
    uint64_t handle,
    const char *purpose,
    const char *secret
);

/* Frees any string allocated and returned by agentsdock_desktop_host_* functions. */
void agentsdock_desktop_host_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* AGENTSDOCK_DESKTOP_HOST_H */
