//! Antigravity CLI (`agy`) local SQLite conversation store, online backup,
//! fork/rewind copy helpers, memory-seed fallback, and `/api/sessions/:id/gemini/goal` routes.

use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, GoalState, Session};
use anyhow::{anyhow, bail, Result};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

pub const CONTEXT_LABEL: &str = "AgentsDock Gemini turn context";
pub const USER_INPUT_STEP: i64 = 14;
pub const MAX_FORK_MEMORY_CHARS: usize = 32_000;

pub const ISOLATED_SHARED_ENTRIES: &[&str] = &[
    "brain", "builtin", "mcp", "settings.json", "bin",
    "annotations", "implicit", "updater", "installation_id",
];

pub const REVIVAL_STATE_FILES: &[&str] = &[
    "jetbox_summaries_proto.pb",
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "conversation_summaries.db-journal",
    "jetski_state.pbtxt",
];

const FORK_INTERNAL_PURPOSES: &[&str] = &[
    "restart_resume",
    "title_generation",
    "cross_chat_handoff_delivery",
    "chat_mailbox_wake",
    "handoff_digest_delivery",
    "side_chat",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredConversation {
    pub session_id: String,
    pub path: PathBuf,
    pub trajectory_id: Option<String>,
    pub prompt_count: usize,
    pub size_bytes: u64,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeminiGoalRecord {
    pub objective: String,
    pub status: String,
    pub set_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

fn goal_registry() -> &'static Mutex<HashMap<String, Option<GeminiGoalRecord>>> {
    static GOALS: OnceLock<Mutex<HashMap<String, Option<GeminiGoalRecord>>>> = OnceLock::new();
    GOALS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn get_cached_gemini_goal(session_id: &str) -> Option<GeminiGoalRecord> {
    goal_registry().lock().get(session_id).cloned().flatten()
}

pub fn set_cached_gemini_goal(session_id: &str, goal: Option<GeminiGoalRecord>) {
    goal_registry().lock().insert(session_id.to_string(), goal);
}

/// Restart-safe read of a Gemini chat's persisted goal state:
/// prefers the live in-memory cache, then falls back to `sess.gemini_goal` or `sess.goal` in SQLite.
pub fn get_gemini_goal(store: &ServerStore, session_id: &str) -> Option<GeminiGoalRecord> {
    if let Some(cached) = get_cached_gemini_goal(session_id) {
        return Some(cached);
    }
    let sess = store.get_session(session_id).ok().flatten()?;
    if let Some(ref raw) = sess.gemini_goal {
        if let Ok(rec) = serde_json::from_value::<GeminiGoalRecord>(raw.clone()) {
            return Some(rec);
        }
    }
    sess.goal.map(|g| GeminiGoalRecord {
        objective: g.objective,
        status: g.status,
        set_at: g.updated_at.unwrap_or_else(|| Utc::now().to_rfc3339()),
        ended_at: None,
    })
}

/// Validate a canonical lowercase hyphenated UUID string.
pub fn valid_session_id(value: &str) -> Option<String> {
    Uuid::parse_str(value).ok().map(|u| u.hyphenated().to_string()).filter(|c| c == value)
}

pub fn store_dir(home: &Path) -> PathBuf {
    home.join(".gemini").join("antigravity-cli")
}

pub fn conversation_path(home: &Path, native_id: &str) -> Result<PathBuf> {
    if valid_session_id(native_id).is_none() {
        bail!("Invalid Antigravity conversation id.");
    }
    Ok(store_dir(home).join("conversations").join(format!("{native_id}.db")))
}

/// Wrap context/memory with exact Unicode character length for collision-free extraction.
pub fn build_memory_augmented_prompt(label: &str, memory: &str, prompt: &str) -> String {
    let char_len = memory.chars().count();
    format!("[{label}; chars={char_len}]\n{memory}\n[End {label}]\n\n[Current user prompt]\n{prompt}")
}

/// Strip `[AgentsDock Gemini turn context; chars=N]` envelope if present.
pub fn user_prompt_text(content: &str) -> String {
    let prefix_head = format!("[{CONTEXT_LABEL}; chars=");
    let Some(rest) = content.strip_prefix(&prefix_head) else { return content.to_string(); };
    let Some(close_idx) = rest.find("]\n") else { return content.to_string(); };
    let digits = &rest[..close_idx];
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return content.to_string();
    }
    let Ok(expected_chars) = digits.parse::<usize>() else { return content.to_string(); };
    let body = &rest[close_idx + 2..];
    let (mut byte_idx, mut counted) = (0usize, 0usize);
    for (idx, ch) in body.char_indices() {
        if counted == expected_chars {
            byte_idx = idx;
            break;
        }
        counted += 1;
        byte_idx = idx + ch.len_utf8();
    }
    if counted != expected_chars {
        return content.to_string();
    }
    let boundary = format!("\n[End {CONTEXT_LABEL}]\n\n[Current user prompt]\n");
    body[byte_idx..].strip_prefix(&boundary).map(ToString::to_string).unwrap_or_else(|| content.to_string())
}

/// Parse `/goal <objective>` from a user prompt (returns `None` for `/goal clear` or empty).
pub fn gemini_goal_objective(prompt: &str) -> Option<String> {
    let cleaned = strip_chat_route_blocks(prompt);
    let rest = cleaned.trim().strip_prefix("/goal")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let obj = rest.trim();
    if obj.is_empty() || obj.eq_ignore_ascii_case("clear") {
        return None;
    }
    Some(obj.chars().take(4000).collect())
}

pub(crate) fn strip_chat_route_blocks(prompt: &str) -> String {
    let mut text = prompt.to_string();
    for (start_marker, end_marker) in [
        ("[AgentsDock chat reference routes]", "[/AgentsDock chat reference routes]"),
        ("[AgentsDock chat reference routes]", "[End AgentsDock chat reference routes]"),
        ("[AgentsDock @chat routes]", "[/AgentsDock @chat routes]"),
        ("[AgentsDock @chat routes]", "[End AgentsDock @chat routes]"),
    ] {
        while let Some(start) = text.find(start_marker) {
            if let Some(rel_end) = text[start..].find(end_marker) {
                let end = start + rel_end + end_marker.len();
                let mut head = text[..start].trim_end().to_string();
                let tail = text[end..].trim_start();
                if !head.is_empty() && !tail.is_empty() {
                    head.push_str("\n\n");
                }
                head.push_str(tail);
                text = head;
            } else {
                text = text[..start].trim_end().to_string();
                break;
            }
        }
    }
    text
}

/// Verify the Antigravity conversation SQLite schema before reading or modifying rows.
pub fn check_schema(conn: &Connection) -> Result<()> {
    const REQUIRED: &[(&str, &[&str])] = &[
        ("trajectory_meta", &["trajectory_id", "cascade_id"]),
        ("steps", &["idx", "step_type"]),
        ("executor_metadata", &["idx"]),
    ];
    for (table, expected_cols) in REQUIRED {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols: HashSet<String> = stmt.query_map([], |r| r.get::<_, String>(1))?.filter_map(|r| r.ok()).collect();
        if expected_cols.iter().any(|col| !cols.contains(*col)) {
            bail!("Unsupported Antigravity conversation store.");
        }
    }
    Ok(())
}

/// Perform a true SQLite Online Backup (`sqlite3_backup_init/step/finish`) safe under WAL writers.
pub fn sqlite_online_backup(src: &Connection, dst: &mut Connection) -> Result<()> {
    sqlite_online_backup_cancellable(src, dst, None)
}

/// Cancellable variant of `sqlite_online_backup`: stops cleanly between 256-page steps when
/// `cancel` is set, preventing large NFS SQLite copies from stalling turn cancellation.
pub fn sqlite_online_backup_cancellable(
    src: &Connection,
    dst: &mut Connection,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    use rusqlite::ffi;
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        bail!("sqlite backup cancelled");
    }
    let main_name = CString::new("main").expect("static CString");
    // SAFETY: `src` and `dst` are valid live SQLite connections; `sqlite3_backup_finish` always runs.
    unsafe {
        let backup = ffi::sqlite3_backup_init(dst.handle(), main_name.as_ptr(), src.handle(), main_name.as_ptr());
        if backup.is_null() {
            bail!("sqlite3_backup_init failed (code {})", ffi::sqlite3_errcode(dst.handle()));
        }
        let mut rc = ffi::SQLITE_OK;
        let mut retries = 0u32;
        let mut cancelled = false;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                cancelled = true;
                break;
            }
            rc = ffi::sqlite3_backup_step(backup, 256);
            if rc == ffi::SQLITE_DONE { break; }
            if rc == ffi::SQLITE_OK { continue; }
            if (rc == ffi::SQLITE_BUSY || rc == ffi::SQLITE_LOCKED) && retries < 200 {
                retries += 1;
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            break;
        }
        let finish_rc = ffi::sqlite3_backup_finish(backup);
        if cancelled { bail!("sqlite backup cancelled"); }
        if rc != ffi::SQLITE_DONE { bail!("sqlite3_backup_step failed (code {rc})"); }
        if finish_rc != ffi::SQLITE_OK { bail!("sqlite3_backup_finish failed (code {finish_rc})"); }
    }
    Ok(())
}

