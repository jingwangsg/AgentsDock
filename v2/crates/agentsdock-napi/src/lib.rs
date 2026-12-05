//! ABI-stable Node-API v8 native addon exposing the shared Rust `agentsdock-core` engine
//! (ADK2 QUIC + Stateful Zstd + 5-tier QoS + SQLite WAL/FTS5 + 1,000-agent FleetAggregator)
//! directly to Electron Main and Node.js without any per-Electron-version rebuild.

use agentsdock_core::engine::{AgentsDockEngine, EngineCommand};
use agentsdock_core::fleet::FleetAggregator;
use agentsdock_core::sync::DualTransportClient;
use agentsdock_proto::{ServerProfile, Session};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CString};
use std::net::SocketAddr;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

// ---- Minimal Node-API v8 C ABI declarations (ABI-stable across Node 18..24 & Electron 30..42) ----

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct NapiEnv(*mut c_void);

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct NapiValue(*mut c_void);

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct NapiCallbackInfo(*mut c_void);

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct NapiDeferred(*mut c_void);

#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct NapiAsyncWork(*mut c_void);

type NapiStatus = c_int;
const NAPI_OK: NapiStatus = 0;

type NapiCallback = unsafe extern "C" fn(NapiEnv, NapiCallbackInfo) -> NapiValue;
type NapiAsyncExecuteCallback = unsafe extern "C" fn(NapiEnv, *mut c_void);
type NapiAsyncCompleteCallback = unsafe extern "C" fn(NapiEnv, NapiStatus, *mut c_void);

extern "C" {
    fn napi_create_function(
        env: NapiEnv,
        utf8name: *const c_char,
        length: usize,
        cb: NapiCallback,
        data: *mut c_void,
        result: *mut NapiValue,
    ) -> NapiStatus;
    fn napi_set_named_property(
        env: NapiEnv,
        object: NapiValue,
        utf8name: *const c_char,
        value: NapiValue,
    ) -> NapiStatus;
    fn napi_get_cb_info(
        env: NapiEnv,
        cbinfo: NapiCallbackInfo,
        argc: *mut usize,
        argv: *mut NapiValue,
        this_arg: *mut NapiValue,
        data: *mut *mut c_void,
    ) -> NapiStatus;
    fn napi_get_value_string_utf8(
        env: NapiEnv,
        value: NapiValue,
        buf: *mut c_char,
        bufsize: usize,
        result: *mut usize,
    ) -> NapiStatus;
    fn napi_create_string_utf8(
        env: NapiEnv,
        str_ptr: *const c_char,
        length: usize,
        result: *mut NapiValue,
    ) -> NapiStatus;
    fn napi_get_value_double(env: NapiEnv, value: NapiValue, result: *mut f64) -> NapiStatus;
    fn napi_create_double(env: NapiEnv, value: f64, result: *mut NapiValue) -> NapiStatus;
    fn napi_get_boolean(env: NapiEnv, value: bool, result: *mut NapiValue) -> NapiStatus;
    fn napi_throw_error(env: NapiEnv, code: *const c_char, msg: *const c_char) -> NapiStatus;
    fn napi_get_undefined(env: NapiEnv, result: *mut NapiValue) -> NapiStatus;
    fn napi_create_promise(
        env: NapiEnv,
        deferred: *mut NapiDeferred,
        promise: *mut NapiValue,
    ) -> NapiStatus;
    fn napi_resolve_deferred(
        env: NapiEnv,
        deferred: NapiDeferred,
        resolution: NapiValue,
    ) -> NapiStatus;
    fn napi_create_async_work(
        env: NapiEnv,
        async_resource: NapiValue,
        async_resource_name: NapiValue,
        execute: NapiAsyncExecuteCallback,
        complete: NapiAsyncCompleteCallback,
        data: *mut c_void,
        result: *mut NapiAsyncWork,
    ) -> NapiStatus;
    fn napi_queue_async_work(env: NapiEnv, work: NapiAsyncWork) -> NapiStatus;
    fn napi_delete_async_work(env: NapiEnv, work: NapiAsyncWork) -> NapiStatus;
}

// ---- Thread-safe opaque handle registries (immune to JS GC use-after-free) ----

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn engines() -> &'static Mutex<HashMap<u64, Arc<AgentsDockEngine>>> {
    static MAP: OnceLock<Mutex<HashMap<u64, Arc<AgentsDockEngine>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fleets() -> &'static Mutex<HashMap<u64, Arc<FleetAggregator>>> {
    static MAP: OnceLock<Mutex<HashMap<u64, Arc<FleetAggregator>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn quic_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("agentsdock-napi-quic")
            .build()
            .expect("build napi tokio runtime")
    })
}

