//! Agent Canvas API (`E-01`): per-session `.canvas.tsx` storage, in-process Oxc TSX compilation
//! (with optional Node/`tsc` strict typechecking) and content-hash caching, optimistic source
//! editing, 4 MiB UI state, comment threads with native side-chat activity, turn-rewind snapshotting,
//! and bundled runtime asset serving.

use crate::side_chat::{carrier_descriptor_for_session, upsert_step, CarrierDescriptor, SideChatDispatch, SideChatService, SideChatTarget, MAX_ATTACHMENT_FILES, SIDE_CHAT_TIMEOUT_SECS};
use crate::store::ServerStore;
use crate::surfaces_folders::{check_auth, default_state_dir, json_error, load_all_events_asc, sanitize_segment};
use axum::{
    extract::{DefaultBodyLimit, Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, ImportDeclarationSpecifier,
    ImportOrExportKind, ModuleExportName, Statement,
};
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType};
use oxc_transformer::{JsxOptions, JsxRuntime, TransformOptions, Transformer};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};
use tokio::task::AbortHandle;
use uuid::Uuid;

pub const CANVAS_SUFFIX: &str = ".canvas.tsx";
pub const STATE_SUFFIX: &str = ".canvas.data.json";
pub const COMMENTS_SUFFIX: &str = ".canvas.comments.json";
pub const BUILD_CACHE_PREFIX: &str = ".";
pub const BUILD_CACHE_SUFFIX: &str = ".canvas.build.json";
pub const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_COMMENTS_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_COMMENT_CHARS: usize = 8_000;
pub const MAX_REPLY_CHARS: usize = 20_000;
const MAX_CHECKPOINTS_PER_SESSION: usize = 64;

const RUNTIME_FILES: &[&str] = &[
    "AUTHORING.md", "compile.cjs", "katex.js", "markdown.js",
    "modules.json", "sdk.d.ts", "shell.html", "usage-bar.js", "vendor.js",
];
const EMBEDDED_RUNTIME_FILES: &[&str] = &[
    "AUTHORING.md", "katex.js", "markdown.js", "modules.json",
    "sdk.d.ts", "shell.html", "usage-bar.js", "vendor.js", "vendor.js.LEGAL.txt",
];
const VENDOR_SCRIPTS: &[&str] = &["vendor.js", "usage-bar.js", "katex.js", "markdown.js"];
const AGENT_FILES: &[&str] = &["AUTHORING.md", "sdk.d.ts"];

const EMBEDDED_VENDOR_JS: &[u8] = include_bytes!("../../../../server/canvas_runtime/vendor.js");
const EMBEDDED_USAGE_BAR_JS: &[u8] = include_bytes!("../../../../server/canvas_runtime/usage-bar.js");
const EMBEDDED_KATEX_JS: &[u8] = include_bytes!("../../../../server/canvas_runtime/katex.js");
const EMBEDDED_MARKDOWN_JS: &[u8] = include_bytes!("../../../../server/canvas_runtime/markdown.js");
const EMBEDDED_SHELL_HTML: &[u8] = include_bytes!("../../../../server/canvas_runtime/shell.html");
const EMBEDDED_VENDOR_LEGAL_TXT: &[u8] = include_bytes!("../../../../server/canvas_runtime/vendor.js.LEGAL.txt");
const EMBEDDED_AUTHORING_MD: &[u8] = include_bytes!("../../../../server/canvas_runtime/AUTHORING.md");
const EMBEDDED_SDK_DTS: &[u8] = include_bytes!("../../../../server/canvas_runtime/sdk.d.ts");
const EMBEDDED_MODULES_JSON: &[u8] = include_bytes!("../../../../server/canvas_runtime/modules.json");

fn embedded_runtime_asset(name: &str) -> Option<&'static [u8]> {
    match name {
        "vendor.js" => Some(EMBEDDED_VENDOR_JS),
        "usage-bar.js" => Some(EMBEDDED_USAGE_BAR_JS),
        "katex.js" => Some(EMBEDDED_KATEX_JS),
        "markdown.js" => Some(EMBEDDED_MARKDOWN_JS),
        "shell.html" => Some(EMBEDDED_SHELL_HTML),
        "vendor.js.LEGAL.txt" => Some(EMBEDDED_VENDOR_LEGAL_TXT),
        "AUTHORING.md" => Some(EMBEDDED_AUTHORING_MD),
        "sdk.d.ts" => Some(EMBEDDED_SDK_DTS),
        "modules.json" => Some(EMBEDDED_MODULES_JSON),
        _ => None,
    }
}

fn read_runtime_asset(runtime_dir: Option<&Path>, name: &str) -> Option<Vec<u8>> {
    runtime_dir
        .and_then(|rd| fs::read(rd.join(name)).ok())
        .or_else(|| embedded_runtime_asset(name).map(|b| b.to_vec()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanvasSummary { pub name: String, pub path: String, pub revision: u64, pub size: u64, pub updated_at: String }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanvasCapability {
    pub available: bool, pub version: u32, pub runtime_version: Option<String>, pub comments: bool,
    #[serde(default)] pub comment_options: bool,
    pub source_edit: bool, pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasRecord {
    pub name: String, pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub javascript: String, pub diagnostics: Option<String>, pub runtime_version: Option<String>,
    pub revision: u64, pub size: u64, pub updated_at: String, pub state: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CanvasRestoreReport { pub restored: Vec<String>, pub removed: Vec<String> }

pub type SideChatCommentHook = Arc<dyn Fn(&str, &str, &str, &str) -> Result<Value, (StatusCode, String)> + Send + Sync>;

#[derive(Default)]
struct CommentRuns {
    active: HashMap<String, (String, AbortHandle)>,
    // Only editors wait for one another. Never hold the comments file lock across a provider call.
    edits: Arc<AsyncMutex<()>>,
}

pub struct CanvasService {
    pub store: Arc<ServerStore>, pub state_dir: PathBuf, pub runtime_dir: Option<PathBuf>,
    side_chats: Arc<SideChatService>,
    comment_locks: Mutex<HashMap<PathBuf, Arc<AsyncMutex<CommentRuns>>>>,
    broadcast_tx: broadcast::Sender<Value>, side_chat_hook: Mutex<Option<SideChatCommentHook>>,
    #[cfg(test)]
    test_catalog: Option<Value>,
}

impl CanvasService {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf, runtime_dir: Option<PathBuf>) -> Self {
        let side_chats = Arc::new(SideChatService::from_store(store).expect("open side chat store"));
        Self::with_side_chats(side_chats, state_dir, runtime_dir)
    }
    fn with_side_chats(side_chats: Arc<SideChatService>, state_dir: PathBuf, runtime_dir: Option<PathBuf>) -> Self {
        let (broadcast_tx, _) = broadcast::channel(256);
        Self {
            store: side_chats.store.clone(), side_chats, state_dir, runtime_dir, comment_locks: Mutex::new(HashMap::new()), broadcast_tx, side_chat_hook: Mutex::new(None),
            #[cfg(test)]
            test_catalog: None,
        }
    }
    async fn comment_catalog(&self) -> Result<Value, Response> {
        #[cfg(test)]
        if let Some(catalog) = &self.test_catalog { return Ok(catalog.clone()); }
        // Use the picker's cache, including its usable entries while another provider refreshes.
        let bytes = crate::runtime_catalog::get_runtime_catalog_bytes(false, false).await;
        serde_json::from_slice(&bytes).map_err(|_| json_error(StatusCode::SERVICE_UNAVAILABLE, "The model catalog is unavailable."))
    }
    pub fn from_store(store: Arc<ServerStore>) -> Self { let d = default_state_dir(&store); Self::new(store, d, discover_runtime_dir()) }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> { self.broadcast_tx.subscribe() }
    pub fn set_side_chat_hook(&self, hook: Option<SideChatCommentHook>) { *self.side_chat_hook.lock() = hook; }
    fn emit_comments_updated(&self, session_id: &str) {
        let _ = self.broadcast_tx.send(json!({ "type": "canvas_comments_updated", "session_id": session_id }));
        self.store.broadcast_ephemeral_event(session_id, agentsdock_proto::Event {
            event_type: "canvas_comments_updated".into(), ..Default::default()
        });
    }
    fn comment_lock(&self, path: &Path) -> Arc<AsyncMutex<CommentRuns>> { self.comment_locks.lock().entry(path.to_path_buf()).or_default().clone() }
    fn auth_session_dir(&self, headers: &HeaderMap, session_id: &str) -> Result<PathBuf, Response> {
        check_auth(&self.store, headers)?;
        match self.store.get_session(session_id) {
            Ok(Some(_)) => canvas_dir_for_session(&self.state_dir, session_id).map_err(|e| json_error(StatusCode::BAD_REQUEST, e.to_string())),
            Ok(None) => Err(json_error(StatusCode::NOT_FOUND, "session not found")),
            Err(e) => Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        }
    }
    fn auth_canvas(&self, headers: &HeaderMap, session_id: &str, name: &str) -> Result<PathBuf, Response> {
        let dir = self.auth_session_dir(headers, session_id)?;
        let path = canvas_file_path(&dir, name).map_err(|e| json_error(StatusCode::BAD_REQUEST, e.to_string()))?;
        if !path.is_file() { return Err(json_error(StatusCode::NOT_FOUND, "canvas not found")); }
        Ok(path)
    }
}

pub fn discover_runtime_dir() -> Option<PathBuf> {
    let mut c = Vec::new();
    if let Ok(e) = std::env::var("AGENTSDOCK_CANVAS_RUNTIME_DIR") { c.push(PathBuf::from(e.trim())); }
    if let Ok(d) = std::env::current_dir() { c.push(d.join("server/canvas_runtime")); c.push(d.join("canvas_runtime")); }
    if let Some(p) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        for anc in p.ancestors().take(5) {
            c.push(anc.join("canvas_runtime"));
            c.push(anc.join("server/canvas_runtime"));
        }
    }
    c.into_iter().find(|p| p.is_dir())
}

fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_canvas_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 120 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')) && !s.contains("..")
}

fn valid_tag(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 40 && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub fn canvas_dir_for_session(state_dir: &Path, session_id: &str) -> anyhow::Result<PathBuf> {
    if !valid_id(session_id) { anyhow::bail!("invalid session id"); }
    Ok(state_dir.join("canvases").join(session_id))
}

fn canvas_file_path(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    if !valid_canvas_name(name) { anyhow::bail!("invalid canvas name"); }
    Ok(dir.join(format!("{name}{CANVAS_SUFFIX}")))
}

fn strip_canvas_name(path: &Path) -> String {
    let f = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    f.strip_suffix(CANVAS_SUFFIX).unwrap_or(f).to_string()
}

fn sidecar_path(canvas_path: &Path, prefix: &str, suffix: &str) -> PathBuf {
    canvas_path.with_file_name(format!("{prefix}{}{suffix}", strip_canvas_name(canvas_path)))
}

fn atomic_replace(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() { fs::create_dir_all(parent)?; }
    let tmp = target.with_file_name(format!(".{}.tmp-{}", target.file_name().and_then(|s| s.to_str()).unwrap_or("file"), Uuid::new_v4().simple()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, target)
}

pub fn provision_session_canvas_dir(state_dir: &Path, session_id: &str) -> anyhow::Result<PathBuf> {
    provision_session_canvas_dir_with_runtime(state_dir, session_id, discover_runtime_dir().as_deref())
}

pub fn provision_session_canvas_dir_with_runtime(state_dir: &Path, session_id: &str, runtime_dir: Option<&Path>) -> anyhow::Result<PathBuf> {
    let dir = canvas_dir_for_session(state_dir, session_id)?;
    fs::create_dir_all(&dir)?;
    for &fname in AGENT_FILES {
        let Some(data) = read_runtime_asset(runtime_dir, fname) else { continue };
        let target = dir.join(fname);
        if fs::read(&target).ok().as_deref() != Some(data.as_slice()) { atomic_replace(&target, &data)?; }
    }
    Ok(dir)
}

fn shell_quote_path(path: &str) -> String {
    if !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b':' | b'@'))
    {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\"'\"'"))
    }
}

pub fn canvas_check_command() -> String {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(ToString::to_string))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "agentsdock-server-rs".to_string());
    format!("{} canvas check", shell_quote_path(&bin))
}

/// System/developer prompt section telling an agent where and how to author a Canvas.
///
/// `directory_label` (e.g. `"$AGENTSDOCK_CANVAS_DIR"`) replaces the literal per-chat path so a
/// system prompt stays byte-identical across chats (Claude prompt-cache stability); callers using
/// a label must export that variable to the agent process.
pub fn prompt_section(state_dir: &Path, session_id: &str, directory_label: Option<&str>) -> String {
    let cap = capability(discover_runtime_dir().as_deref());
    if !cap.available {
        return format!(
            "## Canvas\n\
             Canvas is unavailable on this server: {} \
             If the user asks for a Canvas, tell them it is unavailable and why before offering another format.",
            cap.message
        );
    }
    let provisioned = match provision_session_canvas_dir(state_dir, session_id) {
        Ok(dir) => dir,
        Err(err) => {
            return format!(
                "## Canvas\n\
                 Canvas is unavailable for this chat: {err} \
                 If the user asks for a Canvas, tell them it is unavailable and why before offering another format."
            );
        }
    };
    let dir_str = directory_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| provisioned.to_string_lossy().into_owned());
    let dir_trimmed = dir_str.trim_end_matches('/');
    let authoring = format!("{dir_trimmed}/AUTHORING.md");
    let sdk = format!("{dir_trimmed}/sdk.d.ts");
    let check = canvas_check_command();
    format!(
        "## Canvas\n\
         This chat has a managed Canvas directory: {dir_trimmed}\n\
         A Canvas is one standalone `<name>.canvas.tsx` interactive technical report that the user views beside the chat: \
         it holds the full text, as a written report does, with prose in the SDK's Markdown component and the key numbers \
         in one summary table; it is not a dashboard that links to the text elsewhere. \
         Create one only when the artifact itself is the deliverable (reports, tutorials, comparisons). \
         Before writing or editing a Canvas, read {authoring} and the SDK declarations at {sdk}. \
         Import only from `@zed/canvas`, default-export the component, and embed the data directly. \
         After saving and after every later change, run `{check} {dir_trimmed}/<name>.canvas.tsx`: it compiles the Canvas and \
         runs its code once to render it. Fix every reported error and hand over the link only when it reports none. \
         Name the file after what it shows (`training_loss_comparison`, not `canvas2`) and keep editing it for the same report. \
         Finish with a short conclusion and a Markdown link to the absolute .canvas.tsx path whose text is the report's title \
         (the app lists each Canvas by that text); do not paste the report into the chat."
    )
}

