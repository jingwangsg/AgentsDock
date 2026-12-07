use agentsdock_core::fleet::FleetAggregator;
use agentsdock_core::sync::{DualTransportClient, QuicPushStream};
use agentsdock_core::{AgentsDockEngine, EngineCommand, EngineCommandResult};
use agentsdock_proto::{ServerProfile, Session};
use jni::objects::{JClass, JObject, JString};
use jni::sys::jlong;
use jni::JNIEnv;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};

static NEXT_ID: AtomicI64 = AtomicI64::new(1);

fn engines() -> &'static Mutex<HashMap<i64, Arc<AgentsDockEngine>>> {
    static MAP: OnceLock<Mutex<HashMap<i64, Arc<AgentsDockEngine>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fleets() -> &'static Mutex<HashMap<i64, Arc<FleetAggregator>>> {
    static MAP: OnceLock<Mutex<HashMap<i64, Arc<FleetAggregator>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct CachedPushStream {
    stream: QuicPushStream,
    last_session_id: String,
}

fn push_streams() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<CachedPushStream>>>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<CachedPushStream>>>>>> =
        OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn quic_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("agentsdock-jni-quic")
            .build()
            .map_err(|e| format!("failed to build tokio runtime: {}", e))
    })
    .as_ref()
    .map_err(Clone::clone)
}

static SHARED_TRANSPORT: OnceLock<Result<DualTransportClient, String>> = OnceLock::new();
static QUIC_IDLE_REAPER: OnceLock<Mutex<Option<tokio::task::AbortHandle>>> = OnceLock::new();
const QUIC_RPC_IDLE_EVICT_SECS: u64 = 10;

fn quic_idle_reaper() -> &'static Mutex<Option<tokio::task::AbortHandle>> {
    QUIC_IDLE_REAPER.get_or_init(|| Mutex::new(None))
}

fn cancel_quic_idle_reaper() {
    if let Some(handle) = quic_idle_reaper().lock().take() {
        handle.abort();
    }
}

/// Arms a single one-shot timer to close pooled RPC-only QUIC sockets after brief inactivity.
/// Needed even in foreground because already-deployed older servers send 5s UDP keepalive PINGs
/// for as long as a pooled connection stays open; when no push streams exist, closing after 10s
/// stops all idle radio wakeups while still reusing the connection across multi-page delta syncs.
fn arm_quic_idle_reaper(rt: &'static tokio::runtime::Runtime) {
    let mut slot = quic_idle_reaper().lock();
    if let Some(old) = slot.take() {
        old.abort();
    }
    let handle = rt.spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(QUIC_RPC_IDLE_EVICT_SECS)).await;
        if push_streams().lock().is_empty() {
            if let Some(Ok(transport)) = SHARED_TRANSPORT.get() {
                transport.close_all_quic();
            }
        }
    });
    *slot = Some(handle.abort_handle());
}

fn shared_transport() -> Result<&'static DualTransportClient, String> {
    SHARED_TRANSPORT
        .get_or_init(|| {
            DualTransportClient::new()
                .map_err(|e| format!("failed to init DualTransportClient: {}", e))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Panic-free JString conversion across `extern "system"` FFI boundaries.
fn safe_jstring<'local>(env: &JNIEnv<'local>, text: impl AsRef<str>) -> JString<'local> {
    match env.new_string(text.as_ref()) {
        Ok(s) => s,
        Err(_) => JString::from(JObject::null()),
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("Rust panic in agentsdock-android-jni: {}", s)
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("Rust panic in agentsdock-android-jni: {}", s)
    } else {
        "Rust panic in agentsdock-android-jni".to_string()
    }
}

fn throw_runtime_exception(env: &mut JNIEnv<'_>, msg: &str) {
    if !env.exception_check().unwrap_or(false) {
        let _ = env.throw_new("java/lang/RuntimeException", msg);
    }
}

