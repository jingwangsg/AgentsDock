use crate::process_guard::{
    constant_time_eq, json_error, require_native_admin_auth, require_session_auth,
};
use crate::providers::runtime_diagnostics_snapshot;
use crate::store::ServerStore;
use agentsdock_proto::Backend;
use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;

const MAX_PROVIDER_COMMANDS: usize = 256;
const MAX_OPENCODE_SKILL_BYTES: u64 = 64 * 1024;
const MAX_SUBAGENT_LIMIT: usize = 256;

/// Pure RFC 2104 HMAC-SHA256 hex digest using `sha2::Sha256`.
pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}

pub fn opaque_command_id(secret: &str, binding_ctx: &str, backend: &str, cwd: &str, name: &str, native_id: &str) -> String {
    let payload = json!(["provider-command-v1", binding_ctx, backend, cwd, name, native_id]).to_string();
    format!("pcmd_{}", &hmac_sha256_hex(secret.as_bytes(), payload.as_bytes())[..32])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCommandRecord {
    pub public: Value,
    pub native: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCommandInventory {
    pub backend: String,
    pub revision: String,
    pub records: Vec<ProviderCommandRecord>,
    pub truncated: bool,
}

pub fn inventory_revision(secret: &str, binding_ctx: &str, backend: &str, cwd: &str, records: &[ProviderCommandRecord], truncated: bool) -> String {
    let mut pubs: Vec<Value> = records.iter().map(|r| r.public.clone()).collect();
    pubs.sort_by(|a, b| a.get("id").and_then(|v| v.as_str()).unwrap_or("").cmp(b.get("id").and_then(|v| v.as_str()).unwrap_or("")));
    let payload = json!({ "version": 1, "binding_context": binding_ctx, "backend": backend, "cwd": cwd, "truncated": truncated, "commands": pubs }).to_string();
    format!("pcmdrev_{}", &hmac_sha256_hex(secret.as_bytes(), payload.as_bytes())[..32])
}

fn canonical_cmd_name(raw: &str) -> Option<String> {
    let clean = raw.trim().trim_start_matches('/');
    let b = clean.as_bytes();
    if b.is_empty() || b.len() > 128 || !(b[0].is_ascii_alphanumeric() || b[0] == b'_') { return None; }
    if b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':' | b'-')) { Some(clean.to_string()) } else { None }
}

fn path_has_symlink_between(root: &StdPath, target: &StdPath) -> bool {
    let Ok(rel) = target.strip_prefix(root) else { return true; };
    let mut cur = root.to_path_buf();
    if std::fs::symlink_metadata(&cur).map(|m| m.file_type().is_symlink()).unwrap_or(true) { return true; }
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).map(|m| m.file_type().is_symlink()).unwrap_or(true) { return true; }
    }
    false
}

fn read_safe_regular_file(root: &StdPath, path: &StdPath, max_bytes: u64) -> Option<Vec<u8>> {
    if path_has_symlink_between(root, path) { return None; }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes { return None; }
    std::fs::read(path).ok().filter(|b| b.len() as u64 <= max_bytes)
}

fn parse_skill_frontmatter(raw: &[u8]) -> Option<(String, String, String)> {
    let text = std::str::from_utf8(raw).ok()?.trim_start_matches('\u{feff}');
    let rest = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---").or_else(|| rest.find("\r\n---"))?;
    let (mut name, mut desc) = (String::new(), String::new());
    for line in rest[..end].lines() {
        if let Some((k, v)) = line.split_once(':') {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match k.trim() { "name" => name = val, "description" => desc = val, _ => {} }
        }
    }
    let canon = canonical_cmd_name(&name)?;
    let body = rest[end + 4..].trim_start_matches(|c| c == '-' || c == '\r' || c == '\n').trim().to_string();
    Some((canon, desc.chars().take(240).collect(), body))
}