fn shared_transport() -> &'static DualTransportClient {
    static CLIENT: OnceLock<DualTransportClient> = OnceLock::new();
    CLIENT.get_or_init(|| DualTransportClient::new().expect("init DualTransportClient"))
}

// ---- Helper conversions ----

unsafe fn js_undefined(env: NapiEnv) -> NapiValue {
    let mut out = NapiValue(ptr::null_mut());
    napi_get_undefined(env, &mut out);
    out
}

unsafe fn throw_js_error(env: NapiEnv, msg: &str) -> NapiValue {
    let cmsg = CString::new(msg.replace('\0', " ")).unwrap_or_else(|_| CString::new("Rust error").unwrap());
    napi_throw_error(env, ptr::null(), cmsg.as_ptr());
    js_undefined(env)
}

unsafe fn create_js_string(env: NapiEnv, s: &str) -> NapiValue {
    let mut out = NapiValue(ptr::null_mut());
    napi_create_string_utf8(env, s.as_ptr() as *const c_char, s.len(), &mut out);
    out
}

unsafe fn read_js_string(env: NapiEnv, val: NapiValue) -> Result<String, String> {
    let mut len: usize = 0;
    if napi_get_value_string_utf8(env, val, ptr::null_mut(), 0, &mut len) != NAPI_OK {
        return Err("expected UTF-8 string argument".into());
    }
    let mut buf = vec![0u8; len + 1];
    let mut copied: usize = 0;
    if napi_get_value_string_utf8(env, val, buf.as_mut_ptr() as *mut c_char, buf.len(), &mut copied) != NAPI_OK {
        return Err("failed to read UTF-8 string".into());
    }
    buf.truncate(copied);
    String::from_utf8(buf).map_err(|e| e.to_string())
}

unsafe fn read_js_u64(env: NapiEnv, val: NapiValue) -> Result<u64, String> {
    let mut d: f64 = 0.0;
    if napi_get_value_double(env, val, &mut d) != NAPI_OK || !d.is_finite() || d < 0.0 {
        return Err("expected non-negative numeric handle".into());
    }
    Ok(d as u64)
}

unsafe fn read_args<const N: usize>(env: NapiEnv, info: NapiCallbackInfo) -> Result<[NapiValue; N], String> {
    let mut argc = N;
    let mut argv = [NapiValue(ptr::null_mut()); N];
    if napi_get_cb_info(env, info, &mut argc, argv.as_mut_ptr(), ptr::null_mut(), ptr::null_mut()) != NAPI_OK {
        return Err("failed to read callback args".into());
    }
    if argc < N {
        return Err(format!("expected {} arguments, got {}", N, argc));
    }
    Ok(argv)
}

// ---- Exported N-API Functions ----

unsafe extern "C" fn fn_version(env: NapiEnv, _info: NapiCallbackInfo) -> NapiValue {
    create_js_string(env, "2.0.0-rust-napi-adk2")
}

unsafe extern "C" fn fn_engine_create(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0]) = read_args::<1>(env, info) else {
        return throw_js_error(env, "engineCreate(dbPath: string) requires 1 argument");
    };
    let db_path = match read_js_string(env, arg0) {
        Ok(s) => s,
        Err(e) => return throw_js_error(env, &e),
    };
    match AgentsDockEngine::new(&db_path) {
        Ok(engine) => {
            let id = NEXT_ID.fetch_add(1, Ordering::AcqRel);
            engines().lock().insert(id, Arc::new(engine));
            let mut out = NapiValue(ptr::null_mut());
            napi_create_double(env, id as f64, &mut out);
            out
        }
        Err(e) => throw_js_error(env, &format!("AgentsDockEngine::new failed: {}", e)),
    }
}

unsafe extern "C" fn fn_engine_destroy(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0]) = read_args::<1>(env, info) else {
        return throw_js_error(env, "engineDestroy(handle) requires 1 argument");
    };
    let id = match read_js_u64(env, arg0) {
        Ok(v) => v,
        Err(e) => return throw_js_error(env, &e),
    };
    let removed = engines().lock().remove(&id).is_some();
    let mut out = NapiValue(ptr::null_mut());
    napi_get_boolean(env, removed, &mut out);
    out
}