fn create_private_file(path: &Path) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let _ = opts.open(path)?;
    Ok(())
}

/// Atomically copy a conversation SQLite DB via online backup (checkpointing WAL frames).
pub fn backup_conversation_file(source: &Path, target: &Path) -> Result<()> {
    backup_conversation_file_cancellable(source, target, None)
}

/// Cancellable variant of `backup_conversation_file` that cleans up its `.tmp` file on abort.
pub fn backup_conversation_file_cancellable(
    source: &Path,
    target: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        bail!("sqlite backup cancelled");
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = target.with_file_name(format!(
        ".{}.{}.tmp",
        target.file_name().and_then(|n| n.to_str()).unwrap_or("conv"),
        Uuid::new_v4().simple()
    ));
    let res = (|| -> Result<()> {
        create_private_file(&tmp)?;
        if std::fs::metadata(source)?.len() > 0 {
            let src = Connection::open_with_flags(
                source,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            src.busy_timeout(Duration::from_secs(10))?;
            let mut dst = Connection::open(&tmp)?;
            sqlite_online_backup_cancellable(&src, &mut dst, cancel)?;
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            bail!("sqlite backup cancelled");
        }
        std::fs::rename(&tmp, target)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(PathBuf::from(format!("{}{}", target.display(), suffix)));
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Count how many user prompts (`step_type = 14`) a conversation holds.
pub fn prompt_count(home: &Path, native_id: &str) -> Result<usize> {
    let path = conversation_path(home, native_id)?;
    if !path.is_file() {
        bail!("Antigravity conversation not found: {}", path.display());
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    check_schema(&conn)?;
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM steps WHERE step_type = ?1",
        [USER_INPUT_STEP],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

/// Remove a conversation DB, SQLite sidecars, and its `brain/<id>` directory.
pub fn remove_copy_files(home: &Path, copy_id: &str) -> Result<()> {
    let path = conversation_path(home, copy_id)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(PathBuf::from(format!("{}{}", path.display(), suffix)));
    }
    let brain_dir = store_dir(home).join("brain").join(copy_id);
    if brain_dir.exists() {
        let _ = std::fs::remove_dir_all(brain_dir);
    }
    Ok(())
}

/// Copy a conversation under a new UUID (or `copy_id`), optionally truncating to the first `prompts`.
pub fn copy_conversation(
    home: &Path,
    source_id: &str,
    prompts: Option<usize>,
    copy_id: Option<&str>,
) -> Result<String> {
    let source = conversation_path(home, source_id)?;
    if !source.is_file() {
        bail!("Antigravity conversation not found: {}", source.display());
    }
    let target_id = match copy_id {
        Some(id) => valid_session_id(id).ok_or_else(|| anyhow!("Invalid Antigravity copy conversation id."))?,
        None => Uuid::new_v4().hyphenated().to_string(),
    };
    let target = conversation_path(home, &target_id)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let op = (|| -> Result<()> {
        let src_check = Connection::open_with_flags(
            &source,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        check_schema(&src_check)?;
        drop(src_check);

        // Fast path: APFS `clonefile` / Linux `FICLONE` zero-copy CoW clone of the DB file (<1ms);
        // falls back transparently to SQLite online backup when an active writer holds a WAL.
        let cloned = crate::cow_clone::clone_sqlite_db_or_defer(&source, &target).unwrap_or(false);
        let dst = if cloned {
            Connection::open(&target)?
        } else {
            create_private_file(&target)?;
            let src = Connection::open_with_flags(
                &source,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let mut d = Connection::open(&target)?;
            sqlite_online_backup(&src, &mut d)?;
            d
        };
        if let Some(keep_prompts) = prompts {
            let starts: Vec<i64> = {
                let mut stmt = dst.prepare("SELECT idx FROM steps WHERE step_type = ?1 ORDER BY idx")?;
                let rows = stmt.query_map([USER_INPUT_STEP], |r| r.get::<_, i64>(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            if keep_prompts == 0 || keep_prompts >= starts.len() {
                bail!("The conversation has no prompt to cut the copy before.");
            }
            dst.execute("DELETE FROM steps WHERE idx >= ?1", [starts[keep_prompts]])?;
            dst.execute("DELETE FROM executor_metadata WHERE idx >= ?1", [keep_prompts as i64])?;
        }
        let new_traj = Uuid::new_v4().hyphenated().to_string();
        dst.execute(
            "UPDATE trajectory_meta SET cascade_id = ?1, trajectory_id = ?2",
            rusqlite::params![&target_id, &new_traj],
        )?;
        let brain_src = store_dir(home).join("brain").join(source_id);
        if brain_src.is_dir() {
            let brain_dst = store_dir(home).join("brain").join(&target_id);
            if let Some(parent) = brain_dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = crate::cow_clone::clone_dir_or_copy(&brain_src, &brain_dst)?;
        }
        Ok(())
    })();

    if let Err(err) = op {
        let _ = remove_copy_files(home, &target_id);
        return Err(err);
    }
    Ok(target_id)
}

/// Delete a conversation via `agy conversations clean --yes <id>` (if given) and clean remaining files.
pub fn delete_conversation(executable: Option<&str>, home: &Path, native_id: &str) -> Result<()> {
    if valid_session_id(native_id).is_none() {
        bail!("Invalid Antigravity conversation id.");
    }
    if let Some(bin) = executable.filter(|b| !b.trim().is_empty()) {
        let _ = std::process::Command::new(bin)
            .args(["conversations", "clean", "--yes", native_id])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    remove_copy_files(home, native_id)
}

/// Inspect the local Antigravity conversation SQLite store without launching a model turn.
pub fn read_store(home: &Path) -> Result<Vec<StoredConversation>> {
    let conv_dir = store_dir(home).join("conversations");
    if !conv_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(&conv_dir)?.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".db")) else {
            continue;
        };
        let Some(sid) = valid_session_id(stem) else { continue };
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() { continue; }
        let updated_at = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| chrono::DateTime::<Utc>::from_timestamp(d.as_secs() as i64, d.subsec_nanos()))
            .map(|dt| dt.to_rfc3339());
        let (trajectory_id, prompt_count) = match Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(conn) if check_schema(&conn).is_ok() => {
                let tid = conn.query_row("SELECT trajectory_id FROM trajectory_meta LIMIT 1", [], |r| r.get(0)).ok();
                let cnt: i64 = conn.query_row("SELECT count(*) FROM steps WHERE step_type = ?1", [USER_INPUT_STEP], |r| r.get(0)).unwrap_or(0);
                (tid, cnt.max(0) as usize)
            }
            _ => (None, 0),
        };
        rows.push(StoredConversation { session_id: sid, path, trajectory_id, prompt_count, size_bytes: meta.len(), updated_at });
    }
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.session_id.cmp(&b.session_id)));
    Ok(rows)
}

fn compact_memory_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars.saturating_sub(16)).collect();
    format!("{head}\n[...truncated]")
}

/// Build a compact `[AgentsDock memory fork]` fallback seed when the native conversation DB is absent.
pub fn build_fork_memory(
    parent: &Session,
    events: &[Event],
    reason: Option<&str>,
    exclude_run_id: Option<&str>,
) -> String {
    let mut lines: Vec<String> = vec![
        "[AgentsDock memory fork]".into(),
        "This is a fresh provider thread seeded from a compact memory dump because the original provider-level fork was unavailable.".into(),
        "Use this memory as background context. Do not treat it as a new user request.".into(),
        String::new(),
        format!("Parent AgentsDock session: {}", parent.id),
        format!("Parent title: {}", if parent.title.trim().is_empty() { "Untitled" } else { parent.title.trim() }),
        format!("Backend: {}", parent.backend.as_str()),
        format!("Working directory: {}", parent.cwd.as_deref().unwrap_or("")),
    ];
    if let Some(pid) = parent.provider_session_id.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("Original provider session/thread: {pid}"));
    }
    if let Some(r) = reason.filter(|s| !s.trim().is_empty()) {
        lines.push(format!("Fork fallback reason: {}", compact_memory_text(r, 800)));
    }
    lines.push(String::new());
    lines.push("Recent rough conversation:".into());

    let internal_runs: HashSet<String> = events.iter()
        .filter(|e| e.purpose.as_deref().map(|p| FORK_INTERNAL_PURPOSES.contains(&p)).unwrap_or(false))
        .filter_map(|e| e.run_id.clone())
        .filter(|r| !r.trim().is_empty())
        .collect();

    let mut merged: Vec<Event> = Vec::with_capacity(events.len());
    for ev in events {
        let is_delta = ev.event_type == "assistant_text"
            && (ev.delta == Some(true) || ev.extra.get("delta").and_then(|v| v.as_bool()) == Some(true));
        let item_id = ev.item_id.as_deref().or_else(|| ev.extra.get("item_id").and_then(|v| v.as_str()));
        if is_delta {
            if let Some(last) = merged.last_mut() {
                let last_item = last.item_id.as_deref().or_else(|| last.extra.get("item_id").and_then(|v| v.as_str()));
                if last.event_type == "assistant_text" && last.run_id == ev.run_id && item_id.is_some() && last_item == item_id {
                    if let Some(chunk) = ev.text.as_deref() {
                        last.text.get_or_insert_with(String::new).push_str(chunk);
                    }
                    continue;
                }
            }
        }
        merged.push(ev.clone());
    }

    let mut useful: VecDeque<&Event> = VecDeque::with_capacity(160);
    for ev in &merged {
        let rid = ev.run_id.as_deref().unwrap_or("").trim();
        if exclude_run_id.map(|x| x == rid).unwrap_or(false)
            || ev.purpose.as_deref().map(|p| FORK_INTERNAL_PURPOSES.contains(&p)).unwrap_or(false)
            || (!rid.is_empty() && internal_runs.contains(rid))
        {
            continue;
        }
        if matches!(ev.event_type.as_str(), "turn_started" | "turn_steered" | "assistant_text" | "assistant_message" | "turn_finished" | "artifact_created")
            || (ev.event_type == "reasoning_summary" && ev.phase.as_deref() == Some("commentary"))
        {
            if useful.len() == 160 { useful.pop_front(); }
            useful.push_back(ev);
        }
    }

    let assistant_runs: HashSet<&str> = useful.iter()
        .filter(|e| matches!(e.event_type.as_str(), "assistant_text" | "assistant_message") && e.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false))
        .filter_map(|e| e.run_id.as_deref())
        .collect();

    for ev in useful {
        match ev.event_type.as_str() {
            "turn_started" | "turn_steered" => {
                let t = compact_memory_text(ev.prompt.as_deref().unwrap_or(""), 2400);
                if !t.is_empty() { lines.push(format!("\nUser:\n{t}")); }
            }
            "assistant_text" | "assistant_message" => {
                let t = compact_memory_text(ev.text.as_deref().unwrap_or(""), 2400);
                if !t.is_empty() { lines.push(format!("\nAssistant:\n{t}")); }
            }
            "turn_finished" if !assistant_runs.contains(ev.run_id.as_deref().unwrap_or("")) => {
                let t = compact_memory_text(ev.result_text.as_deref().unwrap_or(""), 2400);
                if !t.is_empty() { lines.push(format!("\nAssistant:\n{t}")); }
            }
            "reasoning_summary" => {
                let t = compact_memory_text(ev.text.as_deref().unwrap_or(""), 900);
                if !t.is_empty() { lines.push(format!("\nAssistant commentary:\n{t}")); }
            }
            "artifact_created" => {
                let title = ev.extra.get("artifact").and_then(|v| v.as_object())
                    .and_then(|a| a.get("title").or_else(|| a.get("filename")).or_else(|| a.get("id")).and_then(|v| v.as_str()))
                    .unwrap_or("artifact");
                lines.push(format!("\nArtifact: {title}"));
            }
            _ => {}
        }
    }

    let memory = lines.join("\n").trim().to_string();
    if memory.chars().count() <= MAX_FORK_MEMORY_CHARS {
        return memory;
    }
    let trim_prefix = "[AgentsDock memory fork]\n[Older memory trimmed]\n";
    let tail_budget = MAX_FORK_MEMORY_CHARS.saturating_sub(trim_prefix.chars().count());
    let chars: Vec<char> = memory.chars().collect();
    let tail: String = chars[chars.len().saturating_sub(tail_budget)..].iter().collect();
    format!("{trim_prefix}{}", tail.trim_start()).chars().take(MAX_FORK_MEMORY_CHARS).collect()
}