/// Compile and (when `canvas_runtime/check.cjs` + `node` are available) render-check one `.canvas.tsx` file.
pub fn check_canvas_file(path: &Path, runtime_dir: Option<&Path>) -> (i32, String, String) {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if !fname.ends_with(CANVAS_SUFFIX) {
        return (2, String::new(), format!("error: {} must end with {CANVAS_SUFFIX}", path.display()));
    }
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return (2, String::new(), format!("error: {e}")),
    };
    if meta.len() as usize > MAX_SOURCE_BYTES {
        return (1, format!("Canvas source is larger than {} MiB", MAX_SOURCE_BYTES / (1024 * 1024)), String::new());
    }
    let source = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => return (2, String::new(), format!("error: {e}")),
    };

    // Prefer Node's full compile.cjs + check.cjs render verification when available.
    if let Some(rd) = runtime_dir {
        let compiler = rd.join("compile.cjs");
        let checker = rd.join("check.cjs");
        if compiler.is_file() && checker.is_file() {
            if let Ok(stdin_file) = fs::File::open(path) {
                let mut cmd = Command::new("node");
                cmd.arg(&compiler)
                    .arg("--check")
                    .args(VENDOR_SCRIPTS)
                    .env_remove("NODE_OPTIONS")
                    .env_remove("NODE_PATH")
                    .stdin(Stdio::from(stdin_file));
                if let Ok(out) = cmd.output() {
                    if !out.status.success() {
                        let diag = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let fallback = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        let msg = if !diag.is_empty() { diag } else if !fallback.is_empty() { fallback } else { "Canvas check failed.".into() };
                        return (1, msg, String::new());
                    }
                    if let Ok(report) = serde_json::from_slice::<Value>(&out.stdout) {
                        let js_bytes = report.get("javascript_bytes").and_then(Value::as_u64).unwrap_or(0);
                        let findings = report.get("findings").and_then(Value::as_array).cloned().unwrap_or_default();
                        let notes = report.get("notes").and_then(Value::as_array).cloned().unwrap_or_default();
                        let errors = findings.iter().filter(|f| f.get("level").and_then(Value::as_str) == Some("error")).count();
                        let warnings = findings.len().saturating_sub(errors);
                        let compiled = format!("{fname} compiled ({js_bytes} bytes of JavaScript)");
                        let mut lines = Vec::new();
                        if errors > 0 {
                            lines.push(format!("FAILED: {compiled}, but it does not render as written: {errors} error(s), {warnings} warning(s)."));
                        } else if warnings > 0 {
                            lines.push(format!("OK: {compiled}. {warnings} warning(s):"));
                        } else {
                            lines.push(format!("OK: {compiled}."));
                        }
                        for f in &findings {
                            let lvl = f.get("level").and_then(Value::as_str).unwrap_or("error");
                            let rule = f.get("rule").and_then(Value::as_str).unwrap_or("check");
                            let place = f.get("place").and_then(Value::as_str).unwrap_or("");
                            let msg = f.get("message").and_then(Value::as_str).unwrap_or("");
                            if place.is_empty() {
                                lines.push(format!("{lvl} [{rule}] {msg}"));
                            } else {
                                lines.push(format!("{lvl} [{rule}] {place}: {msg}"));
                            }
                        }
                        for n in &notes {
                            if let Some(txt) = n.as_str() {
                                lines.push(format!("note: {txt}"));
                            }
                        }
                        return (if errors > 0 { 1 } else { 0 }, lines.join("\n"), String::new());
                    }
                }
            }
        }
    }

    // Fallback: in-process pure-Rust Oxc compilation check.
    match compile_canvas_oxc(&source, runtime_dir) {
        Ok(js) => {
            let msg = format!(
                "OK: {fname} compiled ({} bytes of JavaScript).\n\
                 note: not rendered: the render check is not available on this server (canvas_runtime/check.cjs or node is missing); only compiling was checked",
                js.len()
            );
            (0, msg, String::new())
        }
        Err(diag) => (1, diag, String::new()),
    }
}

pub fn run_canvas_check_cli(args: &[String]) -> i32 {
    if args.len() != 2 || args[0] != "check" {
        eprintln!("usage: agentsdock-server-rs canvas check <file.canvas.tsx>");
        return 2;
    }
    let rd = discover_runtime_dir();
    let (code, stdout, stderr) = check_canvas_file(Path::new(&args[1]), rd.as_deref());
    if !stdout.is_empty() {
        println!("{stdout}");
    }
    if !stderr.is_empty() {
        eprintln!("{stderr}");
    }
    code
}

fn checkpoints_root(state_dir: &Path, session_id: &str) -> PathBuf { state_dir.join("sessions").join(sanitize_segment(session_id)).join("code_diffs/canvases") }

pub fn snapshot_session_canvases(state_dir: &Path, session_id: &str, run_id: &str) -> anyhow::Result<()> {
    let Ok(src_dir) = canvas_dir_for_session(state_dir, session_id) else { return Ok(()); };
    let sources: Vec<PathBuf> = fs::read_dir(&src_dir).ok().into_iter().flatten().filter_map(Result::ok).map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|s| s.to_str()).is_some_and(|n| n.ends_with(CANVAS_SUFFIX))).collect();
    let root = checkpoints_root(state_dir, session_id);
    if sources.is_empty() && !root.is_dir() { return Ok(()); }
    fs::create_dir_all(&root)?;
    let (target, staging) = (root.join(sanitize_segment(run_id)), root.join(format!(".{}-{}.tmp", sanitize_segment(run_id), Uuid::new_v4().simple())));
    fs::create_dir_all(&staging)?;
    for src in &sources { if let Some(name) = src.file_name() { fs::copy(src, staging.join(name))?; } }
    if target.is_dir() { let _ = fs::remove_dir_all(&target); }
    fs::rename(&staging, &target)?;
    let mut snaps: Vec<(u128, PathBuf)> = fs::read_dir(&root)?.filter_map(Result::ok).map(|e| e.path())
        .filter(|p| p.is_dir() && !p.file_name().and_then(|s| s.to_str()).unwrap_or("").starts_with('.'))
        .map(|p| (mtime_ns(&p).unwrap_or(0), p)).collect();
    snaps.sort_by_key(|(ts, _)| *ts);
    for (_, stale) in snaps.iter().take(snaps.len().saturating_sub(MAX_CHECKPOINTS_PER_SESSION)) { let _ = fs::remove_dir_all(stale); }
    Ok(())
}

pub fn restore_session_canvases(state_dir: &Path, session_id: &str, kept_run_ids: &[String], removed_run_ids: &[String]) -> anyhow::Result<CanvasRestoreReport> {
    let root = checkpoints_root(state_dir, session_id);
    let snapshot = kept_run_ids.iter().rev().map(|id| root.join(sanitize_segment(id))).find(|p| p.is_dir());
    if snapshot.is_none() && !removed_run_ids.iter().any(|id| root.join(sanitize_segment(id)).is_dir()) { return Ok(CanvasRestoreReport::default()); }
    let mut wanted: HashMap<String, PathBuf> = HashMap::new();
    if let Some(snap_dir) = &snapshot {
        for p in fs::read_dir(snap_dir)?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_file()) {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()).filter(|n| n.ends_with(CANVAS_SUFFIX)) { wanted.insert(name.to_string(), p); }
        }
    }
    let dir = canvas_dir_for_session(state_dir, session_id)?;
    let mut report = CanvasRestoreReport::default();
    if dir.is_dir() {
        for p in fs::read_dir(&dir)?.filter_map(Result::ok).map(|e| e.path()) {
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else { continue };
            if !p.is_file() || !fname.ends_with(CANVAS_SUFFIX) || wanted.contains_key(fname) { continue; }
            for stale in [p.clone(), sidecar_path(&p, "", STATE_SUFFIX), sidecar_path(&p, BUILD_CACHE_PREFIX, BUILD_CACHE_SUFFIX), sidecar_path(&p, "", COMMENTS_SUFFIX)] { let _ = fs::remove_file(stale); }
            report.removed.push(strip_canvas_name(&p));
        }
    }
    for (fname, src) in wanted {
        let (target, data) = (dir.join(&fname), fs::read(&src)?);
        if fs::read(&target).ok().as_deref() != Some(data.as_slice()) { atomic_replace(&target, &data)?; report.restored.push(strip_canvas_name(&target)); }
    }
    Ok(report)
}

fn mtime_ns(path: &Path) -> std::io::Result<u128> { Ok(fs::metadata(path)?.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()) }
fn format_mtime(st: SystemTime) -> String { DateTime::<Utc>::from(st).format("%Y-%m-%dT%H:%M:%SZ").to_string() }

const CAPABILITY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const OXC_COMPILER_TAG: &str = "oxc-v1";
const NODE_COMPILER_TAG: &str = "node-tsc-v1";

pub fn runtime_version(runtime_dir: Option<&Path>) -> Option<String> {
    static VER_CACHE: std::sync::OnceLock<parking_lot::RwLock<HashMap<Option<PathBuf>, (std::time::Instant, Option<String>)>>> = std::sync::OnceLock::new();
    let key = runtime_dir.map(Path::to_path_buf);
    let lock = VER_CACHE.get_or_init(|| parking_lot::RwLock::new(HashMap::new()));
    if let Some((at, ver)) = lock.read().get(&key) {
        if at.elapsed() < CAPABILITY_CACHE_TTL {
            return ver.clone();
        }
    }
    let from_disk = runtime_dir.and_then(|rd| {
        let mut h = Sha256::new();
        for &name in RUNTIME_FILES {
            h.update(name.as_bytes());
            h.update(&fs::read(rd.join(name)).ok()?);
        }
        Some(hex::encode(h.finalize()))
    });
    let computed = from_disk.or_else(|| {
        let mut h = Sha256::new();
        for &name in EMBEDDED_RUNTIME_FILES {
            h.update(name.as_bytes());
            h.update(&read_runtime_asset(runtime_dir, name)?);
        }
        Some(hex::encode(h.finalize()))
    });
    lock.write().insert(key, (std::time::Instant::now(), computed.clone()));
    computed
}

pub fn capability(runtime_dir: Option<&Path>) -> CanvasCapability {
    static CAP_CACHE: std::sync::OnceLock<parking_lot::RwLock<HashMap<Option<PathBuf>, (std::time::Instant, CanvasCapability)>>> = std::sync::OnceLock::new();
    let key = runtime_dir.map(Path::to_path_buf);
    let lock = CAP_CACHE.get_or_init(|| parking_lot::RwLock::new(HashMap::new()));
    if let Some((at, cap)) = lock.read().get(&key) {
        if at.elapsed() < CAPABILITY_CACHE_TTL {
            return cap.clone();
        }
    }
    let ver = runtime_version(runtime_dir);
    let cap = CanvasCapability {
        available: ver.is_some(),
        version: 1,
        runtime_version: ver,
        comments: true,
        comment_options: true,
        source_edit: true,
        message: "Agents can author .canvas.tsx reports; clients render them beside the chat.".to_string(),
    };
    lock.write().insert(key, (std::time::Instant::now(), cap.clone()));
    cap
}

fn load_sdk_exports(runtime_dir: Option<&Path>) -> Option<HashSet<String>> {
    static MOD_CACHE: std::sync::OnceLock<parking_lot::RwLock<HashMap<Option<PathBuf>, Option<HashSet<String>>>>> = std::sync::OnceLock::new();
    let key = runtime_dir.map(Path::to_path_buf);
    let lock = MOD_CACHE.get_or_init(|| parking_lot::RwLock::new(HashMap::new()));
    if let Some(cached) = lock.read().get(&key) {
        return cached.clone();
    }
    let parsed = read_runtime_asset(runtime_dir, "modules.json")
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("@zed/canvas")?.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect::<HashSet<String>>()
        });
    lock.write().insert(key, parsed.clone());
    parsed
}

fn format_oxc_diag(source: &str, offset: Option<usize>, message: &str) -> String {
    if let Some(off) = offset {
        let mut idx = off.min(source.len());
        while idx > 0 && !source.is_char_boundary(idx) {
            idx -= 1;
        }
        let prefix = &source[..idx];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix.rsplit('\n').next().map(|s| s.chars().count()).unwrap_or(0) + 1;
        format!("L{line}:{col} {message}")
    } else {
        message.to_string()
    }
}

fn string_lit_text(lit: &oxc_ast::ast::StringLiteral<'_>) -> String {
    lit.value
        .as_str()
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{:?}", lit.value))
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                collect_binding_names(elem, out);
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_names(&assign.left, out);
        }
    }
}