fn scan_skill_dir_tree(
    root: &StdPath, secret: &str, binding_ctx: &str, backend: &str, cwd: &str,
    strict_opencode: bool, out: &mut Vec<ProviderCommandRecord>, seen: &mut BTreeMap<String, usize>,
) {
    let Ok(rd) = std::fs::read_dir(root) else { return; };
    if std::fs::symlink_metadata(root).map(|m| m.file_type().is_symlink()).unwrap_or(true) { return; }
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for entry in entries {
        if out.len() >= MAX_PROVIDER_COMMANDS { break; }
        if std::fs::symlink_metadata(&entry).map(|m| m.file_type().is_symlink()).unwrap_or(true) { continue; }
        let (skill_file, fallback_name) = if entry.is_dir() {
            (entry.join("SKILL.md"), entry.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string())
        } else if !strict_opencode && entry.extension().and_then(|e| e.to_str()) == Some("md") {
            (entry.clone(), entry.file_stem().and_then(|n| n.to_str()).unwrap_or("").to_string())
        } else { continue; };
        let Some(bytes) = read_safe_regular_file(root, &skill_file, MAX_OPENCODE_SKILL_BYTES) else { continue; };
        let (name, desc, sha) = if strict_opencode {
            let Some((fm_name, fm_desc, _body)) = parse_skill_frontmatter(&bytes) else { continue; };
            if fm_name != fallback_name { continue; }
            (fm_name, fm_desc, hex::encode(Sha256::digest(&bytes)))
        } else {
            let parsed = parse_skill_frontmatter(&bytes);
            let nm = parsed.as_ref().map(|p| p.0.clone()).or_else(|| canonical_cmd_name(&fallback_name));
            let Some(nm) = nm else { continue; };
            let ds = parsed.map(|p| p.1).unwrap_or_default();
            (nm, ds, hex::encode(Sha256::digest(&bytes)))
        };
        if seen.contains_key(&name) { continue; }
        let native_id = format!("{}:{}", skill_file.to_string_lossy(), &sha[..16]);
        let id = opaque_command_id(secret, binding_ctx, backend, cwd, &name, &native_id);
        let rec = ProviderCommandRecord {
            public: json!({ "id": id, "name": name, "invocation": format!("/{name}"), "description": desc, "kind": if strict_opencode { "skill" } else { "command" } }),
            native: json!({ "root": root.to_string_lossy(), "skill_path": skill_file.to_string_lossy(), "name": name, "sha256": sha, "strict_opencode": strict_opencode }),
        };
        seen.insert(name, out.len());
        out.push(rec);
    }
}

/// Discover session-scoped commands & skills across Claude, Codex, Cursor, Gemini, and OpenCode.
pub fn discover_provider_commands(
    secret: &str, session_id: &str, backend: Backend, cwd: &str, home_dir: Option<&StdPath>,
) -> (Value, ProviderCommandInventory) {
    let bstr = backend.as_str();
    let home = home_dir.map(StdPath::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into())));
    let cwd_path = StdPath::new(cwd);
    let (mut records, mut seen) = (Vec::new(), BTreeMap::new());
    if backend == Backend::Claude {
        for (name, desc) in [("compact", "Compact conversation context"), ("goal", "Set or clear a Claude completion goal")] {
            let id = opaque_command_id(secret, session_id, bstr, cwd, name, &format!("builtin:{name}"));
            seen.insert(name.to_string(), records.len());
            records.push(ProviderCommandRecord {
                public: json!({ "id": id, "name": name, "invocation": format!("/{name}"), "description": desc, "kind": "builtin" }),
                native: json!({ "builtin": true, "name": name }),
            });
        }
    }
    let (roots, strict_oc): (Vec<PathBuf>, bool) = match backend {
        Backend::Claude => (vec![cwd_path.join(".claude/commands"), cwd_path.join(".claude/skills"), home.join(".claude/commands"), home.join(".claude/skills")], false),
        Backend::Codex => (vec![cwd_path.join(".codex/skills"), cwd_path.join(".agents/skills"), home.join(".codex/skills")], false),
        Backend::Cursor => (vec![cwd_path.join(".cursor/commands"), cwd_path.join(".cursor/rules"), home.join(".cursor/commands")], false),
        Backend::Gemini => (vec![cwd_path.join(".gemini/skills"), home.join(".gemini/skills")], false),
        Backend::OpenCode => {
            let mut dirs = vec![cwd_path.join(".opencode/skills"), cwd_path.join(".agents/skills")];
            if let Some(parent) = cwd_path.parent() { dirs.push(parent.join(".opencode/skills")); }
            dirs.push(home.join(".config/opencode/skills"));
            (dirs, true)
        }
    };
    for root in roots {
        if root.is_dir() { scan_skill_dir_tree(&root, secret, session_id, bstr, cwd, strict_oc, &mut records, &mut seen); }
    }
    let truncated = records.len() >= MAX_PROVIDER_COMMANDS;
    let rev = inventory_revision(secret, session_id, bstr, cwd, &records, truncated);
    let inv = ProviderCommandInventory { backend: bstr.into(), revision: rev.clone(), records: records.clone(), truncated };
    let snapshot = json!({
        "backend": bstr, "revision": rev, "truncated": truncated,
        "commands": records.iter().map(|r| r.public.clone()).collect::<Vec<_>>(),
        "support": { "available": true, "version": 1 },
    });
    (snapshot, inv)
}