fn jni_guard<'local, R, F>(env: &mut JNIEnv<'local>, fallback: R, f: F) -> R
where
    F: FnOnce(&mut JNIEnv<'local>) -> R,
{
    match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(val) => val,
        Err(payload) => {
            let msg = panic_payload_message(payload);
            throw_runtime_exception(env, &msg);
            fallback
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeVersion<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        safe_jstring(env, "2.0.0-rust-jni-adk2")
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeCreate(
    mut env: JNIEnv,
    _class: JClass,
    db_path: JString,
) -> jlong {
    jni_guard(&mut env, 0, |env| {
        let path: String = match env.get_string(&db_path) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        match AgentsDockEngine::new(&path) {
            Ok(engine) => {
                let id = NEXT_ID.fetch_add(1, Ordering::AcqRel);
                engines().lock().insert(id, Arc::new(engine));
                id as jlong
            }
            Err(_) => 0,
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeDestroy(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    jni_guard(&mut env, (), |_| {
        engines().lock().remove(&handle);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeDispatchJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    command_json: JString<'local>,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let Some(engine) = engines().lock().get(&handle).cloned() else {
            return safe_jstring(
                env,
                r#"{"ok":false,"error":"null native handle","revision":0}"#,
            );
        };
        let cmd_str: String = match env.get_string(&command_json) {
            Ok(s) => s.into(),
            Err(e) => {
                return safe_jstring(
                    env,
                    serde_json::json!({"ok":false,"error":e.to_string(),"revision":engine.revision()})
                        .to_string(),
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
        let out = serde_json::to_string(&result).unwrap_or_else(|e| {
            serde_json::json!({"ok":false,"error":e.to_string(),"revision":0}).to_string()
        });
        safe_jstring(env, out)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeSnapshotJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let Some(engine) = engines().lock().get(&handle).cloned() else {
            return safe_jstring(env, r#"{"error":"null native handle"}"#);
        };
        let out = match engine.snapshot() {
            Ok(snap) => serde_json::to_string(&snap)
                .unwrap_or_else(|e| serde_json::json!({"error": e.to_string()}).to_string()),
            Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
        };
        safe_jstring(env, out)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeRevision(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jlong {
    jni_guard(&mut env, 0, |_| {
        let Some(engine) = engines().lock().get(&handle).cloned() else {
            return 0;
        };
        engine.revision() as jlong
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativePollNotificationsJson<
    'local,
>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let Some(engine) = engines().lock().get(&handle).cloned() else {
            return safe_jstring(env, "[]");
        };
        let notes = engine.poll_notifications();
        safe_jstring(
            env,
            serde_json::to_string(&notes).unwrap_or_else(|_| "[]".into()),
        )
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeFleetCreate(
    mut env: JNIEnv,
    _class: JClass,
) -> jlong {
    jni_guard(&mut env, 0, |_| {
        let id = NEXT_ID.fetch_add(1, Ordering::AcqRel);
        fleets().lock().insert(id, Arc::new(FleetAggregator::new()));
        id as jlong
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeFleetDestroy(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    jni_guard(&mut env, (), |_| {
        fleets().lock().remove(&handle);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeFleetRemoveSession(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    server_id: JString,
    session_id: JString,
) {
    jni_guard(&mut env, (), |env| {
        let Some(fleet) = fleets().lock().get(&handle).cloned() else {
            return;
        };
        let Ok(srv) = env.get_string(&server_id) else {
            return;
        };
        let Ok(sid) = env.get_string(&session_id) else {
            return;
        };
        let srv_s: String = srv.into();
        let sid_s: String = sid.into();
        fleet.remove_session(&srv_s, &sid_s);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeFleetIngestJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    server_id: JString<'local>,
    sessions_json: JString<'local>,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let Some(fleet) = fleets().lock().get(&handle).cloned() else {
            return safe_jstring(env, r#"{"error":"invalid fleet handle"}"#);
        };
        let sid: String = match env.get_string(&server_id) {
            Ok(s) => s.into(),
            Err(e) => {
                return safe_jstring(env, serde_json::json!({"error": e.to_string()}).to_string())
            }
        };
        let raw_sessions: String = match env.get_string(&sessions_json) {
            Ok(s) => s.into(),
            Err(e) => {
                return safe_jstring(env, serde_json::json!({"error": e.to_string()}).to_string())
            }
        };
        let sessions: Vec<Session> = match serde_json::from_str(&raw_sessions) {
            Ok(v) => v,
            Err(e) => {
                return safe_jstring(
                    env,
                    serde_json::json!({"error": format!("invalid sessions json: {}", e)})
                        .to_string(),
                );
            }
        };
        for s in &sessions {
            fleet.ingest_session(&sid, s);
        }
        let deltas = fleet.drain_dirty_batch(2000);
        let stats = fleet.stats();
        let out = serde_json::json!({
            "stats": stats,
            "deltas": deltas
        })
        .to_string();
        safe_jstring(env, out)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeFleetQueryJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    filter_json: JString<'local>,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let Some(fleet) = fleets().lock().get(&handle).cloned() else {
            return safe_jstring(env, r#"{"error":"invalid fleet handle","total":0,"items":[]}"#);
        };
        let raw_filter: String = env
            .get_string(&filter_json)
            .map(Into::into)
            .unwrap_or_else(|_| "{}".into());
        let parsed: serde_json::Value =
            serde_json::from_str(&raw_filter).unwrap_or(serde_json::json!({}));
        let filter_name = parsed
            .get("filter")
            .and_then(|v| v.as_str())
            .unwrap_or("all");
        let limit = parsed.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
        let items = fleet.query_filtered(filter_name, limit);
        let stats = fleet.stats();
        let out = serde_json::json!({
            "stats": stats,
            "total": stats.total_agents,
            "items": items
        })
        .to_string();
        safe_jstring(env, out)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeQuicSyncDeltaJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    profile_json: JString<'local>,
    client_lsn: jlong,
    cursors_json: JString<'local>,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let raw_profile: String = match env.get_string(&profile_json) {
            Ok(s) => s.into(),
            Err(e) => {
                return safe_jstring(
                    env,
                    serde_json::json!({"ok":false,"error":e.to_string()}).to_string(),
                )
            }
        };
        let raw_cursors: String = env
            .get_string(&cursors_json)
            .map(Into::into)
            .unwrap_or_else(|_| "[]".into());
        let profile: ServerProfile = match serde_json::from_str(&raw_profile) {
            Ok(p) => p,
            Err(e) => {
                return safe_jstring(
                    env,
                    serde_json::json!({"ok":false,"error":format!("invalid profile: {}", e)})
                        .to_string(),
                );
            }
        };
        let cursors: Vec<(String, i64)> = serde_json::from_str(&raw_cursors).unwrap_or_default();
        let Some(raw_q) = profile.quic_addr.clone().filter(|s| !s.trim().is_empty()) else {
            return safe_jstring(env, r#"{"ok":false,"error":"profile.quic_addr is required"}"#);
        };
        let rt = match quic_runtime() {
            Ok(r) => r,
            Err(e) => {
                return safe_jstring(env, serde_json::json!({"ok":false,"error":e}).to_string())
            }
        };
        let transport = match shared_transport() {
            Ok(t) => t,
            Err(e) => {
                return safe_jstring(env, serde_json::json!({"ok":false,"error":e}).to_string())
            }
        };
        let lsn = client_lsn.max(0) as u64;
        cancel_quic_idle_reaper();
        let res = rt.block_on(async {
            // Multi-address DNS resolution racing all IPv4/IPv6 SocketAddr candidates.
            let (_addr, batch) = transport
                .sync_quic_delta_any_addr(&profile, &raw_q, lsn, cursors)
                .await
                .map_err(|e| e.to_string())?;
            let has_more = batch.has_more;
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
            Ok::<(bool, serde_json::Value), String>((
                has_more,
                serde_json::json!({
                    "ok": true,
                    "server_global_lsn": batch.server_global_lsn,
                    "server_instance_id": server_instance_id,
                    "server_identity": server_identity,
                    "has_more": has_more,
                    "sessions": sessions,
                    "session_deletes": batch.session_deletes,
                    "deleted_session_ids": batch.session_deletes,
                    "events": events,
                    "health": health,
                    "metrics": metrics
                }),
            ))
        });

        let out = match res {
            Ok((has_more, val)) => {
                if !has_more {
                    arm_quic_idle_reaper(rt);
                }
                val.to_string()
            }
            Err(e) => {
                if transport.pooled_quic_count() > 0 {
                    arm_quic_idle_reaper(rt);
                }
                serde_json::json!({"ok": false, "error": e.to_string()}).to_string()
            }
        };
        safe_jstring(env, out)
    })
}

/// Immediately closes all pooled QUIC connections, UDP endpoints, and cached push streams when
/// Android backgrounds the activity so no background radio or CPU wakeups occur.
#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeSuspendTransport(
    mut env: JNIEnv,
    _class: JClass,
) -> jlong {
    jni_guard(&mut env, 0, |_| {
        cancel_quic_idle_reaper();
        let dropped_streams = {
            let mut map = push_streams().lock();
            let count = map.len();
            map.clear();
            count
        };
        let mut closed = dropped_streams;
        if let Some(Ok(transport)) = SHARED_TRANSPORT.get() {
            closed += transport.close_all_quic();
        }
        let live_engines: Vec<Arc<AgentsDockEngine>> = engines().lock().values().cloned().collect();
        for engine in live_engines {
            closed += engine.suspend_transport();
        }
        closed as jlong
    })
}

/// Waits for the next real-time `PushEvent` on a persistent per-profile ADK2 QUIC push stream
/// multiplexed over the pooled QUIC connection. Returns immediately (<5ms) on any server push,
/// or `{"ok":true,"timeout":true}` after `timeout_ms` while keeping the stream open in Rust.
#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeWaitQuicPushEventJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    profile_json: JString<'local>,
    session_id: JString<'local>,
    timeout_ms: jlong,
) -> JString<'local> {
    jni_guard(&mut env, JString::from(JObject::null()), |env| {
        let raw_profile: String = match env.get_string(&profile_json) {
            Ok(s) => s.into(),
            Err(e) => {
                return safe_jstring(
                    env,
                    serde_json::json!({"ok":false,"error":e.to_string()}).to_string(),
                );
            }
        };
        let sid: String = env
            .get_string(&session_id)
            .map(Into::into)
            .unwrap_or_default();
        let profile: ServerProfile = match serde_json::from_str(&raw_profile) {
            Ok(p) => p,
            Err(e) => {
                return safe_jstring(
                    env,
                    serde_json::json!({"ok":false,"error":format!("invalid profile: {}", e)})
                        .to_string(),
                );
            }
        };
        let Some(raw_q) = profile.quic_addr.clone().filter(|s| !s.trim().is_empty()) else {
            return safe_jstring(env, r#"{"ok":false,"error":"profile.quic_addr is required"}"#);
        };
        let rt = match quic_runtime() {
            Ok(r) => r,
            Err(e) => {
                return safe_jstring(env, serde_json::json!({"ok":false,"error":e}).to_string())
            }
        };
        let transport = match shared_transport() {
            Ok(t) => t,
            Err(e) => {
                return safe_jstring(env, serde_json::json!({"ok":false,"error":e}).to_string())
            }
        };

        let token_hash = agentsdock_core::engine::sha256_hex(profile.access_token.as_bytes());
        let key = format!(
            "{}|{}|{}|{}",
            profile.id,
            raw_q,
            profile.cert_fingerprint_sha256.as_deref().unwrap_or(""),
            token_hash
        );
        let slot = {
            let mut map = push_streams().lock();
            if map.len() > 16 {
                map.retain(|k, _| k == &key);
            }
            map.entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
                .clone()
        };
        let wait_ms = timeout_ms.clamp(250, 30_000) as u64;
        let res = rt.block_on(async move {
            let mut guard = slot.lock().await;
            if guard.is_none() {
                let filter = if sid.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![sid.clone()]
                };
                let (_addr, stream) = transport
                    .open_quic_push_stream_any_addr(&profile, &raw_q, filter, true, 0)
                    .await
                    .map_err(|e| e.to_string())?;
                *guard = Some(CachedPushStream {
                    stream,
                    last_session_id: sid.clone(),
                });
            }
            let cached = guard.as_mut().unwrap();
            if cached.last_session_id != sid {
                let filter = if sid.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![sid.clone()]
                };
                if let Err(e) = cached.stream.update_filter(filter, true).await {
                    *guard = None;
                    return Err(e.to_string());
                }
                cached.last_session_id = sid;
            }
            match tokio::time::timeout(
                std::time::Duration::from_millis(wait_ms),
                cached.stream.recv(),
            )
            .await
            {
                Ok(Ok(Some(ev))) => Ok::<serde_json::Value, String>(serde_json::json!({
                    "ok": true,
                    "timeout": false,
                    "kind": ev.kind,
                    "server_global_lsn": ev.server_global_lsn,
                    "session_id": ev.session_id,
                })),
                Ok(Ok(None)) => {
                    *guard = None;
                    Err("QUIC push stream closed by server".into())
                }
                Ok(Err(e)) => {
                    *guard = None;
                    Err(e.to_string())
                }
                Err(_) => Ok(serde_json::json!({
                    "ok": true,
                    "timeout": true,
                })),
            }
        });
        let out = match res {
            Ok(val) => val.to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e}).to_string(),
        };
        safe_jstring(env, out)
    })
}