fn wrap_esm_to_canvas_iife(esm_js: &str, runtime_dir: Option<&Path>) -> Result<String, String> {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, esm_js, SourceType::mjs()).parse();
    if parsed.fatal_error || parsed.diagnostics.has_errors() {
        let msgs: Vec<String> = parsed
            .diagnostics
            .errors()
            .map(|d| format_oxc_diag(esm_js, d.labels.first().map(|l| l.offset() as usize), &d.message))
            .collect();
        return Err(format!("Canvas codegen parse error:\n{}", msgs.join("\n")));
    }

    let sdk_exports = load_sdk_exports(runtime_dir);
    let mut out = String::with_capacity(esm_js.len() + 256);
    out.push_str("var CanvasModule = (() => {\n\"use strict\";\n");

    let mut default_expr: Option<String> = None;
    let mut named_exports: Vec<(String, String)> = Vec::new();
    let mut mod_idx: usize = 0;

    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                let raw_spec = string_lit_text(&imp.source);
                let norm_spec = if raw_spec == "react/jsx-dev-runtime" {
                    "react/jsx-runtime"
                } else {
                    raw_spec.as_str()
                };
                if !matches!(norm_spec, "@zed/canvas" | "react/jsx-runtime" | "react") {
                    return Err(format!(
                        "Unsupported Canvas import: {raw_spec}. Import only from @zed/canvas."
                    ));
                }
                let Some(specs) = &imp.specifiers else { continue };
                if specs.is_empty() {
                    continue;
                }
                let mod_var = format!("__canvas_mod_{mod_idx}");
                mod_idx += 1;
                let spec_json = serde_json::to_string(norm_spec).unwrap_or_else(|_| "\"@zed/canvas\"".into());
                out.push_str(&format!("const {mod_var} = globalThis.__zedCanvasModules[{spec_json}];\n"));

                let mut named_bindings: Vec<String> = Vec::new();
                for sp in specs {
                    match sp {
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                            out.push_str(&format!("const {} = {mod_var};\n", ns.local.name));
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                            out.push_str(&format!(
                                "const {} = ({mod_var} && \"default\" in {mod_var}) ? {mod_var}.default : {mod_var};\n",
                                def.local.name
                            ));
                        }
                        ImportDeclarationSpecifier::ImportSpecifier(named) => {
                            let imported_name = named.imported.name();
                            if norm_spec == "@zed/canvas" {
                                if let Some(ref allowed) = sdk_exports {
                                    if !allowed.contains(imported_name.as_str()) {
                                        return Err(format!(
                                            "Unsupported @zed/canvas export: {imported_name}."
                                        ));
                                    }
                                }
                            }
                            let local_name = named.local.name.as_str();
                            match &named.imported {
                                ModuleExportName::IdentifierName(id) if id.name.as_str() == local_name => {
                                    named_bindings.push(local_name.to_string());
                                }
                                ModuleExportName::IdentifierName(id) => {
                                    named_bindings.push(format!("{}: {local_name}", id.name));
                                }
                                ModuleExportName::IdentifierReference(id) if id.name.as_str() == local_name => {
                                    named_bindings.push(local_name.to_string());
                                }
                                ModuleExportName::IdentifierReference(id) => {
                                    named_bindings.push(format!("{}: {local_name}", id.name));
                                }
                                ModuleExportName::StringLiteral(s) => {
                                    let key = serde_json::to_string(&string_lit_text(s)).unwrap_or_else(|_| "\"\"".into());
                                    named_bindings.push(format!("{key}: {local_name}"));
                                }
                            }
                        }
                    }
                }
                if !named_bindings.is_empty() {
                    out.push_str(&format!("const {{ {} }} = {mod_var};\n", named_bindings.join(", ")));
                }
            }
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                    let slice = &esm_js[func.span.start as usize..func.span.end as usize];
                    if let Some(id) = &func.id {
                        out.push_str(slice);
                        out.push('\n');
                        default_expr = Some(id.name.to_string());
                    } else {
                        out.push_str("const __canvas_default_export = (");
                        out.push_str(slice);
                        out.push_str(");\n");
                        default_expr = Some("__canvas_default_export".to_string());
                    }
                }
                ExportDefaultDeclarationKind::ClassDeclaration(cls) => {
                    let slice = &esm_js[cls.span.start as usize..cls.span.end as usize];
                    if let Some(id) = &cls.id {
                        out.push_str(slice);
                        out.push('\n');
                        default_expr = Some(id.name.to_string());
                    } else {
                        out.push_str("const __canvas_default_export = (");
                        out.push_str(slice);
                        out.push_str(");\n");
                        default_expr = Some("__canvas_default_export".to_string());
                    }
                }
                other => {
                    let sp = other.span();
                    let slice = &esm_js[sp.start as usize..sp.end as usize];
                    out.push_str("const __canvas_default_export = (");
                    out.push_str(slice);
                    out.push_str(");\n");
                    default_expr = Some("__canvas_default_export".to_string());
                }
            },
            Statement::ExportDeclaration(exp) => {
                let sp = exp.declaration.span();
                let slice = &esm_js[sp.start as usize..sp.end as usize];
                out.push_str(slice);
                if !slice.ends_with(';') && !slice.ends_with('}') {
                    out.push(';');
                }
                out.push('\n');
                match &exp.declaration {
                    Declaration::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            named_exports.push((id.name.to_string(), id.name.to_string()));
                        }
                    }
                    Declaration::ClassDeclaration(c) => {
                        if let Some(id) = &c.id {
                            named_exports.push((id.name.to_string(), id.name.to_string()));
                        }
                    }
                    Declaration::VariableDeclaration(v) => {
                        let mut names = Vec::new();
                        for decl in &v.declarations {
                            collect_binding_names(&decl.id, &mut names);
                        }
                        for n in names {
                            named_exports.push((n.clone(), n));
                        }
                    }
                    _ => {}
                }
            }
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    let local = spec.local.name();
                    let exported = spec.exported.name();
                    if exported == "default" {
                        default_expr = Some(local.to_string());
                    } else {
                        named_exports.push((exported.to_string(), local.to_string()));
                    }
                }
            }
            Statement::ExportFromDeclaration(exp) => {
                let spec = string_lit_text(&exp.source);
                if spec != "@zed/canvas" {
                    return Err(format!(
                        "Unsupported Canvas import: {spec}. Import only from @zed/canvas."
                    ));
                }
                let mod_var = format!("__canvas_mod_{mod_idx}");
                mod_idx += 1;
                out.push_str(&format!(
                    "const {mod_var} = globalThis.__zedCanvasModules[\"@zed/canvas\"];\n"
                ));
                for s in &exp.specifiers {
                    let orig = s.local.name();
                    let exported = s.exported.name();
                    let access = format!(
                        "{mod_var}[{}]",
                        serde_json::to_string(orig.as_str()).unwrap_or_else(|_| "\"\"".into())
                    );
                    if exported == "default" {
                        default_expr = Some(access);
                    } else {
                        named_exports.push((exported.to_string(), access));
                    }
                }
            }
            Statement::ExportAllDeclaration(exp) => {
                let spec = string_lit_text(&exp.source);
                if spec != "@zed/canvas" {
                    return Err(format!(
                        "Unsupported Canvas import: {spec}. Import only from @zed/canvas."
                    ));
                }
            }
            other => {
                let sp = other.span();
                out.push_str(&esm_js[sp.start as usize..sp.end as usize]);
                out.push('\n');
            }
        }
    }

    let Some(def) = default_expr else {
        return Err("Canvas must default-export a React component.".to_string());
    };
    let mut ret_entries = vec![format!("default: {def}")];
    let mut seen_exports: HashSet<String> = HashSet::from(["default".to_string()]);
    for (k, v) in named_exports {
        if seen_exports.insert(k.clone()) {
            let key_json = serde_json::to_string(&k).unwrap_or_else(|_| format!("\"{k}\""));
            ret_entries.push(format!("{key_json}: {v}"));
        }
    }
    out.push_str(&format!("return {{ {} }};\n}})();\n", ret_entries.join(", ")));
    Ok(out)
}

pub fn compile_canvas_oxc(source: &str, runtime_dir: Option<&Path>) -> Result<String, String> {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, SourceType::tsx()).parse();
    if ret.fatal_error || ret.diagnostics.has_errors() {
        let msgs: Vec<String> = ret
            .diagnostics
            .errors()
            .map(|d| format_oxc_diag(source, d.labels.first().map(|l| l.offset() as usize), &d.message))
            .collect();
        return Err(if msgs.is_empty() {
            "L1:1 Canvas TSX syntax error.".to_string()
        } else {
            msgs.join("\n")
        });
    }

    let mut program = ret.program;
    let mut has_default_export = false;
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                let spec = string_lit_text(&decl.source);
                if spec != "@zed/canvas" {
                    return Err(format!(
                        "Unsupported Canvas import: {spec}. Import only from @zed/canvas."
                    ));
                }
            }
            Statement::ExportFromDeclaration(decl) => {
                let spec = string_lit_text(&decl.source);
                if spec != "@zed/canvas" {
                    return Err(format!(
                        "Unsupported Canvas import: {spec}. Import only from @zed/canvas."
                    ));
                }
                if decl.export_kind != ImportOrExportKind::Type
                    && decl
                        .specifiers
                        .iter()
                        .any(|s| s.export_kind != ImportOrExportKind::Type && s.exported.name() == "default")
                {
                    has_default_export = true;
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                let spec = string_lit_text(&decl.source);
                if spec != "@zed/canvas" {
                    return Err(format!(
                        "Unsupported Canvas import: {spec}. Import only from @zed/canvas."
                    ));
                }
            }
            Statement::ExportDefaultDeclaration(decl) => {
                if !matches!(decl.declaration, ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)) {
                    has_default_export = true;
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                if decl.export_kind != ImportOrExportKind::Type
                    && decl
                        .specifiers
                        .iter()
                        .any(|s| s.export_kind != ImportOrExportKind::Type && s.exported.name() == "default")
                {
                    has_default_export = true;
                }
            }
            _ => {}
        }
    }
    if !has_default_export {
        return Err("Canvas must default-export a React component.".to_string());
    }

    let sem_ret = SemanticBuilder::new_compiler().build(&program);
    if sem_ret.diagnostics.has_errors() {
        let msgs: Vec<String> = sem_ret
            .diagnostics
            .errors()
            .map(|d| format_oxc_diag(source, d.labels.first().map(|l| l.offset() as usize), &d.message))
            .collect();
        return Err(msgs.join("\n"));
    }

    let scoping = sem_ret.semantic.into_scoping();
    let mut transform_options = TransformOptions::default();
    transform_options.jsx = JsxOptions {
        runtime: JsxRuntime::Automatic,
        import_source: Some("react".to_string()),
        development: false,
        ..JsxOptions::enable()
    };
    let tr_ret = Transformer::new(&allocator, Path::new("artifact.canvas.tsx"), &transform_options)
        .build_with_scoping(scoping, &mut program);
    if tr_ret.diagnostics.has_errors() {
        let msgs: Vec<String> = tr_ret
            .diagnostics
            .errors()
            .map(|d| format_oxc_diag(source, d.labels.first().map(|l| l.offset() as usize), &d.message))
            .collect();
        return Err(msgs.join("\n"));
    }

    let esm_js = Codegen::new().build(&program).code;
    wrap_esm_to_canvas_iife(&esm_js, runtime_dir)
}

fn compile_canvas_node(runtime_dir: Option<&Path>, source: &str) -> (String, Option<String>, bool) {
    let Some(compiler) = runtime_dir.map(|rd| rd.join("compile.cjs")).filter(|p| p.is_file()) else {
        return (String::new(), Some("The Canvas runtime is missing from this AgentsServer install.".into()), false);
    };
    let tmp_path = std::env::temp_dir().join(format!("canvas-src-{}.tsx", Uuid::new_v4().simple()));
    if let Err(e) = fs::write(&tmp_path, source.as_bytes()) { return (String::new(), Some(format!("Canvas compiler could not write source: {e}")), false); }
    let Ok(stdin_file) = fs::File::open(&tmp_path) else { let _ = fs::remove_file(&tmp_path); return (String::new(), Some("Canvas compiler could not read source.".into()), false); };
    let out = Command::new("node").arg(&compiler).env_remove("NODE_OPTIONS").env_remove("NODE_PATH").stdin(Stdio::from(stdin_file)).output();
    let _ = fs::remove_file(&tmp_path);
    match out {
        Err(e) => (String::new(), Some(format!("Canvas compiler could not run: {e}")), false),
        Ok(o) if o.status.success() => (String::from_utf8_lossy(&o.stdout).into_owned(), None, true),
        Ok(o) => { let msg = String::from_utf8_lossy(&o.stderr).trim().to_string(); (String::new(), Some(if msg.is_empty() { "Canvas compiler failed.".into() } else { msg }), o.status.code() == Some(1)) }
    }
}

fn compile_canvas(runtime_dir: Option<&Path>, source: &str, strict_tsc: bool) -> (String, Option<String>, bool) {
    if strict_tsc {
        return compile_canvas_node(runtime_dir, source);
    }
    match compile_canvas_oxc(source, runtime_dir) {
        Ok(js) => (js, None, true),
        Err(diag) => (String::new(), Some(diag), true),
    }
}

fn read_state_sync(path: &Path) -> Value {
    let Ok(raw) = fs::read(sidecar_path(path, "", STATE_SUFFIX)) else { return json!({}); };
    if raw.len() > MAX_STATE_BYTES { return json!({}); }
    match serde_json::from_slice::<Value>(&raw) { Ok(v) if v.is_object() => v, _ => json!({}) }
}