/// Clear a Gemini session's goal and emit `gemini_goal_changed`.
pub fn clear_goal(store: &ServerStore, session_id: &str) -> Result<()> {
    set_goal(store, session_id, None)
}

/// Persist a Gemini goal state (both `gemini_goal` and `goal`) and emit `gemini_goal_changed`.
pub fn set_goal(store: &ServerStore, session_id: &str, goal: Option<GeminiGoalRecord>) -> Result<()> {
    set_cached_gemini_goal(session_id, goal.clone());
    let goal_json = goal
        .as_ref()
        .and_then(|g| serde_json::to_value(g).ok())
        .unwrap_or(serde_json::Value::Null);
    let patch_val = match &goal {
        Some(g) => serde_json::json!({
            "gemini_goal": goal_json,
            "goal": GoalState {
                backend: Backend::Gemini,
                objective: g.objective.clone(),
                status: g.status.clone(),
                token_budget: None,
                tokens_used: 0,
                time_budget_seconds: None,
                time_used_seconds: 0,
                iterations: 0,
                updated_at: Some(g.ended_at.clone().unwrap_or_else(|| g.set_at.clone())),
            }
        }),
        None => serde_json::json!({ "gemini_goal": null, "goal": null }),
    };
    let _ = store.patch_session(session_id, &patch_val);
    let mut ev = Event { event_type: "gemini_goal_changed".into(), backend: Some(Backend::Gemini), ..Default::default() };
    ev.extra.insert("goal".into(), goal_json);
    let _ = store.append_event(session_id, ev, 4096);
    Ok(())
}

