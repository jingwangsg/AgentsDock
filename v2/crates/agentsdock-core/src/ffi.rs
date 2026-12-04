use crate::engine::{AgentsDockEngine, EngineCommand, EngineCommandResult};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;

/// Opaque C-ABI handle exposed to macOS Swift (`AgentsDockCoreSwift`).
pub struct AdkEngineHandle {
    inner: AgentsDockEngine,
}

fn to_c_string(s: String) -> *mut c_char {
    CString::new(s)
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"nul byte in json"}"#).unwrap())
        .into_raw()
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_create(db_path: *const c_char) -> *mut AdkEngineHandle {
    if db_path.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(path_str) = CStr::from_ptr(db_path).to_str() else {
        return std::ptr::null_mut();
    };
    match AgentsDockEngine::new(path_str) {
        Ok(engine) => Box::into_raw(Box::new(AdkEngineHandle { inner: engine })),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_destroy(handle: *mut AdkEngineHandle) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_dispatch_json(
    handle: *mut AdkEngineHandle,
    command_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() || command_json.is_null() {
        return to_c_string(r#"{"ok":false,"error":"null handle or command","revision":0}"#.into());
    }
    let engine = &(*handle).inner;
    let cmd_str = match CStr::from_ptr(command_json).to_str() {
        Ok(s) => s,
        Err(e) => {
            return to_c_string(
                serde_json::to_string(&EngineCommandResult {
                    ok: false,
                    error: Some(format!("invalid utf8: {}", e)),
                    data: serde_json::Value::Null,
                    revision: engine.revision(),
                })
                .unwrap(),
            );
        }
    };
    let result = match serde_json::from_str::<EngineCommand>(cmd_str) {
        Ok(cmd) => engine.dispatch(cmd),
        Err(e) => EngineCommandResult {
            ok: false,
            error: Some(format!("invalid command json: {}", e)),
            data: serde_json::Value::Null,
            revision: engine.revision(),
        },
    };
    to_c_string(serde_json::to_string(&result).unwrap())
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_snapshot_json(handle: *mut AdkEngineHandle) -> *mut c_char {
    if handle.is_null() {
        return to_c_string(r#"{"error":"null handle"}"#.into());
    }
    let engine = &(*handle).inner;
    match engine.snapshot() {
        Ok(snap) => to_c_string(serde_json::to_string(&snap).unwrap()),
        Err(e) => to_c_string(serde_json::json!({ "error": e.to_string() }).to_string()),
    }
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_poll_notifications_json(
    handle: *mut AdkEngineHandle,
) -> *mut c_char {
    if handle.is_null() {
        return to_c_string("[]".into());
    }
    let engine = &(*handle).inner;
    let notes = engine.poll_notifications();
    to_c_string(serde_json::to_string(&notes).unwrap_or_else(|_| "[]".into()))
}

#[no_mangle]
pub unsafe extern "C" fn adk_engine_revision(handle: *const AdkEngineHandle) -> u64 {
    if handle.is_null() {
        return 0;
    }
    (*handle).inner.revision()
}

#[no_mangle]
pub unsafe extern "C" fn adk_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}