/// Validate a client `skill_selection` (`id` + `revision`) against the current inventory, failing closed if an OpenCode skill changed on disk.
pub fn validate_skill_selection(inv: &ProviderCommandInventory, selection_id: &str, selection_revision: &str) -> Result<ProviderCommandRecord, String> {
    if !selection_id.starts_with("pcmd_") || !constant_time_eq(inv.revision.as_bytes(), selection_revision.as_bytes()) {
        return Err("Selected provider command revision is stale or invalid.".into());
    }
    let rec = inv.records.iter().find(|r| r.public.get("id").and_then(|v| v.as_str()) == Some(selection_id))
        .ok_or_else(|| "Selected provider command was not found in this session inventory.".to_string())?;
    if rec.native.get("strict_opencode").and_then(|v| v.as_bool()) == Some(true) {
        let root = StdPath::new(rec.native.get("root").and_then(|v| v.as_str()).unwrap_or(""));
        let path = StdPath::new(rec.native.get("skill_path").and_then(|v| v.as_str()).unwrap_or(""));
        let expected = rec.native.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
        let bytes = read_safe_regular_file(root, path, MAX_OPENCODE_SKILL_BYTES)
            .ok_or_else(|| "The selected OpenCode skill is missing or unsafe before launch.".to_string())?;
        let actual = hex::encode(Sha256::digest(&bytes));
        if !constant_time_eq(actual.as_bytes(), expected.as_bytes()) {
            return Err("The selected OpenCode skill changed before launch.".into());
        }
    }
    Ok(rec.clone())
}

pub fn usage_unavailable(backend: &str, reason: &str, account_kind: &str) -> Value {
    json!({ "backend": backend, "status": "unavailable", "source": Value::Null, "account_kind": account_kind, "observed_at": Value::Null, "windows": [], "reason": reason })
}

pub fn build_provider_usage_changed_event(backend: &str, usage: &Value) -> Value {
    build_provider_usage_changed_event_for_session(None, backend, usage)
}

pub fn build_provider_usage_changed_event_for_session(session_id: Option<&str>, backend: &str, usage: &Value) -> Value {
    json!({
        "type": "provider_usage_changed",
        "session_id": session_id,
        "ephemeral": true,
        "backend": backend,
        "usage": usage,
        "ts": Utc::now().to_rfc3339(),
    })
}

#[derive(Default)]
pub struct ProviderUsageStore {
    codex_buckets: RwLock<BTreeMap<String, Value>>,
    codex_observed_at: RwLock<Option<String>>,
    claude_windows: RwLock<HashMap<String, (String, BTreeMap<String, Value>)>>,
}