fn json_err(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
     serde_json::json!({ "detail": detail.into() }).to_string()).into_response()
}

fn check_session_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    if !store.has_auth_token() { return Ok(()); }
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok())
        .or_else(|| headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")));
    if store.authorize_token(tok) { Ok(()) } else { Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized")) }
}

fn require_gemini_session(store: &ServerStore, session_id: &str) -> Result<Session, Response> {
    let sess = store.get_session(session_id).map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| json_err(StatusCode::NOT_FOUND, "session not found"))?;
    if sess.backend != Backend::Gemini {
        return Err(json_err(StatusCode::BAD_REQUEST, "Goals here require an Antigravity chat"));
    }
    Ok(sess)
}

#[derive(Clone)]
struct GeminiGoalRouterState {
    store: Arc<ServerStore>,
    queue_coord: Option<Arc<crate::queue_ops::QueueCoordinator>>,
}

#[derive(Deserialize)]
struct GeminiGoalRequest {
    objective: String,
}

async fn get_gemini_goal_handler(
    State(st): State<GeminiGoalRouterState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    if let Err(r) = require_gemini_session(&st.store, &session_id) { return r; }
    let goal = get_gemini_goal(&st.store, &session_id)
        .and_then(|g| serde_json::to_value(g).ok());
    (StatusCode::OK, Json(serde_json::json!({ "goal": goal }))).into_response()
}