unsafe extern "C" fn fn_engine_dispatch_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0, arg1]) = read_args::<2>(env, info) else {
        return throw_js_error(env, "engineDispatchJson(handle, cmdJson) requires 2 arguments");
    };
    let (id, cmd_json) = match (read_js_u64(env, arg0), read_js_string(env, arg1)) {
        (Ok(i), Ok(s)) => (i, s),
        (Err(e), _) | (_, Err(e)) => return throw_js_error(env, &e),
    };
    let Some(engine) = engines().lock().get(&id).cloned() else {
        return throw_js_error(env, "invalid engine handle");
    };
    let result = match serde_json::from_str::<EngineCommand>(&cmd_json) {
        Ok(cmd) => engine.dispatch(cmd),
        Err(e) => agentsdock_core::engine::EngineCommandResult {
            ok: false,
            error: Some(format!("invalid EngineCommand JSON: {}", e)),
            data: serde_json::Value::Null,
            revision: engine.revision(),
        },
    };
    let json = serde_json::to_string(&result).unwrap_or_else(|_| r#"{"ok":false,"error":"serialize"}"#.into());
    create_js_string(env, &json)
}

unsafe extern "C" fn fn_engine_snapshot_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0]) = read_args::<1>(env, info) else {
        return throw_js_error(env, "engineSnapshotJson(handle) requires 1 argument");
    };
    let id = match read_js_u64(env, arg0) {
        Ok(v) => v,
        Err(e) => return throw_js_error(env, &e),
    };
    let Some(engine) = engines().lock().get(&id).cloned() else {
        return throw_js_error(env, "invalid engine handle");
    };
    match engine.snapshot() {
        Ok(snap) => {
            let json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into());
            create_js_string(env, &json)
        }
        Err(e) => throw_js_error(env, &format!("snapshot failed: {}", e)),
    }
}

unsafe extern "C" fn fn_fleet_create(env: NapiEnv, _info: NapiCallbackInfo) -> NapiValue {
    let id = NEXT_ID.fetch_add(1, Ordering::AcqRel);
    fleets().lock().insert(id, Arc::new(FleetAggregator::new()));
    let mut out = NapiValue(ptr::null_mut());
    napi_create_double(env, id as f64, &mut out);
    out
}

unsafe extern "C" fn fn_fleet_destroy(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0]) = read_args::<1>(env, info) else {
        return throw_js_error(env, "fleetDestroy(handle) requires 1 argument");
    };
    let id = match read_js_u64(env, arg0) {
        Ok(v) => v,
        Err(e) => return throw_js_error(env, &e),
    };
    let removed = fleets().lock().remove(&id).is_some();
    let mut out = NapiValue(ptr::null_mut());
    napi_get_boolean(env, removed, &mut out);
    out
}

unsafe extern "C" fn fn_fleet_ingest_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0, arg1, arg2]) = read_args::<3>(env, info) else {
        return throw_js_error(env, "fleetIngestJson(handle, serverId, sessionsJson) requires 3 arguments");
    };
    let (id, server_id, sessions_json) = match (
        read_js_u64(env, arg0),
        read_js_string(env, arg1),
        read_js_string(env, arg2),
    ) {
        (Ok(i), Ok(s), Ok(j)) => (i, s, j),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return throw_js_error(env, &e),
    };
    let Some(fleet) = fleets().lock().get(&id).cloned() else {
        return throw_js_error(env, "invalid fleet handle");
    };
    let sessions: Vec<Session> = match serde_json::from_str(&sessions_json) {
        Ok(v) => v,
        Err(e) => return throw_js_error(env, &format!("invalid sessions JSON: {}", e)),
    };
    for s in &sessions {
        fleet.ingest_session(&server_id, s);
    }
    let deltas = fleet.drain_dirty_batch(2000);
    let stats = fleet.stats();
    let out = serde_json::json!({
        "stats": stats,
        "deltas": deltas
    })
    .to_string();
    create_js_string(env, &out)
}

unsafe extern "C" fn fn_fleet_query_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0, arg1]) = read_args::<2>(env, info) else {
        return throw_js_error(env, "fleetQueryJson(handle, filterJson) requires 2 arguments");
    };
    let (id, filter_json) = match (read_js_u64(env, arg0), read_js_string(env, arg1)) {
        (Ok(i), Ok(f)) => (i, f),
        (Err(e), _) | (_, Err(e)) => return throw_js_error(env, &e),
    };
    let Some(fleet) = fleets().lock().get(&id).cloned() else {
        return throw_js_error(env, "invalid fleet handle");
    };
    let parsed: serde_json::Value = serde_json::from_str(&filter_json).unwrap_or(serde_json::json!({}));
    let filter_name = parsed.get("filter").and_then(|v| v.as_str()).unwrap_or("all");
    let limit = parsed.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
    let items = fleet.query_filtered(filter_name, limit);
    let stats = fleet.stats();
    let out = serde_json::json!({
        "stats": stats,
        "total": stats.total_agents,
        "items": items
    })
    .to_string();
    create_js_string(env, &out)
}

