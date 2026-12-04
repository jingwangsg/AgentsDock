use agentsdock_core::{AgentsDockEngine, EngineCommand, EngineCommandResult};
use jni::objects::{JClass, JString};
use jni::sys::jlong;
use jni::JNIEnv;

#[no_mangle]
pub extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeCreate(
    mut env: JNIEnv,
    _class: JClass,
    db_path: JString,
) -> jlong {
    let path: String = match env.get_string(&db_path) {
        Ok(s) => s.into(),
        Err(_) => return 0,
    };
    match AgentsDockEngine::new(&path) {
        Ok(engine) => Box::into_raw(Box::new(engine)) as jlong,
        Err(_) => 0,
    }
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeDestroy(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        drop(Box::from_raw(handle as *mut AgentsDockEngine));
    }
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeDispatchJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    command_json: JString<'local>,
) -> JString<'local> {
    if handle == 0 {
        return env
            .new_string(r#"{"ok":false,"error":"null native handle","revision":0}"#)
            .unwrap();
    }
    let engine = &*(handle as *const AgentsDockEngine);
    let cmd_str: String = match env.get_string(&command_json) {
        Ok(s) => s.into(),
        Err(e) => {
            return env
                .new_string(
                    serde_json::json!({"ok":false,"error":e.to_string(),"revision":engine.revision()})
                        .to_string(),
                )
                .unwrap();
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
    let out = serde_json::to_string(&result).unwrap();
    env.new_string(out).unwrap()
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeSnapshotJson<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    if handle == 0 {
        return env.new_string(r#"{"error":"null native handle"}"#).unwrap();
    }
    let engine = &*(handle as *const AgentsDockEngine);
    let out = match engine.snapshot() {
        Ok(snap) => serde_json::to_string(&snap).unwrap(),
        Err(e) => serde_json::json!({ "error": e.to_string() }).to_string(),
    };
    env.new_string(out).unwrap()
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativeRevision(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jlong {
    if handle == 0 {
        return 0;
    }
    let engine = &*(handle as *const AgentsDockEngine);
    engine.revision() as jlong
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_agentsdock_v2_core_NativeBridge_nativePollNotificationsJson<
    'local,
>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    if handle == 0 {
        return env.new_string("[]").unwrap();
    }
    let engine = &*(handle as *const AgentsDockEngine);
    let notes = engine.poll_notifications();
    env.new_string(serde_json::to_string(&notes).unwrap_or_else(|_| "[]".into()))
        .unwrap()
}