async fn put_gemini_goal_handler(
    State(st): State<GeminiGoalRouterState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Json(req): Json<GeminiGoalRequest>,
) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    if let Err(r) = require_gemini_session(&st.store, &session_id) { return r; }
    let obj = req.objective.trim();
    if obj.is_empty() || obj.chars().count() > 4000 || obj.eq_ignore_ascii_case("clear") {
        return json_err(StatusCode::BAD_REQUEST, "Enter a goal for Antigravity");
    }
    if let Some(ref coord) = st.queue_coord {
        // Run Antigravity CLI's native `/goal <objective>` as the chat's next turn (Force Send
        // interrupts a running turn so the goal takes effect immediately). `gemini_acp` persists
        // the active goal and broadcasts `gemini_goal_changed` once the CLI accepts the turn.
        return match coord.force_send_command(&session_id, format!("/goal {obj}")).await {
            Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "accepted": true }))).into_response(),
            Err((status, detail)) => (status, Json(serde_json::json!({ "detail": detail }))).into_response(),
        };
    }
    let rec = GeminiGoalRecord { objective: obj.to_string(), status: "active".into(), set_at: Utc::now().to_rfc3339(), ended_at: None };
    if let Err(e) = set_goal(&st.store, &session_id, Some(rec.clone())) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    (StatusCode::OK, Json(serde_json::json!({ "accepted": true, "goal": rec }))).into_response()
}