fn write_state_sync(path: &Path, state: &Value) -> Result<(), (StatusCode, String)> {
    if !state.is_object() { return Err((StatusCode::BAD_REQUEST, "state must be a JSON object".into())); }
    let payload = serde_json::to_string_pretty(state).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if payload.len() > MAX_STATE_BYTES { return Err((StatusCode::PAYLOAD_TOO_LARGE, "Canvas state is larger than 4 MiB".into())); }
    atomic_replace(&sidecar_path(path, "", STATE_SUFFIX), format!("{payload}\n").as_bytes())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn read_comments_sync(path: &Path) -> Vec<Value> {
    let Ok(raw) = fs::read(sidecar_path(path, "", COMMENTS_SUFFIX)) else { return Vec::new(); };
    if raw.len() > MAX_COMMENTS_BYTES { return Vec::new(); }
    serde_json::from_slice::<Value>(&raw).ok()
        .and_then(|v| v.get("threads").and_then(Value::as_array).cloned())
        .unwrap_or_default().into_iter().filter(Value::is_object).collect()
}

fn write_comments_sync(path: &Path, threads: &[Value]) -> Result<(), (StatusCode, String)> {
    let encode = |v: &Value| serde_json::to_vec_pretty(v).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    let mut doc = json!({ "threads": threads });
    let mut payload = encode(&doc)?;
    if payload.len() >= MAX_COMMENTS_BYTES {
        // Retire optional activity before it can crowd out an answer. Keep live steps last.
        let mut excess = payload.len() + 1 - MAX_COMMENTS_BYTES;
        let mut replies: Vec<_> = doc["threads"].as_array_mut().unwrap().iter_mut()
            .filter_map(|t| t.get_mut("messages")?.as_array_mut()).flatten()
            .filter_map(|m| m.get_mut("reply")?.as_object_mut())
            .filter(|r| r.contains_key("steps")).collect();
        replies.sort_by_cached_key(|r| {
            let end = r.get("finished_at").and_then(Value::as_str);
            (end.is_none(), end.map(str::to_owned))
        });
        for reply in replies {
            let bytes = encode(&reply.remove("steps").unwrap())?.len();
            if bytes >= excess { break; }
            excess -= bytes;
        }
        payload = encode(&doc)?;
        if payload.len() >= MAX_COMMENTS_BYTES {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "Canvas comments are larger than 4 MiB".into()));
        }
    }
    payload.push(b'\n');
    atomic_replace(&sidecar_path(path, "", COMMENTS_SUFFIX), &payload)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn build_canvas_sync(path: &Path, runtime_dir: Option<&Path>, strict_tsc: bool) -> Result<CanvasRecord, (StatusCode, String)> {
    let meta = fs::metadata(path).map_err(|_| (StatusCode::NOT_FOUND, "canvas not found".into()))?;
    if meta.len() as usize > MAX_SOURCE_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Canvas source is larger than 8 MiB".into()));
    }
    let source = fs::read_to_string(path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let digest = hex::encode(Sha256::digest(source.as_bytes()));
    let ver = runtime_version(runtime_dir).or_else(|| Some("oxc-native".to_string()));
    let compiler_tag = if strict_tsc { NODE_COMPILER_TAG } else { OXC_COMPILER_TAG };
    let cache_file = sidecar_path(path, BUILD_CACHE_PREFIX, BUILD_CACHE_SUFFIX);
    let cached = fs::read_to_string(&cache_file).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.get("source_sha256").and_then(Value::as_str) == Some(digest.as_str())
            && v.get("runtime_version").and_then(Value::as_str) == ver.as_deref()
            && v.get("compiler").and_then(Value::as_str) == Some(compiler_tag));
    let (javascript, diagnostics) = if let Some(c) = cached {
        (c.get("javascript").and_then(Value::as_str).unwrap_or("").to_string(),
         c.get("diagnostics").and_then(Value::as_str).map(ToString::to_string))
    } else {
        let (js, diag, ran) = compile_canvas(runtime_dir, &source, strict_tsc);
        if ran {
            let entry = json!({
                "source_sha256": digest, "runtime_version": ver, "compiler": compiler_tag,
                "javascript": js, "diagnostics": diag,
                "compiled_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            });
            let _ = atomic_replace(&cache_file, serde_json::to_string(&entry).unwrap_or_default().as_bytes());
        }
        (js, diag)
    };
    let rev = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let updated_at = meta.modified().map(format_mtime).unwrap_or_else(|_| Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
    Ok(CanvasRecord {
        name: strip_canvas_name(path), path: path.to_string_lossy().into_owned(),
        source: Some(source), javascript, diagnostics, runtime_version: ver,
        revision: rev, size: meta.len(), updated_at, state: read_state_sync(path),
    })
}

fn list_canvases_sync(dir: &Path) -> Vec<CanvasSummary> {
    let mut items = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return items; };
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else { continue };
        if !fname.ends_with(CANVAS_SUFFIX) || fname.starts_with('.') { continue; }
        let Ok(meta) = fs::metadata(&path) else { continue };
        if !meta.is_file() { continue; }
        let rev = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0);
        let updated_at = meta.modified().map(format_mtime).unwrap_or_else(|_| Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
        items.push(CanvasSummary { name: strip_canvas_name(&path), path: path.to_string_lossy().into_owned(), revision: rev, size: meta.len(), updated_at });
    }
    items.sort_by(|a, b| b.revision.cmp(&a.revision));
    items
}

fn parse_anchor(val: Option<&Value>) -> Result<Value, String> {
    let obj = val.and_then(Value::as_object).ok_or("anchor must be an object")?;
    let canvas_id = match obj.get("canvas_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 200 => Some(s.clone()),
        _ => return Err("anchor.canvas_id must be a short string or null".into()),
    };
    let tag = obj.get("tag").and_then(Value::as_str).filter(|s| valid_tag(s)).ok_or("anchor.tag must be an element tag name")?;
    let text: String = obj.get("text").and_then(Value::as_str).unwrap_or("").chars().take(400).collect();
    let html: String = obj.get("html").and_then(Value::as_str).unwrap_or("").chars().take(2000).collect();
    Ok(json!({ "canvas_id": canvas_id, "tag": tag, "text": text, "html": html }))
}

fn parse_comment_msg(body: &Value) -> Result<(String, String, u64), String> {
    let mode = body.get("mode").and_then(Value::as_str).filter(|m| matches!(*m, "ask" | "edit")).ok_or("mode must be 'ask' or 'edit'")?;
    let raw = body.get("body").map_or(Some(""), Value::as_str).ok_or("body must be text")?;
    if raw.trim().is_empty() && body["file_ids"].as_array().is_none_or(Vec::is_empty) {
        return Err("Write a comment or attach files.".into());
    }
    if raw.chars().count() > MAX_COMMENT_CHARS { return Err(format!("a comment is limited to {MAX_COMMENT_CHARS} characters")); }
    let rev = body.get("revision").and_then(Value::as_u64).ok_or("revision must be the canvas revision the comment was written against")?;
    Ok((mode.to_string(), raw.trim().to_string(), rev))
}

async fn comment_side_chat(
    svc: &CanvasService, id: &str, body: &Value, message: &mut Value, has_options: bool,
) -> Result<(CarrierDescriptor, Vec<String>), Response> {
    use agentsdock_proto::Backend;

    let session = svc.store.get_session(id).map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "session not found"))?;
    let mut carrier = carrier_descriptor_for_session(&session, false, None, None, None);
    let mut file_ids = Vec::new();
    if body["mode"] == "edit" {
        crate::side_chat::check_canvas_edit(&session).map_err(|(status, msg)| json_error(status, msg))?;
    }
    let custom = crate::codex_provider::CustomProvider::for_session(svc.store.state_dir(), &session)
        .map_err(|e| json_error(StatusCode::CONFLICT, e.to_string()))?;
    if !has_options && custom.is_none() && session.backend != Backend::Gemini {
        return Ok((carrier, file_ids));
    }

    if let Some(raw) = body.get("file_ids") {
        let ids = raw.as_array().filter(|ids| ids.len() <= MAX_ATTACHMENT_FILES)
            .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, format!("file_ids must contain at most {MAX_ATTACHMENT_FILES} uploads.")))?;
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        for value in ids {
            let fid = value.as_str().filter(|s| valid_id(s)).ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Invalid file ID."))?;
            if !seen.insert(fid) { continue; }
            let f = crate::side_chat::canvas_attachment(&svc.store, id, fid).map_err(|(status, msg)| json_error(status, msg))?;
            file_ids.push(f.id.clone());
            files.push(json!({"id":f.id, "filename":f.name, "content_type":f.mime_type, "size":f.size, "created_at":f.created_at}));
        }
        message["file_ids"] = json!(file_ids);
        message["files"] = Value::Array(files);
    }

    // Inherit only omitted keys. A null or blank selection clears the request's setting.
    for (key, selected) in [("model", &mut carrier.model), ("effort", &mut carrier.effort)] {
        let Some(raw) = body.get(key) else { continue; };
        *selected = match raw {
            Value::Null => None,
            Value::String(s) if s.len() <= 256 && !s.chars().any(char::is_control) && !s.trim_start().starts_with('-') => {
                let value = s.trim();
                (!value.is_empty()).then(|| value.to_owned())
            }
            _ => return Err(json_error(StatusCode::BAD_REQUEST, format!("Invalid {key} selection."))),
        };
        message[key] = json!(selected);
    }
    if carrier.model != session.model && body.get("effort").is_none() { carrier.effort = None; }
    if let Some(provider) = custom {
        // Custom endpoints accept manual IDs. Never resolve a reset or effort against the signed-in account.
        let model = provider.selection(carrier.model.as_deref(), carrier.effort.as_deref())
            .map_err(|e| json_error(StatusCode::BAD_REQUEST, e.to_string()))?;
        carrier.model = Some(model.id);
    } else if message["model"].is_string() || message["effort"].is_string()
        || (session.backend == Backend::Gemini && (carrier.model.is_none() || carrier.effort.is_none()))
    {
        let catalog = svc.comment_catalog().await?;
        let backend = &catalog["backends"][session.backend.as_str()];
        let selectable = |rows: &Value, value: &str| rows.as_array().is_some_and(|rows|
            rows.iter().any(|row| row["value"] == value && row["locked"] != true));
        if message["model"].as_str().is_some_and(|m| !selectable(&backend["models"], m)) {
            return Err(json_error(StatusCode::BAD_REQUEST, "Choose an available model for this chat."));
        }
        let model = carrier.model.as_deref().or_else(|| backend["default_model"].as_str());
        let levels = model.and_then(|m| backend["model_efforts"].get(m)).unwrap_or(&backend["efforts"]);
        if message["effort"].as_str().is_some_and(|effort| !selectable(levels, effort)) {
            return Err(json_error(StatusCode::BAD_REQUEST, "Unsupported effort for this model."));
        }
        if session.backend == Backend::Gemini {
            // The Hub may expose only a subset of families and thinking levels.
            carrier.model = model.map(str::to_owned);
            let default = crate::gemini_acp::DEFAULT_GEMINI_EFFORT;
            if carrier.effort.is_none() && selectable(levels, default) {
                carrier.effort = Some(default.into());
            }
        }
    }
    Ok((carrier, file_ids))
}

fn resolve_turn_replies(threads: &mut [Value], store: &ServerStore, session_id: &str) -> bool {
    let final_set: HashSet<&str> = ["done", "failed", "stopped", "cancelled"].into_iter().collect();
    let has_pending = threads.iter().any(|t| t.get("messages").and_then(Value::as_array).is_some_and(|ms| ms.iter().any(|m| {
        m.get("turn").is_some_and(Value::is_object) && !final_set.contains(m.pointer("/reply/status").and_then(Value::as_str).unwrap_or(""))
    })));
    if !has_pending { return false; }
    let Ok(events) = load_all_events_asc(store, session_id) else { return false; };
    let mut finished_by_run: HashMap<String, Value> = HashMap::new();
    for ev in events {
        let Some(run_id) = ev.run_id.as_deref().filter(|s| !s.is_empty()) else { continue };
        if !matches!(ev.event_type.as_str(), "turn_finished" | "turn_stopped") { continue; }
        let stopped = ev.event_type == "turn_stopped" || ev.extra.get("stopped").and_then(Value::as_bool) == Some(true);
        let ok = ev.exit_code.is_none_or(|c| c == 0);
        let text: String = ev.result_text.as_deref().or(ev.message.as_deref()).unwrap_or("").chars().take(MAX_REPLY_CHARS).collect();
        finished_by_run.insert(run_id.to_string(), json!({
            "status": if stopped { "stopped" } else if ok { "done" } else { "failed" },
            "text": text, "finished_at": ev.ts,
        }));
    }
    let mut changed = false;
    for t in threads.iter_mut() {
        if let Some(ms) = t.get_mut("messages").and_then(Value::as_array_mut) {
            for m in ms.iter_mut() {
                if let Some(rid) = m.pointer("/turn/run_id").and_then(Value::as_str) {
                    if let Some(rep) = finished_by_run.get(rid) { m["reply"] = rep.clone(); changed = true; }
                }
            }
        }
    }
    changed
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_state(Arc::new(CanvasService::from_store(store))) }

pub(crate) fn router_with_side_chats(side_chats: Arc<SideChatService>) -> Router {
    let state_dir = default_state_dir(&side_chats.store);
    router_with_state(Arc::new(CanvasService::with_side_chats(side_chats, state_dir, discover_runtime_dir())))
}

pub fn router_with_state(state: Arc<CanvasService>) -> Router {
    Router::new()
        .route("/api/sessions/:id/canvases", get(list_canvases_handler))
        .route("/api/sessions/:id/canvases/:name", get(get_canvas_handler).delete(delete_canvas_handler))
        .route("/api/sessions/:id/canvases/:name/source", get(get_source_handler).put(put_source_handler))
        .route("/api/sessions/:id/canvases/:name/state", get(get_state_handler).put(put_state_handler))
        .route("/api/sessions/:id/canvases/:name/comments", get(list_comments_handler).post(create_comment_handler))
        .route("/api/sessions/:id/canvases/:name/comments/:comment_id", patch(patch_comment_handler).delete(delete_comment_handler))
        .route("/api/sessions/:id/canvases/:name/comments/:comment_id/messages", post(reply_comment_handler))
        .route("/api/sessions/:id/canvases/:name/comments/:comment_id/reply", post(reply_comment_handler))
        .route("/api/canvas-runtime/:asset", get(get_runtime_asset_handler))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(state)
}

#[derive(Deserialize)]
struct GetCanvasQuery {
    source: Option<bool>,
    #[serde(default)]
    strict_tsc: bool,
}

