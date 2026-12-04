#ifndef AGENTSDOCK_CORE_H
#define AGENTSDOCK_CORE_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct AdkEngineHandle AdkEngineHandle;

/* Creates a new local-first AgentsDock engine backed by SQLite at db_path.
 * Pass ":memory:" for an ephemeral in-memory database (used in tests).
 * Returns NULL on failure. */
AdkEngineHandle* adk_engine_create(const char* db_path);

/* Shuts down background sync tasks and frees the engine handle. */
void adk_engine_destroy(AdkEngineHandle* handle);

/* Dispatches a JSON-encoded EngineCommand synchronously or asynchronously into the Rust runtime.
 * Returns a newly allocated UTF-8 JSON string (EngineCommandResult) that MUST be freed with adk_string_free. */
char* adk_engine_dispatch_json(AdkEngineHandle* handle, const char* command_json);

/* Returns the current full UI snapshot as a newly allocated UTF-8 JSON string (must be freed). */
char* adk_engine_snapshot_json(AdkEngineHandle* handle);

/* Drains queued incremental UI notifications/diffs as a JSON array string (must be freed). */
char* adk_engine_poll_notifications_json(AdkEngineHandle* handle);

/* Returns the monotonic state revision counter for zero-allocation change polling. */
uint64_t adk_engine_revision(const AdkEngineHandle* handle);

/* Frees any string returned by adk_engine_* functions. */
void adk_string_free(char* ptr);

#ifdef __cplusplus
}
#endif

#endif /* AGENTSDOCK_CORE_H */