impl ProviderUsageStore {
    pub fn observe_codex(&self, payload: &Value) -> bool {
        let Some(obj) = payload.as_object() else { return false; };
        let now = Utc::now().to_rfc3339();
        let mut buckets = self.codex_buckets.write();
        let mut changed = false;
        let apply_bucket = |buckets: &mut BTreeMap<String, Value>, key: &str, val: &Value, now: &str| -> bool {
            let Some(vobj) = val.as_object() else { return false; };
            let entry = buckets.entry(key.to_string()).or_insert_with(|| json!({ "windows": {} }));
            let label = vobj.get("limitName").and_then(|x| x.as_str()).or_else(|| if key != "codex" { vobj.get("limitId").and_then(|x| x.as_str()) } else { None });
            let mut updated = false;
            for slot in ["primary", "secondary"] {
                if let Some(raw) = vobj.get(slot).and_then(|x| x.as_object()) {
                    if let Some(used) = raw.get("usedPercent").and_then(|x| x.as_f64()).filter(|n| n.is_finite() && *n >= 0.0) {
                        entry["windows"][slot] = json!({
                            "id": format!("{key}:{slot}"), "label": label, "used_percent": used,
                            "resets_at": raw.get("resetsAt").and_then(|x| x.as_f64()),
                            "window_minutes": raw.get("windowDurationMins").and_then(|x| x.as_f64()),
                            "observed_at": now,
                        });
                        updated = true;
                    }
                }
            }
            if let Some(cred) = vobj.get("credits").and_then(|x| x.as_object()) {
                if let (Some(hc), Some(un)) = (cred.get("hasCredits").and_then(|x| x.as_bool()), cred.get("unlimited").and_then(|x| x.as_bool())) {
                    entry["credits"] = json!({ "balance": cred.get("balance").and_then(|x| x.as_str()), "has_credits": hc, "unlimited": un });
                    updated = true;
                }
            }
            updated
        };
        if let Some(many) = obj.get("rateLimitsByLimitId").and_then(|x| x.as_object()) {
            for (k, v) in many.iter().take(32) { changed |= apply_bucket(&mut buckets, k, v, &now); }
        }
        if let Some(single) = obj.get("rateLimits") {
            let key = single.get("limitId").and_then(|x| x.as_str()).unwrap_or("codex");
            if !obj.get("rateLimitsByLimitId").and_then(|x| x.as_object()).map(|m| m.contains_key(key)).unwrap_or(false) {
                changed |= apply_bucket(&mut buckets, key, single, &now);
            }
        }
        if changed { *self.codex_observed_at.write() = Some(now); }
        changed
    }

    pub fn read_codex(&self, custom_endpoint: bool) -> Value {
        if custom_endpoint { return usage_unavailable("codex", "custom_endpoint", "custom"); }
        let buckets = self.codex_buckets.read();
        let mut windows = Vec::new();
        let mut credits = None;
        for b in buckets.values() {
            if let Some(ws) = b.get("windows").and_then(|w| w.as_object()) { windows.extend(ws.values().cloned()); }
            if credits.is_none() { credits = b.get("credits").cloned(); }
        }
        if windows.is_empty() && credits.is_none() { return usage_unavailable("codex", "not_reported", "chatgpt"); }
        let mut snap = json!({ "backend": "codex", "status": "available", "source": "codex-account", "account_kind": "chatgpt", "observed_at": self.codex_observed_at.read().clone(), "windows": windows });
        if let Some(c) = credits { snap["credits"] = c; }
        snap
    }

    pub fn observe_claude(&self, session_id: &str, generation: &str, rate_limit_info: &Value) -> bool {
        if generation.is_empty() { return false; }
        let kind = rate_limit_info.get("rate_limit_type").and_then(|v| v.as_str()).unwrap_or("");
        let (label, mins) = match kind {
            "five_hour" => (Value::Null, json!(300)), "seven_day" => (Value::Null, json!(10080)),
            "seven_day_opus" => (json!("Opus"), json!(10080)), "seven_day_sonnet" => (json!("Sonnet"), json!(10080)),
            "overage" => (Value::Null, Value::Null), _ => return false,
        };
        let status = rate_limit_info.get("status").and_then(|v| v.as_str()).filter(|s| matches!(*s, "allowed" | "allowed_warning" | "rejected"));
        let util = rate_limit_info.get("utilization").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0);
        let reset = rate_limit_info.get("resets_at").and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0);
        if status.is_none() && util.is_none() && reset.is_none() { return false; }
        let mut win = json!({
            "id": kind, "label": label,
            "used_percent": util.map(|u| (u * 100.0 * 1e6).round() / 1e6),
            "resets_at": reset, "window_minutes": mins, "observed_at": Utc::now().to_rfc3339(),
        });
        if let Some(s) = status { win["status"] = json!(s); }
        let mut map = self.claude_windows.write();
        let entry = map.entry(session_id.into()).or_insert_with(|| (generation.into(), BTreeMap::new()));
        if entry.0 != generation { entry.0 = generation.into(); entry.1.clear(); }
        entry.1.insert(kind.into(), win);
        true
    }

    pub fn read_claude(&self, session_id: &str, generation: Option<&str>) -> Value {
        let map = self.claude_windows.read();
        let Some((gen, wins)) = map.get(session_id) else { return usage_unavailable("claude", "not_reported", "unknown"); };
        if let Some(expected) = generation { if expected != gen { return usage_unavailable("claude", "not_reported", "unknown"); } }
        if wins.is_empty() { return usage_unavailable("claude", "not_reported", "unknown"); }
        let obs = wins.values().filter_map(|w| w.get("observed_at").and_then(|v| v.as_str())).max().map(ToString::to_string);
        json!({ "backend": "claude", "status": "available", "source": "claude-events", "account_kind": "subscription", "observed_at": obs, "windows": wins.values().cloned().collect::<Vec<_>>() })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundActivityItem {
    pub id: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Default)]
