#ifndef AGENTSDOCK_CORE_H
#define AGENTSDOCK_CORE_H

#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct AdkEngineHandle AdkEngineHandle;
typedef struct AdkFleetHandle AdkFleetHandle;

/* ---- Local-First Engine C-ABI ---- */

/* Creates a new local-first AgentsDock engine backed by SQLite at db_path.
 * Pass ":memory:" for an ephemeral in-memory database (used in tests).
 * Returns NULL on failure (never unwinds across FFI). */
AdkEngineHandle* adk_engine_create(const char* db_path);

/* Shuts down background sync tasks and frees the engine handle. Safe to call with NULL. */
void adk_engine_destroy(AdkEngineHandle* handle);

/* Dispatches a JSON-encoded EngineCommand synchronously or asynchronously into the Rust runtime.
 * Returns a newly allocated UTF-8 JSON string (EngineCommandResult) that MUST be freed with adk_string_free. */
char* adk_engine_dispatch_json(AdkEngineHandle* handle, const char* command_json);

/* Returns the current full UI snapshot (with access_token redacted) as a newly allocated UTF-8 JSON string
 * that MUST be freed with adk_string_free. */
char* adk_engine_snapshot_json(AdkEngineHandle* handle);

/* Drains queued incremental UI notifications/diffs as a JSON array string (MUST be freed with adk_string_free). */
char* adk_engine_poll_notifications_json(AdkEngineHandle* handle);

/* Returns the monotonic state revision counter for zero-allocation change polling (0 on NULL handle). */
uint64_t adk_engine_revision(const AdkEngineHandle* handle);

/* ---- Fleet Aggregator C-ABI ---- */

/* Creates a new FleetAggregator handle. Must be destroyed with adk_fleet_destroy. */
AdkFleetHandle* adk_fleet_create(void);

/* Destroys a FleetAggregator handle. Safe to call with NULL. */
void adk_fleet_destroy(AdkFleetHandle* handle);

/* Ingests a JSON array of Session objects for server_id and returns {stats, deltas} JSON
 * (MUST be freed with adk_string_free). */
char* adk_fleet_ingest_json(AdkFleetHandle* handle, const char* server_id, const char* sessions_json);

/* Queries the fleet with a JSON filter {"filter":"all|running|unread|needs_action|emergency","limit":N}
 * and returns {stats, total, items} JSON (MUST be freed with adk_string_free). */
char* adk_fleet_query_json(AdkFleetHandle* handle, const char* filter_json);

/* Removes a deleted session from the FleetAggregator. Returns false on NULL/invalid UTF-8 inputs. */
bool adk_fleet_remove_session(AdkFleetHandle* handle, const char* server_id, const char* session_id);

/* ---- Direct ADK2 QUIC Delta Sync C-ABI ---- */

/* Runs an ADK2 QUIC + Stateful Zstd delta sync using multi-address DNS resolution and returns a newly allocated
 * UTF-8 JSON string containing {ok, server_global_lsn, server_instance_id, server_identity, has_more, sessions,
 * session_deletes, deleted_session_ids, events, health, metrics} (MUST be freed with adk_string_free). */
char* adk_quic_sync_delta_json(const char* profile_json, uint64_t client_lsn, const char* cursors_json);

/* Frees any non-NULL string returned by adk_engine_*, adk_fleet_*, or adk_quic_* functions.
 * Safe to call with NULL. */
void adk_string_free(char* ptr);

#ifdef __cplusplus
}
#endif

#endif /* AGENTSDOCK_CORE_H */