fn run_quic_sync_delta(
    profile: ServerProfile,
    client_lsn: u64,
    cursors: Vec<(String, i64)>,
) -> String {
    let Some(raw_q) = profile.quic_addr.clone() else {
        return serde_json::json!({
            "ok": false,
            "error": "profile.quic_addr is required for ADK2 QUIC sync"
        })
        .to_string();
    };
    let res = quic_runtime().block_on(async {
        let addr: SocketAddr = if let Ok(sa) = raw_q.parse::<SocketAddr>() {
            sa
        } else {
            tokio::net::lookup_host(&raw_q)
                .await?
                .next()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "resolve quic_addr"))?
        };
        let batch = shared_transport()
            .sync_quic_delta(&profile, addr, client_lsn, cursors)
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
        let metrics = shared_transport().metrics.lock().clone();
        Ok::<serde_json::Value, Box<dyn std::error::Error>>(serde_json::json!({
            "ok": true,
            "server_global_lsn": batch.server_global_lsn,
            "sessions": sessions,
            "session_deletes": batch.session_deletes,
            "events": events,
            "health": health,
            "metrics": metrics
        }))
    });
    match res {
        Ok(val) => val.to_string(),
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
    }
}

struct QuicSyncAsyncWork {
    profile: ServerProfile,
    client_lsn: u64,
    cursors: Vec<(String, i64)>,
    output_json: String,
    deferred: NapiDeferred,
    work: NapiAsyncWork,
}

unsafe extern "C" fn quic_sync_execute(_env: NapiEnv, data: *mut c_void) {
    let ctx = &mut *(data as *mut QuicSyncAsyncWork);
    ctx.output_json = run_quic_sync_delta(
        ctx.profile.clone(),
        ctx.client_lsn,
        ctx.cursors.clone(),
    );
}

unsafe extern "C" fn quic_sync_complete(env: NapiEnv, _status: NapiStatus, data: *mut c_void) {
    let ctx = Box::from_raw(data as *mut QuicSyncAsyncWork);
    let js_str = create_js_string(env, &ctx.output_json);
    napi_resolve_deferred(env, ctx.deferred, js_str);
    napi_delete_async_work(env, ctx.work);
}

/// Non-blocking async ADK2 QUIC + Stateful Zstd delta sync running on libuv's worker pool
/// so Electron Main's event loop is NEVER blocked even if UDP is firewalled or slow.
unsafe extern "C" fn fn_quic_sync_delta_json_async(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0, arg1, arg2]) = read_args::<3>(env, info) else {
        return throw_js_error(env, "quicSyncDeltaJsonAsync(profileJson, clientLsn, cursorsJson) requires 3 arguments");
    };
    let (prof_json, client_lsn, cursors_json) = match (
        read_js_string(env, arg0),
        read_js_u64(env, arg1),
        read_js_string(env, arg2),
    ) {
        (Ok(p), Ok(l), Ok(c)) => (p, l, c),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return throw_js_error(env, &e),
    };
    let profile: ServerProfile = match serde_json::from_str(&prof_json) {
        Ok(p) => p,
        Err(e) => return throw_js_error(env, &format!("invalid profile JSON: {}", e)),
    };
    let cursors: Vec<(String, i64)> = serde_json::from_str(&cursors_json).unwrap_or_default();

    let mut deferred = NapiDeferred(ptr::null_mut());
    let mut promise = NapiValue(ptr::null_mut());
    if napi_create_promise(env, &mut deferred, &mut promise) != NAPI_OK {
        return throw_js_error(env, "failed to create promise");
    }
    let boxed = Box::new(QuicSyncAsyncWork {
        profile,
        client_lsn,
        cursors,
        output_json: String::new(),
        deferred,
        work: NapiAsyncWork(ptr::null_mut()),
    });
    let raw_ptr = Box::into_raw(boxed);
    let work_name = create_js_string(env, "agentsdock_quic_sync_delta");
    let mut work = NapiAsyncWork(ptr::null_mut());
    if napi_create_async_work(
        env,
        NapiValue(ptr::null_mut()),
        work_name,
        quic_sync_execute,
        quic_sync_complete,
        raw_ptr as *mut c_void,
        &mut work,
    ) != NAPI_OK
    {
        drop(Box::from_raw(raw_ptr));
        return throw_js_error(env, "failed to create async work");
    }
    (*raw_ptr).work = work;
    if napi_queue_async_work(env, work) != NAPI_OK {
        napi_delete_async_work(env, work);
        drop(Box::from_raw(raw_ptr));
        return throw_js_error(env, "failed to queue async work");
    }
    promise
}