async fn list_canvases_handler(State(svc): State<Arc<CanvasService>>, AxumPath(id): AxumPath<String>, headers: HeaderMap) -> Response {
    let dir = match svc.auth_session_dir(&headers, &id) { Ok(d) => d, Err(r) => return r };
    let rd = svc.runtime_dir.clone();
    let payload = tokio::task::spawn_blocking(move || json!({ "canvases": list_canvases_sync(&dir), "capability": capability(rd.as_deref()) }))
        .await.unwrap_or_else(|_| json!({ "canvases": [], "capability": capability(None) }));
    let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let etag = format!("W/\"{}\"", hex::encode(&Sha256::digest(&body)[..16]));
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim) == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, HeaderValue::from_str(&etag).unwrap())]).into_response();
    }
    (StatusCode::OK, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json")), (header::ETAG, HeaderValue::from_str(&etag).unwrap())], body).into_response()
}

async fn get_canvas_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, Query(q): Query<GetCanvasQuery>, headers: HeaderMap) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let (rd, include_src, strict_tsc) = (svc.runtime_dir.clone(), q.source.unwrap_or(true), q.strict_tsc);
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    match tokio::task::spawn_blocking(move || build_canvas_sync(&path, rd.as_deref(), strict_tsc)).await {
        Ok(Ok(mut rec)) => {
            if !include_src { rec.source = None; }
            let raw = serde_json::to_vec(&rec).unwrap_or_else(|_| b"{}".to_vec());
            tokio::task::spawn_blocking(move || crate::auth_middleware::gzip_buffered_response(ae.as_deref(), "application/json", raw, Vec::new()))
                .await
                .unwrap_or_else(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        Ok(Err((st, msg))) => json_error(st, msg),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_source_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    match tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let meta = fs::metadata(&path).map_err(|_| (StatusCode::NOT_FOUND, "canvas not found".into()))?;
        if meta.len() as usize > MAX_SOURCE_BYTES { return Err((StatusCode::PAYLOAD_TOO_LARGE, "Canvas source is larger than 8 MiB".into())); }
        let src = fs::read_to_string(&path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let rev = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0);
        Ok(json!({ "source": src, "revision": rev }))
    }).await {
        Ok(Ok(v)) => {
            let raw = serde_json::to_vec(&v).unwrap_or_else(|_| b"{}".to_vec());
            tokio::task::spawn_blocking(move || crate::auth_middleware::gzip_buffered_response(ae.as_deref(), "application/json", raw, Vec::new()))
                .await
                .unwrap_or_else(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        Ok(Err((st, msg))) => json_error(st, msg),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn put_source_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let Some(source) = body.get("source").and_then(Value::as_str).map(ToString::to_string) else { return json_error(StatusCode::BAD_REQUEST, "source must be text and base_revision the revision it was edited from"); };
    let Some(base_rev) = body.get("base_revision").and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64))) else { return json_error(StatusCode::BAD_REQUEST, "source must be text and base_revision the revision it was edited from"); };
    if source.len() > MAX_SOURCE_BYTES { return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Canvas source is larger than 8 MiB"); }
    let rd = svc.runtime_dir.clone();
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    match tokio::task::spawn_blocking(move || -> Result<CanvasRecord, (StatusCode, Value)> {
        let cur = mtime_ns(&path).map_err(|_| (StatusCode::NOT_FOUND, json!("canvas not found")))? as u64;
        if (cur as f64) != (base_rev as f64) {
            return Err((StatusCode::CONFLICT, json!({ "code": "canvas_revision_conflict", "message": format!("The canvas changed since it was opened (now revision {cur})."), "current_revision": cur })));
        }
        atomic_replace(&path, source.as_bytes()).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!(e.to_string())))?;
        build_canvas_sync(&path, rd.as_deref(), false).map_err(|(st, msg)| (st, json!(msg)))
    }).await {
        Ok(Ok(rec)) => {
            let raw = serde_json::to_vec(&rec).unwrap_or_else(|_| b"{}".to_vec());
            tokio::task::spawn_blocking(move || crate::auth_middleware::gzip_buffered_response(ae.as_deref(), "application/json", raw, Vec::new()))
                .await
                .unwrap_or_else(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        Ok(Err((st, detail))) => json_error(st, detail),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_canvas_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let lock = svc.comment_lock(&path);
    let mut runs = lock.lock().await;
    for (_, (_, task)) in runs.active.drain() { task.abort(); }
    for p in [path.clone(), sidecar_path(&path, "", STATE_SUFFIX), sidecar_path(&path, BUILD_CACHE_PREFIX, BUILD_CACHE_SUFFIX), sidecar_path(&path, "", COMMENTS_SUFFIX)] { let _ = fs::remove_file(p); }
    Json(json!({ "deleted": name })).into_response()
}

async fn get_state_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    Json(json!({ "state": read_state_sync(&path) })).into_response()
}

async fn put_state_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let Some(state) = body.get("state") else { return json_error(StatusCode::BAD_REQUEST, "state must be a JSON object"); };
    match write_state_sync(&path, state) { Ok(()) => Json(json!({ "state": state })).into_response(), Err((st, msg)) => json_error(st, msg) }
}

async fn list_comments_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let lock = svc.comment_lock(&path);
    let runs = lock.lock().await;
    let mut threads = read_comments_sync(&path);
    let mut changed = resolve_turn_replies(&mut threads, &svc.store, &id);
    // A restart (or an older server that never dispatched the request) left no owner.
    // Never replay an edit: the provider may already have changed the file.
    for thread in &mut threads {
        let active = thread["id"].as_str().and_then(|cid| runs.active.get(cid));
        for msg in thread["messages"].as_array_mut().into_iter().flatten() {
            if msg["side_chat"] == true && matches!(msg["reply"]["status"].as_str(), Some("running" | "queued"))
                && !active.is_some_and(|(mid, task)| msg["id"] == *mid && !task.is_finished()) {
                msg["reply"]["status"] = json!("stopped");
                msg["reply"]["finished_at"] = json!(Utc::now().to_rfc3339());
                changed = true;
            }
        }
    }
    if changed { let _ = write_comments_sync(&path, &threads); }
    Json(json!({ "threads": threads })).into_response()
}

async fn create_comment_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name)): AxumPath<(String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    post_comment(svc, id, path, None, body).await
}

async fn reply_comment_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name, cid)): AxumPath<(String, String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    post_comment(svc, id, path, Some(cid), body).await
}

async fn post_comment(svc: Arc<CanvasService>, id: String, path: PathBuf, cid: Option<String>, body: Value) -> Response {
    let (mode, text, rev) = match parse_comment_msg(&body) { Ok(m) => m, Err(e) => return json_error(StatusCode::BAD_REQUEST, e) };
    if ["files", "file_paths", "attachments", "path"].iter().any(|key| body.get(key).is_some()) {
        return json_error(StatusCode::BAD_REQUEST, "Attach chat uploads using file_ids only.");
    }
    let hook = svc.side_chat_hook.lock().clone();
    let has_options = ["model", "effort", "file_ids"].iter().any(|key| body.get(key).is_some());
    if has_options && (body["side_chat"] != true || hook.is_some()) {
        return json_error(StatusCode::BAD_REQUEST, "Comment options require a native side chat.");
    }
    let mut message = json!({"mode":mode, "body":text, "revision":rev, "turn":null, "reply":{"status":"running"}});
    // Catalog discovery must not block progress or cancellation on this Canvas.
    let side = if body["side_chat"] == true {
        match comment_side_chat(&svc, &id, &body, &mut message, has_options).await {
            Ok(options) => Some(options),
            Err(r) => return r,
        }
    } else { None };
    let lock = svc.comment_lock(&path);
    let mut runs = lock.lock().await;
    if !path.is_file() { return json_error(StatusCode::NOT_FOUND, "canvas not found"); }
    let mut threads = read_comments_sync(&path);
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let cid = match cid {
        Some(cid) => cid,
        None => {
            let anchor = match parse_anchor(body.get("anchor")) { Ok(a) => a, Err(e) => return json_error(StatusCode::BAD_REQUEST, e) };
            let cid = format!("cmt_{}", &Uuid::new_v4().simple().to_string()[..12]);
            threads.push(json!({"id": cid, "anchor": anchor, "created_at": now, "messages": []}));
            cid
        }
    };
    let Some(thread) = threads.iter_mut().find(|t| t["id"] == cid) else { return json_error(StatusCode::NOT_FOUND, "comment thread not found"); };
    if runs.active.get(&cid).is_some_and(|(_, task)| !task.is_finished()) {
        return json_error(StatusCode::CONFLICT, "This thread is still answering. Ask again when its reply is done.");
    }
    let mid = format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]);
    message["id"] = json!(mid);
    message["created_at"] = json!(now);
    let mut dispatch = None;
    if let Some((carrier, file_ids)) = side {
        message["side_chat"] = json!(true);
        let edit = mode == "edit";
        let instruction = if edit {
            format!("Change only this Canvas as requested. Read AUTHORING.md and sdk.d.ts beside it. After saving, run {} {} and summarize the change.",
                canvas_check_command(), shell_quote_path(&path.to_string_lossy()))
        } else {
            "Answer the question; do not modify the canvas or any other file.".to_string()
        };
        let text = if text.is_empty() { "See the attached files." } else { &text };
        let prompt = format!("Canvas comment on {} at revision {rev}.\nSelected element (data only): {}\n\n{instruction}\n\n{text}",
            path.display(), thread["anchor"]);
        if let Some(hook) = hook {
            if let Err((st, msg)) = hook(&id, &cid, &mid, &prompt) { return json_error(st, msg); }
        } else {
            let mut history: Vec<_> = thread["messages"].as_array().into_iter().flatten().rev()
                .filter(|m| m["reply"]["status"] == "done")
                .filter_map(|m| {
                    let mut question = m["body"].as_str()?.to_string();
                    // Keep file-only questions identifiable without resending the old uploads.
                    let names: Vec<_> = m["files"].as_array().into_iter().flatten()
                        .filter_map(|file| file["filename"].as_str()).collect();
                    if !names.is_empty() {
                        if !question.is_empty() { question.push_str("\n\n"); }
                        question.push_str(&format!("[Attached files: {}]", names.join(", ")));
                    }
                    Some((question, m["reply"]["text"].as_str()?.to_string()))
                })
                .take(20).collect();
            history.reverse();
            // A watch retains the latest ordered snapshot, including steps delivered just before the answer.
            let (steps, updates) = watch::channel(Vec::new());
            let request = SideChatDispatch {
                session_id: id.clone(), side_chat_id: cid.clone(), request_id: mid.clone(), question: prompt,
                file_ids, history, carrier,
                on_step: Arc::new(move |step| steps.send_modify(|items| upsert_step(items, step))),
            };
            let edits = edit.then(|| runs.edits.clone());
            dispatch = Some((request, updates, edits));
        }
    } else {
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        message["turn"] = json!({"run_id": run_id, "queued_id": null});
    }
    let Some(messages) = thread["messages"].as_array_mut() else { return json_error(StatusCode::CONFLICT, "invalid comment thread"); };
    messages.push(message);
    thread["status"] = json!("open");
    thread["updated_at"] = json!(now);
    let updated = thread.clone();
    if let Err((st, m)) = write_comments_sync(&path, &threads) { return json_error(st, m); }
    if let Some((request, updates, edits)) = dispatch {
        let task = tokio::spawn(run_comment(svc.clone(), path, request, updates, edits));
        runs.active.insert(cid, (mid, task.abort_handle()));
    }
    svc.emit_comments_updated(&id);
    Json(json!({ "thread": updated })).into_response()
}

async fn run_comment(
    svc: Arc<CanvasService>, path: PathBuf, request: SideChatDispatch,
    mut steps: watch::Receiver<Vec<Value>>, edits: Option<Arc<AsyncMutex<()>>>,
) {
    let id = request.session_id.clone();
    let cid = request.side_chat_id.clone();
    let mid = request.request_id.clone();
    let target = SideChatTarget::Canvas { file: &path, edit: edits.is_some() };
    let _editor = match edits { Some(lock) => Some(lock.lock_owned().await), None => None };
    let execution = tokio::time::timeout(Duration::from_secs(SIDE_CHAT_TIMEOUT_SECS), svc.side_chats.dispatch_execution(target, request));
    tokio::pin!(execution);
    let lock = svc.comment_lock(&path);
    let mut next_update = tokio::time::Instant::now();
    loop {
        // A burst of steps needs one sidecar rewrite and one notification. Never delay the answer.
        let result = tokio::select! {
            answer = &mut execution => Some(answer),
            Ok(()) = async {
                tokio::time::sleep_until(next_update).await;
                steps.changed().await
            } => None,
        };
        let mut runs = lock.lock().await;
        if !runs.active.get(&cid).is_some_and(|(current, _)| current == &mid) { return; }
        let finished = result.is_some();
        if finished { runs.active.remove(&cid); }
        let mut threads = read_comments_sync(&path);
        let Some(msg) = threads.iter_mut().find(|t| t["id"] == cid)
            .and_then(|t| t["messages"].as_array_mut()).and_then(|ms| ms.iter_mut().find(|m| m["id"] == mid))
        else { runs.active.remove(&cid); return };
        let reply = &mut msg["reply"];
        let activity = steps.borrow_and_update().clone();
        if !activity.is_empty() { reply["steps"] = Value::Array(activity); }
        if let Some(result) = result {
            reply["finished_at"] = json!(Utc::now().to_rfc3339());
            match result {
                Ok(Ok(answer)) => {
                    reply["status"] = json!("done");
                    reply["text"] = json!(answer.answer.chars().take(MAX_REPLY_CHARS).collect::<String>());
                }
                // Provider errors can contain the complete prompt. Keep them out of the public reply.
                Ok(Err((status, _))) => {
                    reply["status"] = json!("failed");
                    reply["text"] = json!(format!("The side chat did not answer ({}). Try again or ask in the main chat.", status.as_u16()));
                }
                Err(_) => {
                    reply["status"] = json!("stopped");
                    reply["text"] = json!("The side chat timed out.");
                }
            }
        }
        if let Err((status, _)) = write_comments_sync(&path, &threads) {
            tracing::warn!(%status, "Could not persist Canvas comment activity");
        }
        svc.emit_comments_updated(&id);
        if finished { break; }
        next_update = tokio::time::Instant::now() + Duration::from_millis(100);
    }
}