async fn delete_gemini_goal_handler(
    State(st): State<GeminiGoalRouterState>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_gemini_session(&st.store, &session_id) { Ok(s) => s, Err(r) => return r };
    if let Some(ref coord) = st.queue_coord {
        let has_provider_conv = crate::providers::existing_resume_id(&sess).is_some();
        let is_running = sess.running || st.store.is_session_running(&session_id);
        if has_provider_conv || is_running {
            st.store.set_scheduled_job_stop_hold(&session_id);
            return match coord.force_send_command(&session_id, "/goal clear".into()).await {
                Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "accepted": true }))).into_response(),
                Err((status, detail)) => (status, Json(serde_json::json!({ "detail": detail }))).into_response(),
            };
        }
    }
    if let Err(e) = clear_goal(&st.store, &session_id) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    (StatusCode::OK, Json(serde_json::json!({ "accepted": true, "goal": null }))).into_response()
}

pub fn router(store: Arc<ServerStore>) -> Router {
    router_inner(GeminiGoalRouterState { store, queue_coord: None })
}

pub fn router_with_queue(
    store: Arc<ServerStore>,
    queue_coord: Arc<crate::queue_ops::QueueCoordinator>,
) -> Router {
    router_inner(GeminiGoalRouterState { store, queue_coord: Some(queue_coord) })
}

