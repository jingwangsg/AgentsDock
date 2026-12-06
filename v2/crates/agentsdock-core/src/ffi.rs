use crate::engine::{AgentsDockEngine, EngineCommand, EngineCommandResult};
use crate::fleet::FleetAggregator;
use crate::sync::DualTransportClient;
use agentsdock_proto::{ServerProfile, Session};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

/// Opaque C-ABI engine handle exposed to macOS/iOS Swift (`AgentsDockCoreSwift`).
pub struct AdkEngineHandle {
    inner: AgentsDockEngine,
}

/// Opaque C-ABI fleet aggregator handle exposed to Swift/C callers.
pub struct AdkFleetHandle {
    inner: FleetAggregator,
}

fn shared_quic_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("agentsdock-ffi-quic")
            .build()
            .map_err(|e| format!("failed to build tokio runtime: {}", e))
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn shared_transport() -> Result<&'static DualTransportClient, String> {
    static CLIENT: OnceLock<Result<DualTransportClient, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            DualTransportClient::new()
                .map_err(|e| format!("failed to init DualTransportClient: {}", e))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Panic-free allocation of a NUL-terminated UTF-8 C string (caller MUST free with `adk_string_free`).
fn to_c_string(s: String) -> *mut c_char {
    let clean = if s.as_bytes().contains(&0) {
        s.replace('\0', " ")
    } else {
        s
    };
    match CString::new(clean) {
        Ok(cs) => cs.into_raw(),
        Err(_) => {
            // Static ASCII fallback contains no interior NUL bytes.
            CString::new(r#"{"ok":false,"error":"c string encoding failed"}"#)
                .map(CString::into_raw)
                .unwrap_or(std::ptr::null_mut())
        }
    }
}

unsafe fn read_c_str(ptr: *const c_char, name: &str) -> Result<String, String> {
    if ptr.is_null() {
        return Err(format!("null {} pointer", name));
    }
    CStr::from_ptr(ptr)
        .to_str()
        .map(|s| s.to_string())
        .map_err(|e| format!("invalid utf8 in {}: {}", name, e))
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_create(db_path: *const c_char) -> *mut AdkEngineHandle {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(path_str) = read_c_str(db_path, "db_path") else {
            return std::ptr::null_mut();
        };
        match AgentsDockEngine::new(&path_str) {
            Ok(engine) => Box::into_raw(Box::new(AdkEngineHandle { inner: engine })),
            Err(_) => std::ptr::null_mut(),
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_destroy(handle: *mut AdkEngineHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !handle.is_null() {
            drop(Box::from_raw(handle));
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_dispatch_json(
    handle: *mut AdkEngineHandle,
    command_json: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() || command_json.is_null() {
            return to_c_string(
                r#"{"ok":false,"error":"null handle or command","revision":0}"#.into(),
            );
        }
        let engine = &(*handle).inner;
        let cmd_str = match read_c_str(command_json, "command_json") {
            Ok(s) => s,
            Err(e) => {
                let res = EngineCommandResult {
                    ok: false,
                    error: Some(e),
                    data: serde_json::Value::Null,
                    revision: engine.revision(),
                };
                return to_c_string(
                    serde_json::to_string(&res)
                        .unwrap_or_else(|_| r#"{"ok":false,"error":"serialize","revision":0}"#.into()),
                );
            }
        };
        let result = match serde_json::from_str::<EngineCommand>(&cmd_str) {
            Ok(cmd) => engine.dispatch(cmd),
            Err(e) => EngineCommandResult {
                ok: false,
                error: Some(format!("invalid command json: {}", e)),
                data: serde_json::Value::Null,
                revision: engine.revision(),
            },
        };
        to_c_string(
            serde_json::to_string(&result)
                .unwrap_or_else(|_| r#"{"ok":false,"error":"serialize","revision":0}"#.into()),
        )
    }))
    .unwrap_or_else(|_| to_c_string(r#"{"ok":false,"error":"rust panic across ffi","revision":0}"#.into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_snapshot_json(handle: *mut AdkEngineHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return to_c_string(r#"{"error":"null handle"}"#.into());
        }
        let engine = &(*handle).inner;
        match engine.snapshot() {
            Ok(snap) => to_c_string(
                serde_json::to_string(&snap)
                    .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }).to_string()),
            ),
            Err(e) => to_c_string(serde_json::json!({ "error": e.to_string() }).to_string()),
        }
    }))
    .unwrap_or_else(|_| to_c_string(r#"{"error":"rust panic across ffi"}"#.into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_poll_notifications_json(
    handle: *mut AdkEngineHandle,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return to_c_string("[]".into());
        }
        let engine = &(*handle).inner;
        let notes = engine.poll_notifications();
        to_c_string(serde_json::to_string(&notes).unwrap_or_else(|_| "[]".into()))
    }))
    .unwrap_or_else(|_| to_c_string("[]".into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_revision(handle: *const AdkEngineHandle) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return 0;
        }
        (*handle).inner.revision()
    }))
    .unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn adk_fleet_create() -> *mut AdkFleetHandle {
    catch_unwind(AssertUnwindSafe(|| {
        Box::into_raw(Box::new(AdkFleetHandle {
            inner: FleetAggregator::new(),
        }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn adk_fleet_destroy(handle: *mut AdkFleetHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !handle.is_null() {
            drop(Box::from_raw(handle));
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn adk_fleet_ingest_json(
    handle: *mut AdkFleetHandle,
    server_id: *const c_char,
    sessions_json: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return to_c_string(r#"{"error":"null fleet handle"}"#.into());
        }
        let srv = match read_c_str(server_id, "server_id") {
            Ok(s) => s,
            Err(e) => return to_c_string(serde_json::json!({ "error": e }).to_string()),
        };
        let raw_sessions = match read_c_str(sessions_json, "sessions_json") {
            Ok(s) => s,
            Err(e) => return to_c_string(serde_json::json!({ "error": e }).to_string()),
        };
        let sessions: Vec<Session> = match serde_json::from_str(&raw_sessions) {
            Ok(v) => v,
            Err(e) => {
                return to_c_string(
                    serde_json::json!({ "error": format!("invalid sessions json: {}", e) })
                        .to_string(),
                );
            }
        };
        let fleet = &(*handle).inner;
        for s in &sessions {
            fleet.ingest_session(&srv, s);
        }
        let deltas = fleet.drain_dirty_batch(2000);
        let stats = fleet.stats();
        to_c_string(serde_json::json!({ "stats": stats, "deltas": deltas }).to_string())
    }))
    .unwrap_or_else(|_| to_c_string(r#"{"error":"rust panic across ffi"}"#.into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_fleet_query_json(
    handle: *mut AdkFleetHandle,
    filter_json: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return to_c_string(r#"{"error":"null fleet handle","total":0,"items":[]}"#.into());
        }
        let raw_filter = read_c_str(filter_json, "filter_json").unwrap_or_else(|_| "{}".into());
        let parsed: serde_json::Value =
            serde_json::from_str(&raw_filter).unwrap_or(serde_json::json!({}));
        let filter_name = parsed
            .get("filter")
            .and_then(|v| v.as_str())
            .unwrap_or("all");
        let limit = parsed.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
        let fleet = &(*handle).inner;
        let items = fleet.query_filtered(filter_name, limit);
        let stats = fleet.stats();
        to_c_string(
            serde_json::json!({
                "stats": stats,
                "total": stats.total_agents,
                "items": items
            })
            .to_string(),
        )
    }))
    .unwrap_or_else(|_| to_c_string(r#"{"error":"rust panic across ffi","total":0,"items":[]}"#.into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_fleet_remove_session(
    handle: *mut AdkFleetHandle,
    server_id: *const c_char,
    session_id: *const c_char,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return false;
        }
        let Ok(srv) = read_c_str(server_id, "server_id") else {
            return false;
        };
        let Ok(sid) = read_c_str(session_id, "session_id") else {
            return false;
        };
        (*handle).inner.remove_session(&srv, &sid);
        true
    }))
    .unwrap_or(false)
}

#[no_mangle]
pub unsafe extern "C" fn adk_quic_sync_delta_json(
    profile_json: *const c_char,
    client_lsn: u64,
    cursors_json: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let raw_prof = match read_c_str(profile_json, "profile_json") {
            Ok(s) => s,
            Err(e) => return to_c_string(serde_json::json!({ "ok": false, "error": e }).to_string()),
        };
        let raw_cursors = read_c_str(cursors_json, "cursors_json").unwrap_or_else(|_| "[]".into());
        let profile: ServerProfile = match serde_json::from_str(&raw_prof) {
            Ok(p) => p,
            Err(e) => {
                return to_c_string(
                    serde_json::json!({ "ok": false, "error": format!("invalid profile json: {}", e) })
                        .to_string(),
                );
            }
        };
        let cursors: Vec<(String, i64)> = serde_json::from_str(&raw_cursors).unwrap_or_default();
        let Some(raw_q) = profile.quic_addr.clone().filter(|s| !s.trim().is_empty()) else {
            return to_c_string(
                r#"{"ok":false,"error":"profile.quic_addr is required for ADK2 QUIC sync"}"#.into(),
            );
        };
        let rt = match shared_quic_runtime() {
            Ok(r) => r,
            Err(e) => return to_c_string(serde_json::json!({ "ok": false, "error": e }).to_string()),
        };
        let transport = match shared_transport() {
            Ok(t) => t,
            Err(e) => return to_c_string(serde_json::json!({ "ok": false, "error": e }).to_string()),
        };
        let res = rt.block_on(async {
            let (_addr, batch) = transport
                .sync_quic_delta_any_addr(&profile, &raw_q, client_lsn, cursors)
                .await?;
            let sessions: Vec<serde_json::Value> = batch
                .session_upserts_json
                .iter()
                .filter_map(|b| serde_json::from_slice(b).ok())
                .collect();
            let events: Vec<serde_json::Value> = batch
                .events_json
                .iter()
                .filter_map(|b| serde_json::from_slice(b).ok())
                .collect();
            let health: Option<serde_json::Value> = batch
                .health_json
                .as_deref()
                .and_then(|b| serde_json::from_slice(b).ok());
            let server_instance_id = health
                .as_ref()
                .and_then(|h| h.get("server_instance_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let server_identity = health
                .as_ref()
                .and_then(|h| h.get("server_identity"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let metrics = transport.metrics.lock().clone();
            Ok::<serde_json::Value, anyhow::Error>(serde_json::json!({
                "ok": true,
                "server_global_lsn": batch.server_global_lsn,
                "server_instance_id": server_instance_id,
                "server_identity": server_identity,
                "has_more": batch.has_more,
                "sessions": sessions,
                "session_deletes": batch.session_deletes,
                "deleted_session_ids": batch.session_deletes,
                "events": events,
                "health": health,
                "metrics": metrics
            }))
        });
        match res {
            Ok(v) => to_c_string(v.to_string()),
            Err(e) => to_c_string(serde_json::json!({ "ok": false, "error": e.to_string() }).to_string()),
        }
    }))
    .unwrap_or_else(|_| to_c_string(r#"{"ok":false,"error":"rust panic across ffi"}"#.into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_string_free(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            drop(CString::from_raw(ptr));
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn take_c_string(ptr: *mut c_char) -> String {
        assert!(!ptr.is_null());
        let s = CStr::from_ptr(ptr).to_string_lossy().to_string();
        adk_string_free(ptr);
        s
    }

    #[test]
    fn ffi_null_invalid_utf8_engine_fleet_and_quic_safety() {
        unsafe {
            assert!(adk_engine_create(std::ptr::null()).is_null());
            assert_eq!(adk_engine_revision(std::ptr::null()), 0);
            adk_engine_destroy(std::ptr::null_mut());
            adk_fleet_destroy(std::ptr::null_mut());
            adk_string_free(std::ptr::null_mut());

            let bad_utf8: [u8; 3] = [0xff, 0xfe, 0x00];
            assert!(adk_engine_create(bad_utf8.as_ptr() as *const c_char).is_null());

            let mem = CString::new(":memory:").unwrap();
            let eng = adk_engine_create(mem.as_ptr());
            assert!(!eng.is_null());
            assert!(adk_engine_revision(eng) >= 1);

            let bad_disp = take_c_string(adk_engine_dispatch_json(eng, bad_utf8.as_ptr() as *const c_char));
            assert!(bad_disp.contains("invalid utf8"));

            let snap = take_c_string(adk_engine_snapshot_json(eng));
            assert!(snap.contains("active_profile_id"));
            adk_engine_destroy(eng);

            // Fleet C-ABI
            let fleet = adk_fleet_create();
            assert!(!fleet.is_null());
            let srv = CString::new("srv-1").unwrap();
            let sid = CString::new("s-1").unwrap();
            let sess_json = CString::new(r#"[{"id":"s-1","title":"Chat 1","backend":"claude","running":true}]"#).unwrap();
            let ing = take_c_string(adk_fleet_ingest_json(fleet, srv.as_ptr(), sess_json.as_ptr()));
            assert!(ing.contains("\"running_agents\":1"));
            let q = CString::new(r#"{"filter":"running","limit":10}"#).unwrap();
            let qres = take_c_string(adk_fleet_query_json(fleet, q.as_ptr()));
            assert!(qres.contains("s-1"));
            assert!(adk_fleet_remove_session(fleet, srv.as_ptr(), sid.as_ptr()));
            assert!(!adk_fleet_remove_session(std::ptr::null_mut(), srv.as_ptr(), sid.as_ptr()));
            adk_fleet_destroy(fleet);

            // QUIC sync C-ABI error handling on missing quic_addr
            let q_err = take_c_string(adk_quic_sync_delta_json(std::ptr::null(), 0, std::ptr::null()));
            assert!(q_err.contains("\"ok\":false"));
        }
    }
}