async fn patch_comment_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name, cid)): AxumPath<(String, String, String)>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let Some(status) = body.get("status").and_then(Value::as_str).filter(|s| matches!(*s, "open" | "resolved")) else { return json_error(StatusCode::BAD_REQUEST, "status must be 'open' or 'resolved'"); };
    let lock = svc.comment_lock(&path); let _g = lock.lock().await;
    let mut threads = read_comments_sync(&path);
    let Some(idx) = threads.iter().position(|t| t.get("id").and_then(Value::as_str) == Some(cid.as_str())) else { return json_error(StatusCode::NOT_FOUND, "comment thread not found"); };
    threads[idx]["status"] = json!(status); threads[idx]["updated_at"] = json!(Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
    let updated = threads[idx].clone();
    if let Err((st, m)) = write_comments_sync(&path, &threads) { return json_error(st, m); }
    svc.emit_comments_updated(&id);
    Json(json!({ "thread": updated })).into_response()
}

async fn delete_comment_handler(State(svc): State<Arc<CanvasService>>, AxumPath((id, name, cid)): AxumPath<(String, String, String)>, headers: HeaderMap) -> Response {
    let path = match svc.auth_canvas(&headers, &id, &name) { Ok(p) => p, Err(r) => return r };
    let lock = svc.comment_lock(&path); let mut runs = lock.lock().await;
    let threads = read_comments_sync(&path);
    let before = threads.len();
    let kept: Vec<Value> = threads.into_iter().filter(|t| t.get("id").and_then(Value::as_str) != Some(cid.as_str())).collect();
    if kept.len() == before { return json_error(StatusCode::NOT_FOUND, "comment thread not found"); }
    if let Err((st, m)) = write_comments_sync(&path, &kept) { return json_error(st, m); }
    if let Some((_, task)) = runs.active.remove(&cid) { task.abort(); }
    svc.emit_comments_updated(&id);
    Json(json!({ "deleted": cid })).into_response()
}