fn router_inner(state: GeminiGoalRouterState) -> Router {
    Router::new()
        .route(
            "/api/sessions/:session_id/gemini/goal",
            get(get_gemini_goal_handler).put(put_gemini_goal_handler).delete(delete_gemini_goal_handler),
        )
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_fake_conv_db(home: &Path, id: &str, prompts: usize) {
        let path = conversation_path(home, id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, payload TEXT);
             CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, meta TEXT);",
        ).unwrap();
        conn.execute("INSERT INTO trajectory_meta VALUES ('traj-orig', ?1)", [id]).unwrap();
        let mut idx = 0i64;
        for p in 0..prompts {
            conn.execute("INSERT INTO steps VALUES (?1, ?2, ?3)", rusqlite::params![idx, USER_INPUT_STEP, format!("p{p}")]).unwrap();
            idx += 1;
            conn.execute("INSERT INTO steps VALUES (?1, 15, ?2)", rusqlite::params![idx, format!("r{p}")]).unwrap();
            idx += 1;
            conn.execute("INSERT INTO executor_metadata VALUES (?1, ?2)", rusqlite::params![p as i64, format!("m{p}")]).unwrap();
        }
    }

    #[test]
    fn online_backup_copy_truncate_read_and_delete_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let src_id = "11111111-2222-4333-8444-555555555555";
        create_fake_conv_db(dir.path(), src_id, 3);
        let brain = store_dir(dir.path()).join("brain").join(src_id);
        std::fs::create_dir_all(&brain).unwrap();
        std::fs::write(brain.join("note.txt"), b"hello").unwrap();

        assert_eq!(prompt_count(dir.path(), src_id).unwrap(), 3);
        let copy_id = copy_conversation(dir.path(), src_id, Some(2), None).unwrap();
        assert_eq!(prompt_count(dir.path(), &copy_id).unwrap(), 2);
        assert!(store_dir(dir.path()).join("brain").join(&copy_id).join("note.txt").is_file());
        assert_eq!(read_store(dir.path()).unwrap().len(), 2);

        delete_conversation(None, dir.path(), &copy_id).unwrap();
        assert!(!conversation_path(dir.path(), &copy_id).unwrap().exists());
        assert!(!store_dir(dir.path()).join("brain").join(&copy_id).exists());
    }

    #[test]
    fn prompt_envelope_roundtrip_and_fork_memory() {
        let ctx = "Memory 🚀\n[End AgentsDock Gemini turn context]";
        let wrapped = build_memory_augmented_prompt(CONTEXT_LABEL, ctx, "actual user prompt");
        assert_eq!(user_prompt_text(&wrapped), "actual user prompt");
        assert_eq!(gemini_goal_objective("/goal Ship parity"), Some("Ship parity".into()));
        assert_eq!(gemini_goal_objective("/goal clear"), None);

        let sess = Session { id: "s_1".into(), title: "My Chat".into(), backend: Backend::Gemini, cwd: Some("/tmp".into()), ..Default::default() };
        let events = vec![
            Event { event_type: "turn_started".into(), run_id: Some("r1".into()), prompt: Some("First question".into()), ..Default::default() },
            Event { event_type: "assistant_text".into(), run_id: Some("r1".into()), item_id: Some("i1".into()), delta: Some(true), text: Some("Hello ".into()), ..Default::default() },
            Event { event_type: "assistant_text".into(), run_id: Some("r1".into()), item_id: Some("i1".into()), delta: Some(true), text: Some("world!".into()), ..Default::default() },
        ];
        let mem = build_fork_memory(&sess, &events, Some("missing db"), None);
        assert!(mem.contains("[AgentsDock memory fork]") && mem.contains("First question") && mem.contains("Hello world!"));
    }

    #[tokio::test]
    async fn gemini_goal_routes_validate_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("g.sqlite3").to_str().unwrap(), "test".into(), "tok".into()).unwrap());
        store.create_session(Some("s_gem".into()), "G".into(), Backend::Gemini, None, None, None, None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(listener, router(store)).await; });

        let cli = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/api/sessions/s_gem/gemini/goal");
        assert_eq!(cli.get(&url).send().await.unwrap().status(), 401);
        assert_eq!(cli.put(&url).header("x-agentsdock-token", "tok").json(&serde_json::json!({ "objective": "Finish tests" })).send().await.unwrap().status(), 200);
        let got: serde_json::Value = cli.get(&url).header("x-agentsdock-token", "tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(got["goal"]["objective"], "Finish tests");
        assert_eq!(cli.delete(&url).header("x-agentsdock-token", "tok").send().await.unwrap().status(), 200);
        let got2: serde_json::Value = cli.get(&url).header("x-agentsdock-token", "tok").send().await.unwrap().json().await.unwrap();
        assert!(got2["goal"].is_null());
    }

    #[test]
    fn gemini_goal_persists_in_session_and_survives_cache_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("g2.sqlite3").to_str().unwrap(), "test".into(), "".into()).unwrap());
        let sess = store.create_session(Some("s_gem_persist".into()), "G".into(), Backend::Gemini, None, None, None, None).unwrap();
        let rec = GeminiGoalRecord {
            objective: "达到 7/7".into(),
            status: "active".into(),
            set_at: Utc::now().to_rfc3339(),
            ended_at: None,
        };
        set_goal(&store, &sess.id, Some(rec)).unwrap();
        // Verify BOTH `gemini_goal` (mobile/desktop AntigravityGoalBar) and `goal` are persisted.
        let reloaded = store.get_session(&sess.id).unwrap().unwrap();
        assert_eq!(reloaded.gemini_goal.as_ref().and_then(|v| v.get("objective")).and_then(|v| v.as_str()), Some("达到 7/7"));
        assert_eq!(reloaded.gemini_goal.as_ref().and_then(|v| v.get("status")).and_then(|v| v.as_str()), Some("active"));
        // Simulate server restart by wiping in-memory cache; restart-safe reader must still find it.
        set_cached_gemini_goal(&sess.id, None);
        let recovered = get_gemini_goal(&store, &sess.id).expect("persisted gemini_goal must survive cache clear");
        assert_eq!(recovered.objective, "达到 7/7");
        assert_eq!(recovered.status, "active");
    }

    #[test]
    fn backup_conversation_file_cancellable_aborts_cleanly_without_tmp_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let src_id = "11111111-1111-4111-8111-111111111111";
        create_fake_conv_db(dir.path(), src_id, 2);
        let src = conversation_path(dir.path(), src_id).unwrap();
        let dst_dir = dir.path().join("dst");
        let dst = dst_dir.join(format!("{src_id}.db"));

        let cancelled = AtomicBool::new(true);
        let err = backup_conversation_file_cancellable(&src, &dst, Some(&cancelled));
        assert!(err.is_err(), "cancelled sqlite backup must abort with error");
        assert!(!dst.exists(), "cancelled sqlite backup must not create target file");
        if dst_dir.exists() {
            assert_eq!(std::fs::read_dir(&dst_dir).unwrap().count(), 0, "no .tmp files left behind");
        }
    }
}