pub struct BackgroundActivityRegistry {
    items: RwLock<HashMap<String, Vec<BackgroundActivityItem>>>,
}

impl BackgroundActivityRegistry {
    pub fn register(&self, session_id: &str, item: BackgroundActivityItem) {
        let mut map = self.items.write();
        let list = map.entry(session_id.into()).or_default();
        list.retain(|x| x.id != item.id);
        list.push(item);
    }
    pub fn list(&self, session_id: &str) -> Vec<BackgroundActivityItem> {
        self.items.read().get(session_id).cloned().unwrap_or_default()
    }
    pub fn stop(&self, session_id: &str, task_id: &str) -> bool {
        let mut map = self.items.write();
        let Some(list) = map.get_mut(session_id) else { return false; };
        let before = list.len();
        list.retain(|x| x.id != task_id);
        list.len() < before
    }
}

/// Project live and historical subagents from session events for `GET /api/sessions/:id/subagents`.
pub fn project_session_subagents(store: &ServerStore, session_id: &str, limit: usize) -> Result<Value> {
    let events = store.load_events_page(session_id, 0, None, 2000)?;
    let latest_seq = events.iter().map(|e| e.seq).max().unwrap_or(0);
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    for ev in events {
        if ev.event_type == "subagent_state" {
            let sid = ev.subagent_id.clone().or_else(|| ev.extra.get("id").and_then(|v| v.as_str()).map(ToString::to_string))
                .unwrap_or_else(|| format!("sub_{}", ev.seq));
            let status = ev.extra.get("subagent_status").or_else(|| ev.extra.get("status")).and_then(|v| v.as_str()).unwrap_or("running");
            let entry = by_id.entry(sid.clone()).or_insert_with(|| json!({ "id": sid, "status": status, "first_seq": ev.seq, "latest_seq": ev.seq, "updated_at": ev.ts }));
            entry["status"] = json!(status);
            entry["latest_seq"] = json!(ev.seq);
            entry["updated_at"] = json!(ev.ts);
            if let Some(sum) = ev.extra.get("subagent_summary").and_then(|v| v.as_str()).or(ev.text.as_deref()) {
                entry["summary"] = json!(sum);
            }
        } else if ev.event_type == "tool_started" {
            let tname = ev.tool_name.as_deref().or_else(|| ev.tool.as_ref().and_then(|t| t.get("name")).and_then(|n| n.as_str())).unwrap_or("");
            if matches!(tname, "Agent" | "Task" | "dispatch_agent") {
                let tid = ev.tool_id.clone().unwrap_or_else(|| format!("sub_{}", ev.seq));
                let title = ev.tool_input.as_ref().and_then(|i| i.get("description")).and_then(|d| d.as_str()).unwrap_or(tname);
                by_id.entry(tid.clone()).or_insert_with(|| json!({ "id": tid, "title": title, "status": "running", "first_seq": ev.seq, "latest_seq": ev.seq, "updated_at": ev.ts }));
            }
        } else if ev.event_type == "tool_finished" {
            if let Some(tid) = ev.tool_id.as_deref() {
                if let Some(entry) = by_id.get_mut(tid) {
                    entry["status"] = json!(if ev.is_error == Some(true) { "failed" } else { "completed" });
                    entry["latest_seq"] = json!(ev.seq);
                    entry["updated_at"] = json!(ev.ts);
                }
            }
        }
    }
    let mut items: Vec<Value> = by_id.into_values().collect();
    items.sort_by_key(|v| v.get("first_seq").and_then(|s| s.as_i64()).unwrap_or(0));
    let total_count = items.len();
    let active_count = items.iter().filter(|v| v.get("status").and_then(|s| s.as_str()) == Some("running")).count();
    items.truncate(limit.clamp(1, MAX_SUBAGENT_LIMIT));
    Ok(json!({
        "session_id": session_id,
        "subagents": items,
        "items": items,
        "count": total_count,
        "active_count": active_count,
        "total_count": total_count,
        "latest_seq": latest_seq,
        "updated_at": Utc::now().to_rfc3339(),
    }))
}