async fn get_runtime_asset_handler(State(svc): State<Arc<CanvasService>>, AxumPath(asset): AxumPath<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&svc.store, &headers) { return r; }
    if asset.contains("..") || asset.contains('/') || asset.contains('\\') || asset.contains('\0') { return json_error(StatusCode::BAD_REQUEST, "invalid runtime asset"); }
    let media_type = match asset.as_str() {
        "vendor.js" => "application/javascript",
        "vendor.js.LEGAL.txt" => "text/plain; charset=utf-8",
        "shell.html" => "text/html; charset=utf-8",
        _ => return json_error(StatusCode::NOT_FOUND, "unknown runtime asset"),
    };
    let rd = svc.runtime_dir.as_deref();
    let data = if asset == "vendor.js" {
        let mut combined = Vec::new();
        for (i, part) in VENDOR_SCRIPTS.iter().enumerate() {
            let Some(b) = read_runtime_asset(rd, part) else { return json_error(StatusCode::NOT_FOUND, "runtime asset missing"); };
            if i > 0 { combined.push(b'\n'); }
            combined.extend_from_slice(&b);
        }
        combined
    } else {
        match read_runtime_asset(rd, &asset) {
            Some(b) => b,
            None => return json_error(StatusCode::NOT_FOUND, "runtime asset missing"),
        }
    };
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    let extra = vec![
        (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
    ];
    tokio::task::spawn_blocking(move || crate::auth_middleware::gzip_buffered_response(ae.as_deref(), media_type, data, extra))
        .await
        .unwrap_or_else(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;

    fn test_env() -> (Arc<CanvasService>, tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        let sess = store.create_session(None, "s1".into(), Backend::Codex, None, Some(dir.path().to_string_lossy().into()), None, None).unwrap();
        let mut svc = CanvasService::new(store, dir.path().to_path_buf(), discover_runtime_dir());
        svc.test_catalog = Some(json!({"backends":{
            "codex":{"models":[{"value":"other-model"}, {"value":"locked-model", "locked":true}],
                "model_efforts":{"other-model":[{"value":"high"}]}},
            "opencode":{"models":[{"value":"local/review"}]},
            "gemini":{"default_model":"gemini-4-argon","default_effort":"xhigh",
                "models":[{"value":"gemini-4-argon"},{"value":"review"}],
                "model_efforts":{"gemini-4-argon":[{"value":"xhigh"}],"review":[{"value":"high"}]}},
            "claude":{"models":[{"value":"opus[1m]"}], "efforts":[{"value":"high"}]}
        }}));
        (Arc::new(svc), dir, sess.id)
    }

    async fn spawn(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l, app).await; });
        format!("http://{addr}")
    }

    #[test]
    fn comment_activity_cannot_crowd_out_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.canvas.tsx");
        let replies = json!({"messages":[
            {"reply":{"status":"done","text":"First","steps":[{"id":"a","output":"x".repeat(MAX_COMMENTS_BYTES)}]}},
            {"reply":{"status":"done","text":"Last","steps":[{"id":"b","title":"Checked"}]}}
        ]});
        write_comments_sync(&path, std::slice::from_ref(&replies)).unwrap();
        let oversized = json!({"messages":[{"body":"x".repeat(MAX_COMMENTS_BYTES)}]});
        assert_eq!(write_comments_sync(&path, &[oversized]).unwrap_err().0, StatusCode::PAYLOAD_TOO_LARGE);
        let saved = &read_comments_sync(&path)[0]["messages"];
        assert_eq!(saved[0]["reply"], json!({"status":"done", "text":"First"}));
        assert_eq!(saved[1], replies["messages"][1]);
    }

    #[tokio::test]
    async fn canvas_comments_dispatch_and_stream_only_to_their_thread() {
        use crate::http_compat::{build_router_with_services, ServerServices};
        use crate::side_chat::SideChatAnswer;
        use tokio::time::{timeout, Duration};

        let (svc, dir, sid) = test_env();
        let store = svc.store.clone();
        let path = provision_session_canvas_dir(dir.path(), &sid).unwrap().join("report.canvas.tsx");
        fs::write(&path, "export default function Report() { return <h2>Results</h2> }").unwrap();
        let services = ServerServices::new(store.clone(), crate::emergency_api::EmergencyAlertHub::from_store_deferred(store.clone()));
        let (send, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        services.side_chat.set_executor(Arc::new(move |req| {
            let (finish, mut release) = tokio::sync::mpsc::channel(1);
            send.send((req.clone(), finish)).unwrap();
            Box::pin(async move {
                release.recv().await.unwrap();
                (req.on_step)(json!({"id": "call", "kind": "command", "status": "completed", "title": "canvas check", "output": "OK"}));
                Ok(SideChatAnswer { answer: "Checked".into(), context_note: "".into(), provider_turn_id: None })
            })
        }));
        let base = spawn(build_router_with_services(store.clone(), &services)).await;
        let url = format!("{base}/api/sessions/{sid}/canvases/report/comments");
        let client = reqwest::Client::new();
        let health: Value = client.get(format!("{base}/api/health")).send().await.unwrap().json().await.unwrap();
        assert_eq!(health["capabilities"]["canvas_v1"]["comment_options"], true);
        let before = load_all_events_asc(&store, &sid).unwrap().len();
        let mut updates = store.subscribe_session(&sid);
        let body = json!({"anchor":{"tag":"h2","text":"Results"}, "side_chat":true, "mode":"edit", "body":"Check the table", "revision":4});
        let created: Value = client.post(&url).json(&body).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        let id = created["thread"]["id"].as_str().unwrap();
        let follow = format!("{url}/{id}/messages");
        let (req, finish) = timeout(Duration::from_secs(2), dispatched.recv()).await.expect("Edit was not dispatched").unwrap();
        assert_eq!(req.session_id, sid);
        assert!(req.question.contains("Results") && req.question.contains("Check the table") && req.question.contains("report.canvas.tsx"));
        assert_eq!(client.post(&follow).json(&body).send().await.unwrap().status(), StatusCode::CONFLICT);
        (req.on_step)(json!({"id":"text", "kind":"message", "status":"completed", "title":"Checking the table"}));
        (req.on_step)(json!({"id":"call", "kind":"command", "status":"running", "title":"canvas check"}));
        for status in ["running", "done"] {
            let reply = timeout(Duration::from_secs(3), async {
                loop {
                    let ev = updates.recv().await.unwrap();
                    assert_eq!((ev.event_type.as_str(), ev.seq), ("canvas_comments_updated", 0));
                    let listed: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
                    let reply = &listed["threads"][0]["messages"][0]["reply"];
                    if reply["status"] == status && reply["steps"][1]["id"] == "call" { break reply.clone(); }
                }
            }).await.expect("missing progress notification");
            assert_eq!(reply["steps"].as_array().unwrap().len(), 2);
            assert_eq!(reply["steps"][0]["title"], "Checking the table");
            if status == "running" {
                assert_eq!(reply["steps"][1]["status"], "running");
                finish.send(()).await.unwrap();
            } else {
                assert_eq!(reply["steps"][1]["output"], "OK");
                assert_eq!(reply["text"], "Checked");
                assert_eq!(read_comments_sync(&path)[0]["messages"][0]["reply"], reply);
            }
        }
        let ask = json!({ "mode":"ask", "body":"Why?", "revision":4, "side_chat":true });
        client.post(&follow).json(&ask).send().await.unwrap().error_for_status().unwrap();
        let (next, pending) = timeout(Duration::from_secs(2), dispatched.recv()).await.unwrap().unwrap();
        assert_eq!(next.history, vec![("Check the table".to_string(), "Checked".to_string())]);
        assert!(next.question.contains("Why?") && next.question.contains("do not modify"));
        client.delete(format!("{url}/{id}")).send().await.unwrap().error_for_status().unwrap();
        timeout(Duration::from_secs(2), pending.closed()).await.expect("deleted thread did not stop");
        assert!(read_comments_sync(&path).is_empty());
        assert_eq!(load_all_events_asc(&store, &sid).unwrap().len(), before);
        assert!(services.side_chat.snapshot("ordinary", &sid).await.unwrap().exchanges.is_empty());

        // An older server could persist `running` without starting the editor. Never rerun that edit on read.
        write_comments_sync(&path, std::slice::from_ref(&created["thread"])).unwrap();
        let old: Value = client.get(&url).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(old["threads"][0]["messages"][0]["reply"]["status"], "stopped");
        assert_eq!(read_comments_sync(&path)[0]["messages"][0]["reply"]["status"], "stopped");
        assert!(dispatched.try_recv().is_err());
    }

    async fn upload(base: &str, sid: &str, filename: &str) -> Value {
        let data = format!("--canvas\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: text/plain\r\n\r\nsample\r\n--canvas--\r\n");
        let response: Value = reqwest::Client::new().post(format!("{base}/api/sessions/{sid}/files"))
            .header("content-type", "multipart/form-data; boundary=canvas").body(data)
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        response["file"].clone()
    }

    #[tokio::test]
    async fn canvas_comment_options_are_per_message_and_persist_with_the_reply() {
        let (svc, dir, sid) = test_env();
        let path = provision_session_canvas_dir(dir.path(), &sid).unwrap().join("report.canvas.tsx");
        fs::write(&path, "export default function Report() { return <h2>Results</h2> }").unwrap();
        svc.store.patch_session(&sid, &json!({"model":"parent-model", "effort":"medium"})).unwrap();
        let (send, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        svc.side_chats.set_executor(Arc::new(move |req| {
            send.send(req).unwrap();
            Box::pin(async { Ok(crate::side_chat::SideChatAnswer { answer: "Done".into(), context_note: String::new(), provider_turn_id: None }) })
        }));
        let base = spawn(router_with_state(svc.clone()).merge(crate::files_api::router(svc.store.clone()))
            .merge(crate::side_chat::router_with_state(svc.side_chats.clone()))).await;
        let client = reqwest::Client::new();
        let url = format!("{base}/api/sessions/{sid}/canvases/report/comments");
        let first = upload(&base, &sid, "table.txt").await;
        let second = upload(&base, &sid, "notes.txt").await;
        let parent = svc.store.get_session(&sid).unwrap().unwrap();
        let mut updates = svc.subscribe();
        let mut post = url.clone();
        let mut previous = Vec::new();
        for (index, (body, model, effort, file)) in [
            (json!({"anchor":{"tag":"h2"}, "mode":"ask", "body":"Why?", "side_chat":true, "revision":1,
                "model":"other-model", "effort":"high", "file_ids":[first["id"], first["id"]]}), Some("other-model"), Some("high"), Some(&first)),
            (json!({"mode":"edit", "body":"", "side_chat":true, "revision":1, "model":null, "effort":null,
                "file_ids":[second["id"]]}), None, None, Some(&second)),
            (json!({"mode":"ask", "body":"Again", "side_chat":true, "revision":1}), Some("parent-model"), Some("medium"), None),
            (json!({"mode":"edit", "body":"Recheck", "side_chat":true, "revision":1, "model":"other-model"}), Some("other-model"), None, None),
            (json!({"mode":"ask", "body":"Default", "side_chat":true, "revision":1, "model":"", "effort":null}), None, None, None),
        ].into_iter().enumerate() {
            let ack: Value = client.post(&post).json(&body).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            let thread = &ack["thread"];
            let id = thread["id"].as_str().unwrap();
            let msg = &thread["messages"][index];
            let req = tokio::time::timeout(Duration::from_secs(2), dispatched.recv()).await.unwrap().unwrap();
            assert_eq!(req.side_chat_id, id);
            assert_eq!(req.carrier.backend, "codex");
            assert_eq!(req.carrier.model.as_deref(), model);
            assert_eq!(req.carrier.effort.as_deref(), effort);
            assert!(!req.carrier.allow_commands);
            assert_eq!(req.history, previous);
            assert_eq!(msg["body"], body["body"]);
            assert_eq!(msg.get("model"), body.get("model").map(|_| json!(model)).as_ref());
            assert_eq!(msg.get("effort"), body.get("effort"));
            if let Some(file) = file {
                assert_eq!(req.file_ids, [file["id"].as_str().unwrap()]);
                assert_eq!(msg["file_ids"], json!(req.file_ids));
                assert_eq!(msg["files"], json!([{"id":file["id"], "filename":file["filename"],
                    "content_type":"text/plain", "size":6, "created_at":file["created_at"]}]));
            } else {
                assert!(req.file_ids.is_empty() && msg.get("file_ids").is_none() && msg.get("files").is_none());
            }
            let saved = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    updates.recv().await.unwrap();
                    let listed: Value = client.get(&url).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
                    let messages = &listed["threads"][0]["messages"];
                    if messages[index]["reply"]["status"] == "done" { break messages.clone(); }
                }
            }).await.unwrap();
            let mut expected = thread["messages"].clone();
            expected[index]["reply"] = saved[index]["reply"].clone();
            assert_eq!(saved, expected);
            assert_eq!(read_comments_sync(&path)[0]["messages"], saved);
            let question = match index {
                0 => "Why?\n\n[Attached files: table.txt]",
                1 => "[Attached files: notes.txt]",
                _ => body["body"].as_str().unwrap(),
            };
            previous.push((question.to_string(), "Done".to_string()));
            post = format!("{url}/{id}/{}", if index == 0 { "reply" } else { "messages" });
        }
        assert_eq!(svc.store.get_session(&sid).unwrap().unwrap(), parent);
        let side: Value = client.get(format!("{base}/api/sessions/{sid}/side-chat")).send().await.unwrap().json().await.unwrap();
        assert_eq!(side["exchanges"], json!([]));
    }

    #[tokio::test]
    async fn canvas_comment_options_use_the_parent_backend_and_its_server_defaults() {
        let (svc, dir, _) = test_env();
        let (send, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        svc.side_chats.set_executor(Arc::new(move |req| {
            send.send(req).unwrap();
            Box::pin(std::future::pending())
        }));
        let base = spawn(router_with_state(svc.clone()).merge(crate::files_api::router(svc.store.clone()))).await;
        let client = reqwest::Client::new();
        for (backend, mode, model, effort, expected_model, expected_effort) in [
            (Backend::Claude, "edit", Some("opus[1m]"), Some("high"), Some("opus[1m]"), Some("high")),
            (Backend::Cursor, "edit", None, None, None, None),
            (Backend::Gemini, "ask", None, None, Some("gemini-4-argon"), Some("xhigh")),
            (Backend::Gemini, "edit", Some("review"), None, Some("review"), None),
            (Backend::Gemini, "edit", Some("review"), Some("high"), Some("review"), Some("high")),
            (Backend::OpenCode, "ask", Some("local/review"), None, Some("local/review"), None),
            (Backend::OpenCode, "edit", None, None, None, None),
        ] {
            let parent = svc.store.create_session(None, "Parent".into(), backend, None, None,
                Some("parent-model".into()), Some("medium".into())).unwrap();
            let path = provision_session_canvas_dir(dir.path(), &parent.id).unwrap().join("report.canvas.tsx");
            fs::write(path, "export default function Report() { return <h2/> }").unwrap();
            let url = format!("{base}/api/sessions/{}/canvases/report/comments", parent.id);
            let file = upload(&base, &parent.id, "sample.txt").await;
            let parent = svc.store.get_session(&parent.id).unwrap().unwrap();
            let body = json!({"anchor":{"tag":"h2"}, "mode":mode, "side_chat":true, "body":"Check", "revision":1,
                "model":model, "effort":effort, "file_ids":[file["id"]]});
            let ack: Value = client.post(&url).json(&body).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            let req = tokio::time::timeout(Duration::from_secs(2), dispatched.recv()).await.unwrap().unwrap();
            assert_eq!(req.carrier.backend, backend.as_str());
            assert_eq!(json!(req.file_ids), body["file_ids"]);
            assert_eq!(req.carrier.model.as_deref(), expected_model);
            assert_eq!(req.carrier.effort.as_deref(), expected_effort);
            assert_eq!(ack["thread"]["messages"][0].get("model"), body.get("model"));
            assert_eq!(ack["thread"]["messages"][0].get("effort"), body.get("effort"));
            client.delete(format!("{url}/{}", req.side_chat_id)).send().await.unwrap().error_for_status().unwrap();
            assert_eq!(svc.store.get_session(&parent.id).unwrap().unwrap(), parent);
        }
    }

    #[tokio::test]
    async fn canvas_rejects_edits_without_parent_write_permission_before_saving() {
        let (svc, dir, _) = test_env();
        let base = spawn(router_with_state(svc.clone())).await;
        for (backend, patch) in [
            (Backend::Gemini, json!({"gemini_permission_mode":"default"})),
            (Backend::Gemini, json!({"gemini_permission_mode":"plan"})),
            (Backend::OpenCode, json!({"opencode_permission_mode":"plan"})),
            (Backend::Gemini, json!({"permission_mode":"default"})),
            (Backend::OpenCode, json!({"permission_mode":"plan"})),
            (Backend::Codex, json!({"permission_mode":"read-only"})),
        ] {
            let parent = svc.store.create_session(None, "Parent".into(), backend, None, None, None, None).unwrap();
            svc.store.patch_session(&parent.id, &patch).unwrap();
            let path = provision_session_canvas_dir(dir.path(), &parent.id).unwrap().join("report.canvas.tsx");
            fs::write(&path, "export default function Report() { return <h2/> }").unwrap();
            let url = format!("{base}/api/sessions/{}/canvases/report/comments", parent.id);
            let body = json!({"anchor":{"tag":"h2"}, "mode":"edit", "side_chat":true, "body":"Change", "revision":1});
            assert_eq!(reqwest::Client::new().post(&url).json(&body).send().await.unwrap().status(), StatusCode::CONFLICT);
            assert!(read_comments_sync(&path).is_empty());
        }
    }

    #[tokio::test]
    async fn canvas_comment_options_reject_invalid_input_before_persistence_or_dispatch() {
        let (svc, dir, sid) = test_env();
        let path = provision_session_canvas_dir(dir.path(), &sid).unwrap().join("report.canvas.tsx");
        fs::write(&path, "export default function Report() { return <h2/> }").unwrap();
        let other = svc.store.create_session(None, "Other".into(), Backend::Codex, None, None, None, None).unwrap();
        let (send, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        svc.side_chats.set_executor(Arc::new(move |_| {
            send.send(()).unwrap();
            Box::pin(async { unreachable!("invalid comments must not be dispatched") })
        }));
        let base = spawn(router_with_state(svc.clone()).merge(crate::files_api::router(svc.store.clone()))).await;
        let client = reqwest::Client::new();
        let url = format!("{base}/api/sessions/{sid}/canvases/report/comments");
        let uploaded = upload(&base, &sid, "valid.txt").await;
        let foreign = upload(&base, &other.id, "foreign.txt").await;
        let missing = upload(&base, &sid, "gone.txt").await;
        fs::remove_file(missing["path"].as_str().unwrap()).unwrap();
        for opts in [
            json!({"file_ids":[uploaded["id"], foreign["id"]]}), json!({"file_ids":[missing["id"]]}),
            json!({"file_ids":["file_unknown"]}), json!({"file_ids":["../invalid"]}), json!({"file_ids":[1]}),
            json!({"file_ids":null}), json!({"file_ids":vec![&uploaded["id"];21]}),
            json!({"files":[{"path":uploaded["path"]}]}), json!({"body":" ", "file_ids":[]}),
            json!({"model":false}), json!({"model":"--invalid"}), json!({"model":"invalid\nmodel"}),
            json!({"model":"opus[1m]"}), json!({"model":"locked-model"}), json!({"effort":123}),
            json!({"model":"other-model", "effort":"unsupported"}),
            json!({"side_chat":false, "model":null}), json!({"side_chat":false, "file_ids":[uploaded["id"]]}),
        ] {
            let mut body = json!({"anchor":{"tag":"h2"}, "mode":"ask", "body":"Why?", "side_chat":true, "revision":1});
            body.as_object_mut().unwrap().extend(opts.as_object().unwrap().clone());
            assert_eq!(client.post(&url).json(&body).send().await.unwrap().status(), StatusCode::BAD_REQUEST, "{opts}");
        }
        assert!(read_comments_sync(&path).is_empty());
        assert!(dispatched.try_recv().is_err());
    }

    #[tokio::test]
    async fn another_thread_can_ask_while_two_edits_to_the_same_file_are_serialized() {
        let (svc, dir, sid) = test_env();
        let path = provision_session_canvas_dir(dir.path(), &sid).unwrap().join("report.canvas.tsx");
        fs::write(&path, "export default function Report() { return <h2>Results</h2> }").unwrap();
        let (send, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        svc.side_chats.set_executor(Arc::new(move |request| {
            let (finish, wait) = tokio::sync::oneshot::channel();
            send.send((request.side_chat_id, finish)).unwrap();
            Box::pin(async move {
                let _ = wait.await;
                Err((StatusCode::SERVICE_UNAVAILABLE, "provider echoed private prompt".into()))
            })
        }));
        let base = spawn(router_with_state(svc)).await;
        let url = format!("{base}/api/sessions/{sid}/canvases/report/comments");
        let client = reqwest::Client::new();
        let post = async |mode: &str| {
            let body = json!({"anchor":{"tag":"h2"}, "side_chat":true, "mode":mode, "body":"Check", "revision":4});
            let result: Value = client.post(&url).json(&body).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            result["thread"]["id"].as_str().unwrap().to_string()
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let first = post("edit").await;
            let (editor, finish) = dispatched.recv().await.unwrap();
            assert_eq!(editor, first);
            let second = post("edit").await;
            let ask = post("ask").await;
            let (reader, _reading) = dispatched.recv().await.unwrap();
            assert_eq!(reader, ask);
            finish.send(()).unwrap();
            let (editor, _editing) = dispatched.recv().await.unwrap();
            assert_eq!(editor, second);
            let state: Value = client.get(&url).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            assert_eq!(state["threads"][0]["messages"][0]["reply"]["status"], "failed");
            assert!(!state.to_string().contains("private prompt"));
            assert_eq!(state["threads"][2]["messages"][0]["reply"]["status"], "running");
            client.delete(format!("{base}/api/sessions/{sid}/canvases/report")).send().await.unwrap().error_for_status().unwrap();
            assert!(!path.exists());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn canvas_crud_concurrency_state_comments_runtime_and_rewind() {
        let (svc, dir, sid) = test_env();
        let mut rx = svc.subscribe();
        let hook_hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let hh = hook_hits.clone();
        svc.set_side_chat_hook(Some(Arc::new(move |s, t, m, _| { hh.lock().push(format!("{s}:{t}:{m}")); Ok(json!({"ok": true})) })));
        let base = spawn(router_with_state(svc.clone())).await;
        let client = reqwest::Client::new();

        assert_eq!(client.get(format!("{base}/api/sessions/missing/canvases")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        let cdir = provision_session_canvas_dir(dir.path(), &sid).unwrap();
        assert!(cdir.join("AUTHORING.md").is_file() && cdir.join("sdk.d.ts").is_file());
        let src = "import React from '@zed/canvas'; export default function Report() { return <div />; }\n";
        fs::write(cdir.join("demo.canvas.tsx"), src).unwrap();

        let list_res = client.get(format!("{base}/api/sessions/{sid}/canvases")).send().await.unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let etag = list_res.headers().get("etag").unwrap().to_str().unwrap().to_string();
        let list_json: Value = list_res.json().await.unwrap();
        assert_eq!(list_json["canvases"][0]["name"], "demo");
        assert!(list_json["capability"].is_object());
        assert_eq!(client.get(format!("{base}/api/sessions/{sid}/canvases")).header("if-none-match", etag).send().await.unwrap().status(), StatusCode::NOT_MODIFIED);

        let rec_no_src: Value = client.get(format!("{base}/api/sessions/{sid}/canvases/demo?source=false")).send().await.unwrap().json().await.unwrap();
        assert!(rec_no_src.get("source").is_none());
        let rev = rec_no_src["revision"].as_u64().unwrap();

        let conflict = client.put(format!("{base}/api/sessions/{sid}/canvases/demo/source")).json(&json!({ "source": src, "base_revision": 1 })).send().await.unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let ok_put = client.put(format!("{base}/api/sessions/{sid}/canvases/demo/source")).json(&json!({ "source": format!("{src}// v2\n"), "base_revision": rev })).send().await.unwrap();
        assert_eq!(ok_put.status(), StatusCode::OK);

        let too_big = "x".repeat(MAX_STATE_BYTES + 10);
        match client.put(format!("{base}/api/sessions/{sid}/canvases/demo/state")).json(&json!({ "state": { "big": too_big } })).send().await {
            Ok(resp) => assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE),
            Err(err) => assert!(err.is_request() || err.is_body(), "unexpected transport error on oversized state: {err}"),
        }
        assert_eq!(client.put(format!("{base}/api/sessions/{sid}/canvases/demo/state")).json(&json!({ "state": { "tab": 2 } })).send().await.unwrap().status(), StatusCode::OK);
        let st: Value = client.get(format!("{base}/api/sessions/{sid}/canvases/demo/state")).send().await.unwrap().json().await.unwrap();
        assert_eq!(st["state"]["tab"], 2);

        let created: Value = client.post(format!("{base}/api/sessions/{sid}/canvases/demo/comments"))
            .json(&json!({ "anchor": { "canvas_id": "sec1", "tag": "div", "text": "Title" }, "mode": "ask", "body": "Why?", "revision": rev, "side_chat": true }))
            .send().await.unwrap().json().await.unwrap();
        let cid = created["thread"]["id"].as_str().unwrap().to_string();
        assert_eq!(hook_hits.lock().len(), 1);
        assert_eq!(rx.try_recv().unwrap()["type"], "canvas_comments_updated");
        assert_eq!(client.post(format!("{base}/api/sessions/{sid}/canvases/demo/comments/{cid}/reply")).json(&json!({ "mode": "edit", "body": "Fix", "revision": rev })).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.patch(format!("{base}/api/sessions/{sid}/canvases/demo/comments/{cid}")).json(&json!({ "status": "resolved" })).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.delete(format!("{base}/api/sessions/{sid}/canvases/demo/comments/{cid}")).send().await.unwrap().status(), StatusCode::OK);

        assert_eq!(client.get(format!("{base}/api/canvas-runtime/..%2Fsecret")).send().await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(client.get(format!("{base}/api/canvas-runtime/unknown.js")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        if svc.runtime_dir.is_some() {
            let asset = client.get(format!("{base}/api/canvas-runtime/shell.html")).send().await.unwrap();
            assert_eq!(asset.status(), StatusCode::OK);
            assert_eq!(asset.headers().get("x-content-type-options").unwrap(), "nosniff");
        }

        snapshot_session_canvases(dir.path(), &sid, "run1").unwrap();
        fs::write(cdir.join("extra.canvas.tsx"), src).unwrap();
        snapshot_session_canvases(dir.path(), &sid, "run2").unwrap();
        let rep = restore_session_canvases(dir.path(), &sid, &["run1".into()], &["run2".into()]).unwrap();
        assert_eq!(rep.removed, vec!["extra".to_string()]);

        assert_eq!(client.delete(format!("{base}/api/sessions/{sid}/canvases/demo")).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/sessions/{sid}/canvases/demo")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    }

    fn locate_test_runtime_dir() -> Option<PathBuf> {
        discover_runtime_dir().or_else(|| {
            let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../server/canvas_runtime");
            p.is_dir().then_some(p)
        })
    }

    fn node_eval_iife(js: &str, check_script: &str) -> Option<String> {
        let script = format!(
            r#"
globalThis.__zedCanvasModules = {{
  "@zed/canvas": {{
    Card: function Card(props) {{ return {{ tag: "Card", props }}; }},
    Text: function Text(props) {{ return {{ tag: "Text", props }}; }},
    Stack: function Stack(props) {{ return {{ tag: "Stack", props }}; }},
    useState: (v) => [v, () => {{}}],
  }},
  "react/jsx-runtime": {{
    Fragment: "Symbol(Fragment)",
    jsx: (type, props, key) => ({{ $$typeof: "el", type: typeof type === "function" ? type.name : type, props, key: key ?? null }}),
    jsxs: (type, props, key) => ({{ $$typeof: "el", type: typeof type === "function" ? type.name : type, props, key: key ?? null }}),
  }},
  "react": {{
    createElement: (type, props, ...children) => ({{ $$typeof: "el", type: typeof type === "function" ? type.name : type, props: {{ ...(props || {{}}), children }}, key: props?.key ?? null }}),
  }},
}};
{js}
{check_script}
"#
        );
        let out = Command::new("node").arg("-e").arg(&script).output().ok()?;
        assert!(
            out.status.success(),
            "node execution failed:\nstdout: {}\nstderr: {}\ncompiled js:\n{js}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    #[test]
    fn oxc_compiles_tsx_executes_in_node_and_validates_rules() {
        let rt = locate_test_runtime_dir();

        // Capability is always available even without runtime_dir (backed by embedded runtime assets)
        let cap_none = capability(None);
        assert!(cap_none.available);
        let ver_none = cap_none.runtime_version.as_deref().unwrap_or("");
        assert_eq!(ver_none.len(), 64, "expected sha256 runtime_version, got: {ver_none}");
        assert!(ver_none.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(cap_none.runtime_version, runtime_version(None));

        // 1. Full TSX with interfaces, generics, Fragment, destructured & aliased imports, type import
        let rich_tsx = r#"
import { Card, Stack, Text as CanvasText, ChartSeries } from '@zed/canvas';
import type { Tone } from '@zed/canvas';

interface Metric<T> {
  label: string;
  value: T;
  tone?: Tone;
  series?: ChartSeries;
}

export const helper = <T,>(items: Metric<T>[]): number => items.length;

export default function Report(props: { title?: string }) {
  const rows: Metric<number>[] = [{ label: "Latency", value: 42 }];
  return (
    <>
      <Stack gap={8}>
        <Card>
          <CanvasText>{`${props.title ?? "Summary"}: ${helper(rows)}`}</CanvasText>
        </Card>
      </Stack>
    </>
  );
}
"#;
        // Warm up once, then assert < 5ms compilation time
        let _ = compile_canvas_oxc(rich_tsx, rt.as_deref()).unwrap();
        let t0 = std::time::Instant::now();
        let js = compile_canvas_oxc(rich_tsx, rt.as_deref()).unwrap();
        let elapsed = t0.elapsed();
        assert!(js.contains("var CanvasModule = (() => {"));
        assert!(js.contains("globalThis.__zedCanvasModules[\"@zed/canvas\"]"));
        assert!(js.contains("globalThis.__zedCanvasModules[\"react/jsx-runtime\"]"));
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "oxc compile took unexpectedly long: {elapsed:?}"
        );

        if let Some(out) = node_eval_iife(
            &js,
            r#"
if (typeof CanvasModule.default !== 'function') throw new Error('default not function');
if (typeof CanvasModule.helper !== 'function') throw new Error('named helper missing');
const tree = CanvasModule.default({ title: 'Q4' });
console.log(JSON.stringify(tree));
"#,
        ) {
            let tree: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(tree["type"], "Symbol(Fragment)");
            assert_eq!(tree["props"]["children"]["type"], "Stack");
            assert_eq!(tree["props"]["children"]["props"]["gap"], 8);
            assert_eq!(tree["props"]["children"]["props"]["children"]["type"], "Card");
            assert_eq!(
                tree["props"]["children"]["props"]["children"]["props"]["children"]["props"]["children"],
                "Q4: 1"
            );
        }

        // 2. Test all other export default & import forms
        let cases = [
            (
                "anon_fn",
                "import * as SDK from '@zed/canvas'; export default function() { return <SDK.Text>anon</SDK.Text>; }",
                "if (typeof CanvasModule.default !== 'function') throw new Error('fail'); console.log(CanvasModule.default().props.children);",
                "anon",
            ),
            (
                "arrow_expr",
                "import { Text } from '@zed/canvas'; export default () => <Text>arrow</Text>;",
                "console.log(CanvasModule.default().props.children);",
                "arrow",
            ),
            (
                "named_as_default",
                "import Def, { Text } from '@zed/canvas'; function MyView() { return <Text>{typeof Def}</Text>; } export { MyView as default };",
                "console.log(CanvasModule.default().props.children);",
                "object",
            ),
            (
                "default_class",
                "export default class Box { render() { return 'cls'; } }",
                "console.log(new CanvasModule.default().render());",
                "cls",
            ),
        ];
        for (name, src, check, expected) in cases {
            let compiled = compile_canvas_oxc(src, rt.as_deref())
                .unwrap_or_else(|e| panic!("case {name} failed: {e}"));
            if let Some(got) = node_eval_iife(&compiled, check) {
                assert_eq!(got, expected, "runtime mismatch for case {name}");
            }
        }

        // 3. Unsupported import rejected with exact message
        let bad_imp = compile_canvas_oxc(
            "import fs from 'node:fs'; export default function R() { return <div />; }",
            rt.as_deref(),
        )
        .unwrap_err();
        assert_eq!(bad_imp, "Unsupported Canvas import: node:fs. Import only from @zed/canvas.");

        let bad_reexp = compile_canvas_oxc(
            "export { foo } from 'lodash'; export default function R() { return <div />; }",
            rt.as_deref(),
        )
        .unwrap_err();
        assert_eq!(bad_reexp, "Unsupported Canvas import: lodash. Import only from @zed/canvas.");

        // 4. Missing default export rejected with exact message
        let no_def = compile_canvas_oxc("export const x = 1;", rt.as_deref()).unwrap_err();
        assert_eq!(no_def, "Canvas must default-export a React component.");

        // 5. Syntax error includes L<line>:<col>
        let syn_err = compile_canvas_oxc(
            "import { Text } from '@zed/canvas';\nexport default function R() {\n  return <Text>{(</Text>;\n}\n",
            rt.as_deref(),
        )
        .unwrap_err();
        assert!(
            syn_err.starts_with('L') && syn_err.contains(':'),
            "expected L<line>:<col> diagnostic, got: {syn_err}"
        );
    }

    #[test]
    fn bench_oxc_vs_node_compile_canvas() {
        let rt = locate_test_runtime_dir();
        let src = r#"
import { Card, CardBody, CardHeader, Stack, Stat, Row, Text, Table, useState } from '@zed/canvas';

interface RowItem {
  name: string;
  latencyMs: number;
  ok: boolean;
}

const DATA: RowItem[] = [
  { name: "git-status", latencyMs: 1.4, ok: true },
  { name: "git-refs", latencyMs: 0.9, ok: true },
  { name: "canvas-compile", latencyMs: 0.6, ok: true },
];

export default function PerfReport() {
  const [onlyOk, setOnlyOk] = useState(false);
  const rows = onlyOk ? DATA.filter((d) => d.ok) : DATA;
  return (
    <Stack gap={12}>
      <Card>
        <CardHeader title="Native Rust Engine" subtitle="Oxc + Gix" />
        <CardBody>
          <Row gap={12}>
            <Stat label="Benchmarks" value={String(rows.length)} tone="success" />
            <Text>{onlyOk ? "Filtered" : "All"}</Text>
          </Row>
          <Table
            headers={["Operation", "Latency (ms)"]}
            rows={rows.map((r) => [r.name, String(r.latencyMs)])}
          />
        </CardBody>
      </Card>
    </Stack>
  );
}
"#;
        // Warm up oxc once
        let js_oxc = compile_canvas_oxc(src, rt.as_deref()).unwrap();
        assert!(js_oxc.contains("CanvasModule"));

        let oxc_iters = 50;
        let t_oxc = std::time::Instant::now();
        for _ in 0..oxc_iters {
            let out = compile_canvas_oxc(src, rt.as_deref()).unwrap();
            assert!(!out.is_empty());
        }
        let oxc_ms_per_iter = t_oxc.elapsed().as_secs_f64() * 1000.0 / oxc_iters as f64;

        // Run node compile.cjs benchmark if runtime_dir + node are available
        let (node_js, node_diag, node_ran) = compile_canvas_node(rt.as_deref(), src);
        if node_ran && node_diag.is_none() && !node_js.is_empty() {
            let node_iters = 3;
            let t_node = std::time::Instant::now();
            for _ in 0..node_iters {
                let (out, diag, ok) = compile_canvas_node(rt.as_deref(), src);
                assert!(ok && diag.is_none() && !out.is_empty());
            }
            let node_ms_per_iter = t_node.elapsed().as_secs_f64() * 1000.0 / node_iters as f64;
            let speedup = node_ms_per_iter / oxc_ms_per_iter.max(1e-6);
            println!(
                "[BENCH canvas_api] oxc={oxc_ms_per_iter:.3}ms/iter ({oxc_iters} iters) vs node_compile_cjs={node_ms_per_iter:.1}ms/iter ({node_iters} iters) => {speedup:.1}x speedup"
            );
            assert!(oxc_ms_per_iter < node_ms_per_iter);
        } else {
            println!(
                "[BENCH canvas_api] oxc={oxc_ms_per_iter:.3}ms/iter ({oxc_iters} iters); node compile.cjs unavailable ({node_diag:?})"
            );
        }
    }

    #[test]
    fn prompt_section_and_check_canvas_file_work() {
        let dir = tempfile::tempdir().unwrap();
        let literal = prompt_section(dir.path(), "sess_canvas_1", None);
        let expected_dir = canvas_dir_for_session(dir.path(), "sess_canvas_1").unwrap();
        assert!(literal.contains("## Canvas"));
        assert!(literal.contains(&expected_dir.to_string_lossy().to_string()));
        assert!(literal.contains("AUTHORING.md") && literal.contains("sdk.d.ts"));
        assert!(literal.contains("canvas check"));
        assert!(expected_dir.join("AUTHORING.md").is_file());
        assert!(expected_dir.join("sdk.d.ts").is_file());

        let labeled = prompt_section(dir.path(), "sess_canvas_1", Some("$AGENTSDOCK_CANVAS_DIR"));
        assert!(labeled.contains("managed Canvas directory: $AGENTSDOCK_CANVAS_DIR"));
        assert!(labeled.contains("$AGENTSDOCK_CANVAS_DIR/AUTHORING.md"));
        assert!(!labeled.contains("sess_canvas_1"));

        let ok_file = expected_dir.join("demo.canvas.tsx");
        fs::write(
            &ok_file,
            "import { Stack, Text } from '@zed/canvas';\nexport default function Demo() { return <Stack><Text>hi</Text></Stack>; }\n",
        )
        .unwrap();
        let (code_ok, out_ok, err_ok) = check_canvas_file(&ok_file, discover_runtime_dir().as_deref());
        assert_eq!(code_ok, 0, "valid canvas should pass check: stdout={out_ok} stderr={err_ok}");
        assert!(out_ok.contains("OK:"));

        let bad_file = expected_dir.join("broken.canvas.tsx");
        fs::write(&bad_file, "import lodash from 'lodash'; export default function B() { return null; }\n").unwrap();
        let (code_bad, out_bad, _) = check_canvas_file(&bad_file, discover_runtime_dir().as_deref());
        assert_eq!(code_bad, 1);
        assert!(out_bad.contains("Unsupported") || out_bad.contains("@zed/canvas"), "got: {out_bad}");
    }
}