/// Remove a deleted session from the Rust FleetAggregator so stale entries never linger.
unsafe extern "C" fn fn_fleet_remove_session(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0, arg1, arg2]) = read_args::<3>(env, info) else {
        return throw_js_error(env, "fleetRemoveSession(handle, serverId, sessionId) requires 3 arguments");
    };
    let (id, server_id, session_id) = match (
        read_js_u64(env, arg0),
        read_js_string(env, arg1),
        read_js_string(env, arg2),
    ) {
        (Ok(i), Ok(s), Ok(sid)) => (i, s, sid),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return throw_js_error(env, &e),
    };
    if let Some(fleet) = fleets().lock().get(&id).cloned() {
        fleet.remove_session(&server_id, &session_id);
        let mut out = NapiValue(ptr::null_mut());
        napi_get_boolean(env, true, &mut out);
        return out;
    }
    let mut out = NapiValue(ptr::null_mut());
    napi_get_boolean(env, false, &mut out);
    out
}

/// Synchronous ADK2 QUIC sync (kept for CLI benchmarks; Electron Main uses `quicSyncDeltaJsonAsync`).
unsafe extern "C" fn fn_quic_sync_delta_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Ok([arg0, arg1, arg2]) = read_args::<3>(env, info) else {
        return throw_js_error(env, "quicSyncDeltaJson(profileJson, clientLsn, cursorsJson) requires 3 arguments");
    };
    let (prof_json, client_lsn, cursors_json) = match (
        read_js_string(env, arg0),
        read_js_u64(env, arg1),
        read_js_string(env, arg2),
    ) {
        (Ok(p), Ok(l), Ok(c)) => (p, l, c),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return throw_js_error(env, &e),
    };
    let profile: ServerProfile = match serde_json::from_str(&prof_json) {
        Ok(p) => p,
        Err(e) => return throw_js_error(env, &format!("invalid profile JSON: {}", e)),
    };
    let cursors: Vec<(String, i64)> = serde_json::from_str(&cursors_json).unwrap_or_default();
    if profile.quic_addr.is_none() {
        return throw_js_error(env, "profile.quic_addr is required for ADK2 QUIC sync");
    }
    let out = run_quic_sync_delta(profile, client_lsn, cursors);
    create_js_string(env, &out)
}

unsafe fn export_fn(env: NapiEnv, exports: NapiValue, name: &str, cb: NapiCallback) {
    let cname = CString::new(name).unwrap();
    let mut func = NapiValue(ptr::null_mut());
    if napi_create_function(env, cname.as_ptr(), name.len(), cb, ptr::null_mut(), &mut func) == NAPI_OK {
        napi_set_named_property(env, exports, cname.as_ptr(), func);
    }
}

#[no_mangle]
pub unsafe extern "C" fn napi_register_module_v1(env: NapiEnv, exports: NapiValue) -> NapiValue {
    export_fn(env, exports, "version", fn_version);
    export_fn(env, exports, "engineCreate", fn_engine_create);
    export_fn(env, exports, "engineDestroy", fn_engine_destroy);
    export_fn(env, exports, "engineDispatchJson", fn_engine_dispatch_json);
    export_fn(env, exports, "engineSnapshotJson", fn_engine_snapshot_json);
    export_fn(env, exports, "fleetCreate", fn_fleet_create);
    export_fn(env, exports, "fleetDestroy", fn_fleet_destroy);
    export_fn(env, exports, "fleetIngestJson", fn_fleet_ingest_json);
    export_fn(env, exports, "fleetQueryJson", fn_fleet_query_json);
    export_fn(env, exports, "fleetRemoveSession", fn_fleet_remove_session);
    export_fn(env, exports, "quicSyncDeltaJson", fn_quic_sync_delta_json);
    export_fn(env, exports, "quicSyncDeltaJsonAsync", fn_quic_sync_delta_json_async);
    exports
}