pub struct ProviderSharedState {
    pub selector_secret: String,
    pub home_override: Option<PathBuf>,
    pub command_cache: RwLock<HashMap<String, (Value, ProviderCommandInventory)>>,
    pub usage: ProviderUsageStore,
    pub background: BackgroundActivityRegistry,
    pub usage_ws_tx: broadcast::Sender<Value>,
}

impl Default for ProviderSharedState {
    fn default() -> Self { Self::new(Uuid::new_v4().simple().to_string(), None) }
}

impl ProviderSharedState {
    pub fn new(selector_secret: String, home_override: Option<PathBuf>) -> Self {
        let (usage_ws_tx, _) = broadcast::channel(64);
        Self {
            selector_secret, home_override, command_cache: RwLock::new(HashMap::new()),
            usage: ProviderUsageStore::default(), background: BackgroundActivityRegistry::default(), usage_ws_tx,
        }
    }
    pub fn broadcast_usage_changed(&self, backend: &str, usage: &Value) {
        self.broadcast_usage_changed_for_session(None, backend, usage);
    }
    pub fn broadcast_usage_changed_for_session(&self, session_id: Option<&str>, backend: &str, usage: &Value) {
        let _ = self.usage_ws_tx.send(build_provider_usage_changed_event_for_session(session_id, backend, usage));
    }
    pub fn subscribe_usage_ws(&self) -> broadcast::Receiver<Value> { self.usage_ws_tx.subscribe() }
}

#[derive(Clone)]
struct SharedRouterState { store: Arc<ServerStore>, shared: Arc<ProviderSharedState> }

pub fn router(store: Arc<ServerStore>) -> Router { router_with_state(store, Arc::new(ProviderSharedState::default())) }
pub fn router_with_state(store: Arc<ServerStore>, shared: Arc<ProviderSharedState>) -> Router {
    Router::new()
        .route("/api/sessions/:id/provider-commands", get(get_provider_commands))
        .route("/api/sessions/:id/provider/reload", post(post_provider_reload))
        .route("/api/runtime/usage", get(get_runtime_usage))
        .route("/api/sessions/:id/subagents", get(get_session_subagents))
        .route("/api/sessions/:id/background-activity", get(get_background_activity))
        .route("/api/sessions/:id/background-activity/stop", post(post_background_activity_stop))
        .with_state(SharedRouterState { store, shared })
}

#[derive(Deserialize)]
struct CommandsQuery { #[serde(default)] refresh: bool }

async fn get_provider_commands(
    State(st): State<SharedRouterState>, headers: HeaderMap, Path(id): Path<String>, Query(q): Query<CommandsQuery>,
) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    let Ok(Some(sess)) = st.store.get_session(&id) else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if !q.refresh {
        if let Some((snap, _)) = st.shared.command_cache.read().get(&id) { return (StatusCode::OK, Json(snap.clone())).into_response(); }
    }
    let cwd = sess.cwd.as_deref().unwrap_or(".");
    let (snap, inv) = discover_provider_commands(&st.shared.selector_secret, &id, sess.backend, cwd, st.shared.home_override.as_deref());
    st.shared.command_cache.write().insert(id, (snap.clone(), inv));
    (StatusCode::OK, Json(snap)).into_response()
}

async fn post_provider_reload(State(st): State<SharedRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    // Clients explicitly check `detail: "Not Found"` on reload 404.
    let Ok(Some(sess)) = st.store.get_session(&id) else { return json_error(StatusCode::NOT_FOUND, "Not Found"); };
    if sess.running {
        return json_error(StatusCode::CONFLICT, "Wait for or stop the active provider work before reloading this chat.");
    }
    let cwd = sess.cwd.as_deref().unwrap_or(".");
    let (snap, inv) = discover_provider_commands(&st.shared.selector_secret, &id, sess.backend, cwd, st.shared.home_override.as_deref());
    let rev = inv.revision.clone();
    st.shared.command_cache.write().insert(id.clone(), (snap, inv));
    let diagnostics = runtime_diagnostics_snapshot();
    (StatusCode::OK, Json(json!({
        "reloaded": true, "session_id": id, "backend": sess.backend.as_str(),
        "was_loaded": sess.provider_session_id.is_some(),
        "provider_commands_revision": rev, "catalog_refreshed": true,
        "runtime": diagnostics.get(sess.backend.as_str()).cloned().unwrap_or(Value::Null),
    }))).into_response()
}

#[derive(Deserialize)]
struct UsageQuery { backend: String, session_id: Option<String>, codex_provider: Option<String>, #[serde(default)] refresh: bool }

async fn get_runtime_usage(State(st): State<SharedRouterState>, headers: HeaderMap, Query(q): Query<UsageQuery>) -> Response {
    if let Err(r) = require_native_admin_auth(&st.store, &headers) { return r; }
    let sess = match q.session_id.as_deref() {
        Some(sid) => match st.store.get_session(sid) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return json_error(StatusCode::NOT_FOUND, "session not found"),
            Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        },
        None => None,
    };
    let backend = q.backend.trim().to_ascii_lowercase();
    let result = if !matches!(backend.as_str(), "codex" | "claude") {
        usage_unavailable(&backend, "unsupported_provider", "unknown")
    } else if sess.as_ref().map(|s| s.backend.as_str() != backend).unwrap_or(false) {
        usage_unavailable(&backend, "selection_changed", "unknown")
    } else if backend == "codex" {
        let custom = sess.as_ref().and_then(|s| s.codex_provider.as_deref()).or(q.codex_provider.as_deref()) == Some("custom");
        st.shared.usage.read_codex(custom)
    } else {
        st.shared.usage.read_claude(q.session_id.as_deref().unwrap_or(""), None)
    };
    if q.refresh { st.shared.broadcast_usage_changed_for_session(q.session_id.as_deref(), &backend, &result); }
    let mut resp = (StatusCode::OK, Json(result)).into_response();
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

#[derive(Deserialize)]
struct SubagentsQuery { #[serde(default = "default_subagent_limit")] limit: usize }
fn default_subagent_limit() -> usize { 64 }

async fn get_session_subagents(
    State(st): State<SharedRouterState>, headers: HeaderMap, Path(id): Path<String>, Query(q): Query<SubagentsQuery>,
) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let payload = match project_session_subagents(&st.store, &id, q.limit) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let etag_material = json!({ "items": payload["items"], "active_count": payload["active_count"], "total_count": payload["total_count"] });
    let etag = format!("\"sha256-{}\"", &hex::encode(Sha256::digest(etag_material.to_string().as_bytes()))[..32]);
    let inm = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).unwrap_or("");
    let mut resp = if inm.split(',').any(|t| t.trim() == etag || t.trim() == "*") {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (StatusCode::OK, Json(payload)).into_response()
    };
    if let Ok(val) = HeaderValue::from_str(&etag) { resp.headers_mut().insert(header::ETAG, val); }
    resp.headers_mut().insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    resp
}

async fn get_background_activity(State(st): State<SharedRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "Chat not found"); }
    (StatusCode::OK, Json(json!({ "items": st.shared.background.list(&id) }))).into_response()
}

#[derive(Deserialize)]
struct BgStopReq { id: String }

async fn post_background_activity_stop(
    State(st): State<SharedRouterState>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<BgStopReq>,
) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "Chat not found"); }
    (StatusCode::OK, Json(json!({ "stopped": st.shared.background.stop(&id, &req.id) }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Event;

    #[test]
    fn hmac_opencode_skill_scanner_and_usage_store_work() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        assert_eq!(hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");

        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".opencode/skills/my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_file = skill_dir.join("SKILL.md");
        std::fs::write(&skill_file, "---\nname: my-skill\ndescription: Does stuff\n---\nBody").unwrap();
        let (_snap, inv) = discover_provider_commands("sec", "s1", Backend::OpenCode, dir.path().to_str().unwrap(), Some(dir.path()));
        assert_eq!(inv.records.len(), 1);
        let id = inv.records[0].public["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("pcmd_") && inv.revision.starts_with("pcmdrev_"));
        assert!(validate_skill_selection(&inv, &id, &inv.revision).is_ok());
        // Mutating SKILL.md on disk fails closed!
        std::fs::write(&skill_file, "---\nname: my-skill\ndescription: Tampered\n---\nEvil").unwrap();
        assert!(validate_skill_selection(&inv, &id, &inv.revision).is_err());

        let usage = ProviderUsageStore::default();
        assert!(usage.observe_codex(&json!({"rateLimits": {"limitId": "codex", "primary": {"usedPercent": 42.5, "windowDurationMins": 300}}})));
        assert_eq!(usage.read_codex(false)["status"], "available");
        assert_eq!(usage.read_codex(true)["reason"], "custom_endpoint");
        assert!(usage.observe_claude("s1", "g1", &json!({"rate_limit_type": "five_hour", "status": "allowed", "utilization": 0.25})));
        let cl = usage.read_claude("s1", Some("g1"));
        assert_eq!((cl["status"].as_str(), cl["windows"][0]["used_percent"].as_f64()), (Some("available"), Some(25.0)));
        let ws = build_provider_usage_changed_event("claude", &cl);
        assert_eq!((ws["type"].as_str(), ws["ephemeral"].as_bool()), (Some("provider_usage_changed"), Some(true)));
    }

    #[tokio::test]
    async fn shared_provider_routes_etag_reload_usage_and_background_activity() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), "tok".into()).unwrap());
        let sess = store.create_session(None, "Shared".into(), Backend::Claude, None, Some(dir.path().to_string_lossy().into_owned()), None, None).unwrap();
        store.append_event(&sess.id, Event { event_type: "subagent_state".into(), subagent_id: Some("sa1".into()), text: Some("working".into()), ..Default::default() }, 0).unwrap();

        let shared = Arc::new(ProviderSharedState::new("secret".into(), Some(dir.path().to_path_buf())));
        shared.background.register(&sess.id, BackgroundActivityItem { id: "bg1".into(), command: "cargo test".into(), kind: Some("agent".into()) });
        let mut ws_rx = shared.subscribe_usage_ws();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router_with_state(store, shared)).await; });
        let cli = reqwest::Client::new();

        let cmds = cli.get(format!("http://{addr}/api/sessions/{}/provider-commands", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap().json::<Value>().await.unwrap();
        assert!(cmds["revision"].as_str().unwrap().starts_with("pcmdrev_"));
        assert!(cmds["commands"].as_array().unwrap().iter().any(|c| c["invocation"] == "/compact"));

        let nf = cli.post(format!("http://{addr}/api/sessions/nonexistent/provider/reload")).header("X-AgentsDock-Token", "tok").send().await.unwrap();
        assert_eq!(nf.status(), StatusCode::NOT_FOUND);
        assert_eq!(nf.json::<Value>().await.unwrap()["detail"], "Not Found");
        let rel = cli.post(format!("http://{addr}/api/sessions/{}/provider/reload", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(rel["reloaded"], true);

        let usg = cli.get(format!("http://{addr}/api/runtime/usage?backend=claude&session_id={}&refresh=true", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap();
        assert_eq!(usg.status(), StatusCode::OK);
        assert_eq!(ws_rx.try_recv().unwrap()["ephemeral"], true);

        let sub1 = cli.get(format!("http://{addr}/api/sessions/{}/subagents", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap();
        assert_eq!(sub1.status(), StatusCode::OK);
        assert_eq!(sub1.headers().get(header::VARY).unwrap(), "Accept-Encoding");
        let etag = sub1.headers().get(header::ETAG).unwrap().to_str().unwrap().to_string();
        let sub2 = cli.get(format!("http://{addr}/api/sessions/{}/subagents", sess.id)).header("X-AgentsDock-Token", "tok").header(header::IF_NONE_MATCH, &etag).send().await.unwrap();
        assert_eq!(sub2.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(sub2.headers().get(header::VARY).unwrap(), "Accept-Encoding");

        let bg = cli.get(format!("http://{addr}/api/sessions/{}/background-activity", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(bg["items"].as_array().unwrap().len(), 1);
        let stp = cli.post(format!("http://{addr}/api/sessions/{}/background-activity/stop", sess.id)).header("X-AgentsDock-Token", "tok").json(&json!({"id":"bg1"})).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(stp["stopped"], true);
    }
}
