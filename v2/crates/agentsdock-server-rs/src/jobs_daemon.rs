use crate::store::{ScheduledRunMeta, ServerStore};
use crate::surfaces_folders::{
    atomic_write_json, check_auth, default_state_dir, json_error, load_all_events_asc,
};
use agentsdock_core::features::{parse_and_next_cron_in_tz, CronTimeZone};
use agentsdock_core::timeline::client_safe_event;
use agentsdock_proto::{Backend, ChatReference, Event, Job, Session, TeamReference};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc, Weekday};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, Notify};
use uuid::Uuid;

pub const DEFAULT_JOB_MIN_AVAILABLE_MEM_MB: u64 = 512;
pub const DEFAULT_JOB_MAX_ACTIVE_RUNS: usize = 4;
pub const DEFAULT_JOB_BUSY_RETRY_SECONDS: i64 = 60;
pub const JOB_CHAT_BUSY_DETAIL: &str = "chat already has a running turn";
pub const JOB_STOPPED_BY_USER_DETAIL: &str = "chat was explicitly stopped by the user";
const MAX_JOB_TITLE_CHARS: usize = 200;
const MAX_JOB_PROMPT_CHARS: usize = 32_000;
const MAX_RRULE_COUNT: usize = 10_000;
const JOB_RUN_HISTORY_TEXT_LIMIT: usize = 16_000;

pub type JobTurnLauncher =
    Arc<dyn Fn(Arc<ServerStore>, Session, String, String, Job) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRunNowResult {
    pub ok: bool, pub job_id: String, pub job: Value, pub run_id: Option<String>,
    pub queued: bool, pub deferred: bool, pub manual_run_pending: bool, pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedJobs { jobs: Vec<Job> }

pub struct JobsStore {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    jobs: Mutex<HashMap<String, Job>>,
    in_flight: Mutex<HashSet<String>>,
    wakeup: Arc<Notify>,
    active_runs: Arc<AtomicUsize>,
    min_available_mem_mb: u64,
    max_active_runs: usize,
    mem_override_mb: Mutex<Option<u64>>,
    queue_coord: RwLock<Option<Arc<crate::queue_ops::QueueCoordinator>>>,
    turn_launcher: RwLock<Option<JobTurnLauncher>>,
}

struct InFlightGuard<'a> {
    set: &'a Mutex<HashSet<String>>,
    job_id: String,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.set.lock().remove(&self.job_id);
    }
}

impl JobsStore {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        // SQLite is the single authoritative store; only fall back to JSON snapshots if SQLite has
        // no jobs (e.g. legacy state-dir migration).
        let mut map = HashMap::new();
        for j in store.list_jobs().unwrap_or_default() {
            if !j.id.is_empty() {
                map.insert(j.id.clone(), j);
            }
        }
        let mut loaded_from_json = false;
        if map.is_empty() {
            if let Ok(text) = std::fs::read_to_string(state_dir.join("jobs_state.json")) {
                if let Ok(p) = serde_json::from_str::<PersistedJobs>(&text) {
                    for j in p.jobs {
                        if !j.id.is_empty() {
                            map.insert(j.id.clone(), j);
                        }
                    }
                    loaded_from_json = !map.is_empty();
                }
            }
        }
        if map.is_empty() {
            if let Ok(text) = std::fs::read_to_string(state_dir.join("jobs.json")) {
                if let Ok(legacy) = serde_json::from_str::<HashMap<String, Job>>(&text) {
                    for (k, mut j) in legacy {
                        if j.id.is_empty() {
                            j.id = k;
                        }
                        if !j.id.is_empty() {
                            map.insert(j.id.clone(), j);
                        }
                    }
                    loaded_from_json = !map.is_empty();
                }
            }
        }
        let mut dirty_ids: Vec<String> = Vec::new();
        let now_iso = Utc::now().to_rfc3339();
        for (jid, j) in map.iter_mut() {
            let mut changed = loaded_from_json;
            if j.timezone.as_deref().map(str::trim).unwrap_or("").is_empty() {
                j.timezone = Some("UTC".into());
                changed = true;
            }
            if j.context_mode != "chat" && j.context_mode != "standalone" {
                j.context_mode = "chat".into();
                changed = true;
            }
            let inferred = infer_schedule_kind(j);
            if j.schedule_kind.as_deref() != Some(inferred.as_str()) {
                j.schedule_kind = Some(inferred);
                changed = true;
            }
            if !j.extra.contains_key("schedule_start_at") {
                if let Some(anchor) = j.scheduled_run_at.or(j.next_run_at) {
                    j.extra.insert("schedule_start_at".into(), serde_json::json!(anchor));
                    changed = true;
                }
            }
            if j.scheduled_run_at.is_none() && j.enabled && j.next_run_at.is_some() {
                j.scheduled_run_at = j.next_run_at;
                j.scheduled_run_at_iso = j.next_run_at_iso.clone();
                changed = true;
            }
            // Archiving is a durable pause boundary: never wake jobs belonging to archived chats.
            let parent_archived = store
                .get_session(&j.session_id)
                .ok()
                .flatten()
                .is_some_and(|s| s.archived);
            if parent_archived && (j.enabled || j.manual_run_pending) {
                j.enabled = false;
                j.next_run_at = None;
                j.next_run_at_iso = None;
                j.scheduled_run_at = None;
                j.scheduled_run_at_iso = None;
                j.manual_run_pending = false;
                j.extra.remove("manual_run_defer_reason");
                j.updated_at = Some(now_iso.clone());
                changed = true;
            }
            if changed {
                dirty_ids.push(jid.clone());
            }
        }
        if !dirty_ids.is_empty() {
            for jid in &dirty_ids {
                if let Some(j) = map.get(jid) {
                    let _ = store.upsert_job(j);
                }
            }
            let _ = atomic_write_json(
                &state_dir.join("jobs_state.json"),
                &PersistedJobs { jobs: map.values().cloned().collect() },
            );
        }
        store.set_jobs_count(map.len());
        let min_mem = std::env::var("JOB_MIN_AVAILABLE_MEM_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_JOB_MIN_AVAILABLE_MEM_MB);
        let max_runs = std::env::var("JOB_MAX_ACTIVE_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_JOB_MAX_ACTIVE_RUNS);
        Self {
            store,
            state_dir,
            jobs: Mutex::new(map),
            in_flight: Mutex::new(HashSet::new()),
            wakeup: Arc::new(Notify::new()),
            active_runs: Arc::new(AtomicUsize::new(0)),
            min_available_mem_mb: min_mem,
            max_active_runs: max_runs,
            mem_override_mb: Mutex::new(None),
            queue_coord: RwLock::new(None),
            turn_launcher: RwLock::new(None),
        }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Self { let sd = default_state_dir(&store); Self::new(store, sd) }
    pub fn notify_wakeup(&self) { self.wakeup.notify_one(); }
    pub fn set_guards(&self, min_mem_mb: Option<u64>) { *self.mem_override_mb.lock() = min_mem_mb; }
    pub fn set_queue_coordinator(&self, coord: Arc<crate::queue_ops::QueueCoordinator>) {
        *self.queue_coord.write() = Some(coord);
    }
    pub fn set_turn_launcher(&self, launcher: JobTurnLauncher) {
        *self.turn_launcher.write() = Some(launcher);
    }
    pub fn enable_live_execution(&self, coord: Arc<crate::queue_ops::QueueCoordinator>) {
        self.set_queue_coordinator(coord.clone());
        self.set_turn_launcher(Arc::new(move |store, sess, run_id, prompt, job| {
            let provider_prompt =
                coord.build_provider_prompt(&sess, &prompt, &[], &job.chat_references);
            let mut extra = BTreeMap::new();
            extra.insert("job_id".into(), Value::String(job.id.clone()));
            extra.insert("job_title".into(), Value::String(job.title.clone()));
            if let Some(ts) = job.extra.get("_admitted_scheduled_run_at").and_then(|v| v.as_f64()).or(job.scheduled_run_at) {
                extra.insert("job_scheduled_run_at".into(), serde_json::json!(ts));
            }
            if job.extra.get("_admitted_manual_run").and_then(|v| v.as_bool()) == Some(true) {
                extra.insert("manual_run".into(), Value::Bool(true));
            }
            let _ = store.append_event(
                &sess.id,
                Event {
                    event_type: "turn_started".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(sess.backend),
                    purpose: Some("scheduled_job".into()),
                    prompt: Some(prompt),
                    chat_references: job.chat_references.clone(),
                    team_references: job.team_references.clone(),
                    extra,
                    ..Default::default()
                },
                4096,
            );
            crate::providers::spawn_provider_turn(store, sess, run_id, provider_prompt);
        }));
    }
    fn persist_locked(&self, map: &HashMap<String, Job>) {
        let _ = atomic_write_json(&self.state_dir.join("jobs_state.json"), &PersistedJobs { jobs: map.values().cloned().collect() });
    }
    pub fn list_jobs(&self, session_id: Option<&str>) -> Vec<Job> {
        let mut list: Vec<Job> = self.jobs.lock().values().filter(|j| session_id.map(|s| j.session_id == s).unwrap_or(true)).cloned().collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
        list
    }
    pub fn get_job(&self, job_id: &str) -> Option<Job> { self.jobs.lock().get(job_id).cloned() }

    pub fn pause_for_session(&self, session_id: &str) -> usize {
        let mut paused: Vec<Job> = Vec::new();
        let now_iso = Utc::now().to_rfc3339();
        {
            let mut map = self.jobs.lock();
            for j in map.values_mut() {
                if j.session_id != session_id || (!j.enabled && !j.manual_run_pending) {
                    continue;
                }
                j.enabled = false;
                j.next_run_at = None;
                j.next_run_at_iso = None;
                j.scheduled_run_at = None;
                j.scheduled_run_at_iso = None;
                j.manual_run_pending = false;
                j.extra.remove("manual_run_defer_reason");
                j.updated_at = Some(now_iso.clone());
                paused.push(j.clone());
            }
            if !paused.is_empty() {
                self.persist_locked(&map);
            }
        }
        for j in &paused {
            let _ = self.store.upsert_job(j);
            let _ = self.emit_job_event(
                j,
                "job_updated",
                None,
                Some(&format!("Scheduled job paused because chat was archived: {}", j.title)),
            );
        }
        paused.len()
    }

    pub fn delete_for_session(&self, session_id: &str) -> usize {
        let removed_ids: Vec<String>;
        let remaining: usize;
        {
            let mut map = self.jobs.lock();
            removed_ids = map
                .values()
                .filter(|j| j.session_id == session_id)
                .map(|j| j.id.clone())
                .collect();
            for jid in &removed_ids {
                map.remove(jid);
            }
            remaining = map.len();
            if !removed_ids.is_empty() {
                self.persist_locked(&map);
            }
        }
        for jid in &removed_ids {
            let _ = self.store.delete_job(jid);
        }
        if !removed_ids.is_empty() {
            self.store.set_jobs_count(remaining);
        }
        removed_ids.len()
    }

    pub fn create_job(&self, req: CreateJobBody, forced_session_id: Option<&str>) -> Result<Job, (StatusCode, String)> {
        let session_id = forced_session_id.map(ToString::to_string).or(req.session_id)
            .filter(|s| !s.trim().is_empty()).ok_or((StatusCode::UNPROCESSABLE_ENTITY, "session_id is required".into()))?;
        let sess = self.store.get_session(&session_id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((StatusCode::NOT_FOUND, "session not found".into()))?;
        if sess.archived {
            return Err((StatusCode::CONFLICT, "unarchive this chat before scheduling jobs".into()));
        }
        let title = req.title.trim().to_string();
        let prompt = req.prompt.trim().to_string();
        if title.is_empty() || prompt.is_empty() {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "title and prompt must not be empty".into()));
        }
        if title.chars().count() > MAX_JOB_TITLE_CHARS {
            return Err((StatusCode::BAD_REQUEST, format!("title exceeds {MAX_JOB_TITLE_CHARS} characters")));
        }
        if prompt.chars().count() > MAX_JOB_PROMPT_CHARS {
            return Err((StatusCode::BAD_REQUEST, format!("prompt exceeds {MAX_JOB_PROMPT_CHARS} characters")));
        }
        let (context_mode, backend) = resolve_job_context_contract(&sess, req.context_mode.as_deref(), req.backend)?;
        let chat_references = req.chat_references.unwrap_or_default();
        let team_references = req.team_references.unwrap_or_default();
        validate_job_chat_references(&self.store, &session_id, &chat_references, false)?;

        let id = req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
            .unwrap_or_else(|| format!("job_{}", &Uuid::new_v4().simple().to_string()[..16]));
        let tz = normalize_job_timezone(req.timezone.as_deref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let raw_kind = req.schedule_kind.as_deref().map(str::trim).map(str::to_ascii_lowercase).filter(|s| !s.is_empty());
        let is_legacy_once = raw_kind.as_deref() == Some("once");
        let cron_clean = req.cron_expression.and_then(non_empty);
        let rrule_clean = req.rrule.and_then(non_empty).map(|s| s.strip_prefix("RRULE:").or_else(|| s.strip_prefix("rrule:")).unwrap_or(&s).trim().to_string());
        let mut supplied_kinds = Vec::new();
        if req.interval_seconds.is_some() { supplied_kinds.push("interval"); }
        if cron_clean.is_some() { supplied_kinds.push("cron"); }
        if rrule_clean.is_some() { supplied_kinds.push("rrule"); }
        if supplied_kinds.len() > 1 {
            return Err((StatusCode::BAD_REQUEST, "choose only one schedule expression".into()));
        }
        let requested_kind = match raw_kind.as_deref() {
            None => None,
            Some("once") | Some("interval") => Some("interval"),
            Some("cron") => Some("cron"),
            Some("rrule") => Some("rrule"),
            Some(_) => return Err((StatusCode::BAD_REQUEST, "schedule_kind must be one of ['cron', 'interval', 'rrule']".into())),
        };
        if let (Some(rk), Some(&sk)) = (requested_kind, supplied_kinds.first()) {
            if rk != sk {
                return Err((StatusCode::BAD_REQUEST, "schedule fields conflict with schedule_kind".into()));
            }
        }
        let schedule_kind = requested_kind
            .or_else(|| supplied_kinds.first().copied())
            .unwrap_or("interval")
            .to_string();
        if schedule_kind == "interval" && req.interval_seconds == Some(0) {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "interval_seconds must be >= 1".into()));
        }
        if schedule_kind == "cron" && cron_clean.is_none() {
            return Err((StatusCode::BAD_REQUEST, "cron_expression is required for a cron schedule".into()));
        }
        if schedule_kind == "rrule" {
            let expr = rrule_clean.as_deref().ok_or((StatusCode::BAD_REQUEST, "rrule is required for an RRULE schedule".into()))?;
            validate_rrule(expr).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        }

        let now = Utc::now();
        let now_ts = now.timestamp() as f64;
        let now_iso = now.to_rfc3339();
        let first_run_clean = req.first_run_at.and_then(non_empty);
        let parsed_first_run = match first_run_clean.as_deref() {
            Some(raw) => Some(parse_job_timestamp(raw, &tz).map_err(|e| (StatusCode::BAD_REQUEST, e))?),
            None => req.scheduled_run_at,
        };
        let recurring_calendar = schedule_kind == "cron" || schedule_kind == "rrule";
        let loop_enabled = if recurring_calendar {
            true
        } else if is_legacy_once {
            false
        } else {
            req.loop_enabled.unwrap_or(req.max_runs.is_none() && req.interval_seconds.is_some())
        };
        let max_runs = if recurring_calendar {
            req.max_runs.map(|m| m.max(1))
        } else if loop_enabled {
            None
        } else {
            Some(req.max_runs.unwrap_or(1).max(1))
        };
        let schedule_start_at = if let Some(fr) = parsed_first_run {
            fr
        } else if schedule_kind == "interval" {
            if let Some(secs) = req.interval_seconds {
                now_ts + secs as f64
            } else {
                now_ts
            }
        } else if schedule_kind == "rrule" {
            now_ts.ceil()
        } else {
            now_ts
        };

        let mut extra = BTreeMap::new();
        extra.insert("schedule_start_at".into(), serde_json::json!(schedule_start_at));
        let mut job = Job {
            id: id.clone(),
            session_id: session_id.clone(),
            title: title.clone(),
            prompt,
            cron_expression: if schedule_kind == "cron" { cron_clean } else { None },
            interval_seconds: if schedule_kind == "interval" { req.interval_seconds } else { None },
            timezone: Some(tz),
            enabled: req.enabled.unwrap_or(true),
            context_mode,
            archive_successful_runs: req.archive_successful_runs.unwrap_or(false),
            next_run_at: None,
            next_run_at_iso: None,
            scheduled_run_at: None,
            scheduled_run_at_iso: None,
            first_run_at: first_run_clean,
            last_run_at: None,
            last_run_started_at: None,
            loop_enabled: Some(loop_enabled),
            manual_run_pending: false,
            schedule_kind: Some(schedule_kind.clone()),
            rrule: if schedule_kind == "rrule" { rrule_clean } else { None },
            backend,
            model: req.model.and_then(non_empty),
            effort: req.effort.and_then(non_empty),
            chat_references,
            team_references,
            run_count: 0,
            max_runs,
            created_at: Some(now_iso.clone()),
            updated_at: Some(now_iso),
            extra,
        };
        if job.enabled {
            if let Some(fr) = parsed_first_run {
                // Validate cron/rrule even when an explicit first_run_at overrides the first slot.
                if recurring_calendar {
                    let _ = compute_next_occurrence(&job, now, false).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
                }
                job.next_run_at = Some(fr);
                job.next_run_at_iso = epoch_to_iso(fr);
                job.scheduled_run_at = Some(fr);
                job.scheduled_run_at_iso = job.next_run_at_iso.clone();
            } else if schedule_kind == "interval" {
                let next = job.interval_seconds.map(|_| schedule_start_at);
                job.next_run_at = next;
                job.next_run_at_iso = next.and_then(epoch_to_iso);
                job.scheduled_run_at = next;
                job.scheduled_run_at_iso = job.next_run_at_iso.clone();
            } else {
                refresh_next_run(&mut job, now).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
                if job.next_run_at.is_none() {
                    job.enabled = false;
                }
            }
        }

        let total_jobs = {
            let mut map = self.jobs.lock();
            map.insert(id, job.clone());
            self.persist_locked(&map);
            map.len()
        };
        let _ = self.store.upsert_job(&job);
        self.store.set_jobs_count(total_jobs);
        let _ = self.emit_job_event(&job, "job_created", None, Some(&format!("Scheduled job created: {title}")));
        self.notify_wakeup();
        Ok(job)
    }

    pub fn update_job(&self, job_id: &str, expected_session_id: Option<&str>, patch: UpdateJobBody) -> Result<Job, (StatusCode, String)> {
        let updated = {
            let mut map = self.jobs.lock();
            let existing = map.get(job_id).cloned().ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
            if expected_session_id.is_some_and(|sid| existing.session_id != sid) {
                return Err((StatusCode::NOT_FOUND, "job not found".into()));
            }
            let parent = self.store.get_session(&existing.session_id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let mut job = existing;
            let was_enabled = job.enabled;
            let current_kind = infer_schedule_kind(&job);

            if parent.as_ref().is_some_and(|s| s.archived) {
                if patch.enabled == Some(true) {
                    return Err((StatusCode::CONFLICT, "unarchive this chat before enabling scheduled jobs".into()));
                }
                job.enabled = false;
            }
            if let Some(t) = patch.title {
                let c = t.trim().to_string();
                if c.is_empty() { return Err((StatusCode::UNPROCESSABLE_ENTITY, "title must not be empty".into())); }
                if c.chars().count() > MAX_JOB_TITLE_CHARS { return Err((StatusCode::BAD_REQUEST, format!("title exceeds {MAX_JOB_TITLE_CHARS} characters"))); }
                job.title = c;
            }
            if let Some(p) = patch.prompt {
                let c = p.trim().to_string();
                if c.is_empty() { return Err((StatusCode::UNPROCESSABLE_ENTITY, "prompt must not be empty".into())); }
                if c.chars().count() > MAX_JOB_PROMPT_CHARS { return Err((StatusCode::BAD_REQUEST, format!("prompt exceeds {MAX_JOB_PROMPT_CHARS} characters"))); }
                job.prompt = c;
            }
            if let Some(refs) = patch.chat_references {
                validate_job_chat_references(&self.store, &job.session_id, &refs, false)?;
                job.chat_references = refs;
            }
            if let Some(trefs) = patch.team_references {
                job.team_references = trefs;
            }
            if patch.context_mode.is_some() || patch.backend.is_some() {
                let sess = parent.as_ref().ok_or((StatusCode::NOT_FOUND, "session not found".into()))?;
                let next_cm = patch.context_mode.as_deref().or(Some(job.context_mode.as_str()));
                let next_be = match patch.backend {
                    Some(b) => b,
                    None => job.backend,
                };
                let (cm, be) = resolve_job_context_contract(sess, if patch.context_mode.is_some() { next_cm } else { None }, next_be)?;
                if patch.context_mode.is_some() || (patch.backend.is_some() && cm == "standalone") {
                    job.context_mode = cm;
                }
                if patch.backend.is_some() {
                    job.backend = be;
                }
            }
            if let Some(v) = patch.enabled {
                if !parent.as_ref().is_some_and(|s| s.archived) {
                    job.enabled = v;
                }
            }
            if let Some(v) = patch.archive_successful_runs { job.archive_successful_runs = v; }
            if let Some(v) = patch.model { job.model = v.and_then(non_empty); }
            if let Some(v) = patch.effort { job.effort = v.and_then(non_empty); }
            if let Some(v) = patch.first_run_at { job.first_run_at = v.and_then(non_empty); }

            let old_tz = job.timezone.clone().unwrap_or_else(|| "UTC".into());
            let next_tz = match patch.timezone {
                Some(opt) => normalize_job_timezone(opt.as_deref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?,
                None => normalize_job_timezone(Some(&old_tz)).unwrap_or_else(|_| "UTC".into()),
            };
            job.timezone = Some(next_tz.clone());

            // Preserve calendar schedule for legacy v7 clients that send interval fields without
            // explicitly clearing cron/rrule or changing schedule_kind.
            let requested_kind_raw = patch.schedule_kind.as_ref().and_then(|o| o.as_deref()).map(str::trim).map(str::to_ascii_lowercase).filter(|s| !s.is_empty());
            let explicit_clear_calendar = matches!(patch.cron_expression, Some(None)) || matches!(patch.rrule, Some(None));
            let legacy_interval_patch = (current_kind == "cron" || current_kind == "rrule")
                && requested_kind_raw.is_none()
                && !explicit_clear_calendar
                && matches!(patch.interval_seconds, Some(Some(_)))
                && !matches!(patch.cron_expression, Some(Some(_)))
                && !matches!(patch.rrule, Some(Some(_)));

            let patch_interval = if legacy_interval_patch { None } else { patch.interval_seconds };
            let patch_loop = if legacy_interval_patch { None } else { patch.loop_enabled };
            let patch_max_runs = if legacy_interval_patch { None } else { patch.max_runs };

            let mut supplied_kinds = Vec::new();
            if matches!(patch_interval, Some(Some(_))) { supplied_kinds.push("interval"); }
            if patch.cron_expression.as_ref().and_then(|o| o.as_deref()).is_some_and(|s| !s.trim().is_empty()) { supplied_kinds.push("cron"); }
            if patch.rrule.as_ref().and_then(|o| o.as_deref()).is_some_and(|s| !s.trim().is_empty()) { supplied_kinds.push("rrule"); }
            if supplied_kinds.len() > 1 {
                return Err((StatusCode::BAD_REQUEST, "choose only one schedule expression".into()));
            }
            let requested_kind = match requested_kind_raw.as_deref() {
                None => None,
                Some("once") | Some("interval") => Some("interval"),
                Some("cron") => Some("cron"),
                Some("rrule") => Some("rrule"),
                Some(_) => return Err((StatusCode::BAD_REQUEST, "schedule_kind must be one of ['cron', 'interval', 'rrule']".into())),
            };
            if let (Some(rk), Some(&sk)) = (requested_kind, supplied_kinds.first()) {
                if rk != sk {
                    return Err((StatusCode::BAD_REQUEST, "schedule fields conflict with schedule_kind".into()));
                }
            }
            let prev_cron = job.cron_expression.clone();
            let prev_rrule = job.rrule.clone();
            let prev_interval = job.interval_seconds;

            if let Some(v) = patch.cron_expression { job.cron_expression = v.and_then(non_empty); }
            if let Some(v) = patch_interval { job.interval_seconds = v; }
            if let Some(v) = patch.rrule {
                job.rrule = v.and_then(non_empty).map(|s| s.strip_prefix("RRULE:").or_else(|| s.strip_prefix("rrule:")).unwrap_or(&s).trim().to_string());
            }
            let next_kind = requested_kind
                .map(ToString::to_string)
                .or_else(|| supplied_kinds.first().map(|s| s.to_string()))
                .unwrap_or_else(|| infer_schedule_kind(&job));
            match next_kind.as_str() {
                "interval" => {
                    if job.interval_seconds == Some(0) {
                        return Err((StatusCode::UNPROCESSABLE_ENTITY, "interval_seconds must be >= 1".into()));
                    }
                    job.cron_expression = None;
                    job.rrule = None;
                    if let Some(lp) = patch_loop {
                        job.loop_enabled = Some(lp);
                    } else if current_kind != "interval" {
                        job.loop_enabled = Some(false);
                    }
                    if let Some(mr) = patch_max_runs {
                        job.max_runs = if job.loop_enabled == Some(true) { None } else { mr.map(|m| m.max(1)) };
                    } else if patch_loop == Some(true) {
                        job.max_runs = None;
                    }
                }
                "cron" => {
                    if job.cron_expression.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        return Err((StatusCode::BAD_REQUEST, "cron_expression is required for a cron schedule".into()));
                    }
                    job.interval_seconds = None;
                    job.rrule = None;
                    job.loop_enabled = Some(true);
                    if let Some(mr) = patch_max_runs {
                        job.max_runs = mr.map(|m| m.max(1));
                    }
                }
                _ => {
                    let expr = job.rrule.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        .ok_or((StatusCode::BAD_REQUEST, "rrule is required for an RRULE schedule".into()))?;
                    validate_rrule(expr).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
                    job.interval_seconds = None;
                    job.cron_expression = None;
                    job.loop_enabled = Some(true);
                    if let Some(mr) = patch_max_runs {
                        job.max_runs = mr.map(|m| m.max(1));
                    }
                }
            }
            job.schedule_kind = Some(next_kind.clone());

            let schedule_changed = next_kind != current_kind
                || next_tz != old_tz
                || job.cron_expression != prev_cron
                || job.rrule != prev_rrule
                || job.interval_seconds != prev_interval;
            let now = Utc::now();
            let now_ts = now.timestamp() as f64;
            if schedule_changed {
                let anchor = if next_kind == "interval" {
                    if let Some(secs) = job.interval_seconds { now_ts + secs as f64 } else { now_ts }
                } else if next_kind == "rrule" {
                    now_ts.ceil()
                } else {
                    now_ts
                };
                job.extra.insert("schedule_start_at".into(), serde_json::json!(anchor));
            }
            if let Some(v) = patch.scheduled_run_at {
                job.scheduled_run_at = v;
                job.scheduled_run_at_iso = v.and_then(epoch_to_iso);
            }

            let exhausted = job.max_runs.is_some_and(|m| job.run_count >= m);
            if exhausted {
                job.enabled = false;
            }
            let has_next_run_field = patch.next_run_at.is_some();
            let parsed_explicit_next: Option<f64> = match patch.next_run_at {
                Some(Some(NextRunAtInput::Epoch(ts))) => {
                    if !ts.is_finite() {
                        return Err((StatusCode::BAD_REQUEST, "job timestamp must be finite".into()));
                    }
                    Some(ts)
                }
                Some(Some(NextRunAtInput::Iso(raw))) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(parse_job_timestamp(trimmed, &next_tz).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?)
                    }
                }
                _ => None,
            };
            let reset_to_schedule = has_next_run_field && parsed_explicit_next.is_none();

            if next_kind == "interval" {
                if let Some(ts) = parsed_explicit_next {
                    // Re-anchor interval cadence to the chosen next_run_at.
                    job.extra.insert("schedule_start_at".into(), serde_json::json!(ts));
                }
            }
            if !job.enabled {
                job.next_run_at = None;
                job.next_run_at_iso = None;
                job.scheduled_run_at = None;
                job.scheduled_run_at_iso = None;
            } else if let Some(ts) = parsed_explicit_next {
                job.next_run_at = Some(ts);
                job.next_run_at_iso = epoch_to_iso(ts);
                job.scheduled_run_at = Some(ts);
                job.scheduled_run_at_iso = job.next_run_at_iso.clone();
            } else if reset_to_schedule || schedule_changed || (!was_enabled && job.enabled) || job.next_run_at.is_none() {
                if next_kind == "interval" && !was_enabled && job.enabled {
                    if let Some(secs) = job.interval_seconds {
                        job.extra.insert("schedule_start_at".into(), serde_json::json!(now_ts + secs as f64));
                    }
                }
                refresh_next_run(&mut job, now).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
                if job.next_run_at.is_none() {
                    job.enabled = false;
                }
            }

            job.updated_at = Some(now.to_rfc3339());
            map.insert(job_id.to_string(), job.clone());
            self.persist_locked(&map);
            job
        };
        let _ = self.store.upsert_job(&updated);
        self.store.clear_scheduled_job_stop_hold(&updated.session_id);
        let _ = self.emit_job_event(&updated, "job_updated", None, Some(&format!("Scheduled job updated: {}", updated.title)));
        self.notify_wakeup();
        Ok(updated)
    }

    pub fn delete_job(&self, job_id: &str, expected_session_id: Option<&str>) -> Result<bool, (StatusCode, String)> {
        let (deleted_job, remaining) = {
            let mut map = self.jobs.lock();
            let existing = map.get(job_id).ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
            if expected_session_id.is_some_and(|sid| existing.session_id != sid) {
                return Err((StatusCode::NOT_FOUND, "job not found".into()));
            }
            let removed = map.remove(job_id).unwrap();
            let rem = map.len();
            self.persist_locked(&map);
            (removed, rem)
        };
        let _ = self.store.delete_job(job_id);
        self.store.set_jobs_count(remaining);
        let _ = self.emit_job_event(
            &deleted_job,
            "job_deleted",
            None,
            Some(&format!("Scheduled job deleted: {}", deleted_job.title)),
        );
        Ok(true)
    }

    fn resource_blocker(&self) -> Option<String> {
        let active = self.active_runs.load(Ordering::Acquire);
        if active >= self.max_active_runs {
            return Some(format!("active job run limit ({}) reached", self.max_active_runs));
        }
        let avail = self.mem_override_mb.lock().or_else(available_memory_mb);
        if let Some(mb) = avail {
            if mb < self.min_available_mem_mb {
                return Some(format!("available memory ({} MB) below minimum ({} MB)", mb, self.min_available_mem_mb));
            }
        }
        None
    }

    pub fn run_job_now(&self, job_id: &str, manual: bool) -> Result<JobRunNowResult, (StatusCode, String)> {
        if !self.in_flight.lock().insert(job_id.to_string()) {
            let job = self.get_job(job_id).ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
            return Ok(JobRunNowResult {
                ok: true,
                job_id: job_id.to_string(),
                job: public_job_json(&job),
                run_id: None,
                queued: manual,
                deferred: true,
                manual_run_pending: job.manual_run_pending,
                message: "Manual run admission is already in progress.".into(),
            });
        }
        let _guard = InFlightGuard { set: &self.in_flight, job_id: job_id.to_string() };

        let job = self.get_job(job_id).ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
        let parent = self.store.get_session(&job.session_id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((StatusCode::NOT_FOUND, "session not found".into()))?;
        if parent.archived {
            self.pause_for_session(&job.session_id);
            return Err((StatusCode::CONFLICT, "unarchive this chat before running scheduled jobs".into()));
        }

        // Revalidate durable chat references before launching; pause and emit a repair-required
        // job_error if any saved target chat was deleted or archived.
        if let Err((_code, detail)) = validate_job_chat_references(&self.store, &job.session_id, &job.chat_references, true) {
            let paused = {
                let mut map = self.jobs.lock();
                if let Some(j) = map.get_mut(job_id) {
                    j.enabled = false;
                    j.next_run_at = None;
                    j.next_run_at_iso = None;
                    j.scheduled_run_at = None;
                    j.scheduled_run_at_iso = None;
                    j.manual_run_pending = false;
                    j.extra.remove("manual_run_defer_reason");
                    j.updated_at = Some(Utc::now().to_rfc3339());
                    let out = j.clone();
                    self.persist_locked(&map);
                    Some(out)
                } else {
                    None
                }
            };
            if let Some(paused_job) = paused {
                let _ = self.store.upsert_job(&paused_job);
                let mut extra = BTreeMap::new();
                extra.insert("job_id".into(), Value::String(paused_job.id.clone()));
                extra.insert("job_title".into(), Value::String(paused_job.title.clone()));
                extra.insert("job".into(), provider_public_job_json(&paused_job));
                extra.insert("error_code".into(), Value::String("scheduled_chat_reference_invalid".into()));
                extra.insert("repair_required".into(), Value::Bool(true));
                let _ = self.store.append_event(
                    &paused_job.session_id,
                    Event {
                        event_type: "job_error".into(),
                        is_error: Some(true),
                        message: Some(format!(
                            "Scheduled job paused: {} — its saved @ chat target is invalid ({detail}). Edit or remove the target, then re-enable the job.",
                            paused_job.title
                        )),
                        extra,
                        ..Default::default()
                    },
                    4096,
                );
            }
            return Err((StatusCode::CONFLICT, detail));
        }

        let retry_secs = std::env::var("JOB_BUSY_RETRY_SECONDS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .map(|s| s.max(5))
            .unwrap_or(DEFAULT_JOB_BUSY_RETRY_SECONDS);
        let queue_coord = self.queue_coord.read().clone();

        // A chat-context job never piles duplicate ticks into the user's follow-up queue while its
        // chat is busy or explicitly stopped by the user.
        if job.context_mode != "standalone" {
            if !manual && self.store.is_scheduled_job_stop_held(&job.session_id) {
                let mut map = self.jobs.lock();
                if let Some(j) = map.get_mut(job_id) {
                    let now = Utc::now();
                    let next = now + Duration::seconds(retry_secs);
                    let prev_reason = j.extra.get("last_defer_reason").and_then(|v| v.as_str()).map(ToString::to_string);
                    j.next_run_at = Some(next.timestamp() as f64);
                    j.next_run_at_iso = Some(next.to_rfc3339());
                    j.extra.insert("last_defer_reason".into(), Value::String(JOB_STOPPED_BY_USER_DETAIL.into()));
                    j.extra.insert("last_deferred_at".into(), Value::String(now.to_rfc3339()));
                    j.updated_at = Some(now.to_rfc3339());
                    let updated = j.clone();
                    self.persist_locked(&map);
                    let _ = self.store.upsert_job(&updated);
                    if prev_reason.as_deref() != Some(JOB_STOPPED_BY_USER_DETAIL) {
                        let _ = self.emit_job_event(&updated, "job_deferred", None, Some(JOB_STOPPED_BY_USER_DETAIL));
                    }
                    return Ok(JobRunNowResult {
                        ok: true, job_id: job_id.to_string(), job: public_job_json(&updated),
                        run_id: None, queued: false, deferred: true, manual_run_pending: updated.manual_run_pending,
                        message: format!("Deferred: {}", JOB_STOPPED_BY_USER_DETAIL),
                    });
                }
            }
            let chat_busy = parent.running
                || self.store.is_session_running(&job.session_id)
                || queue_coord.as_ref().is_some_and(|c| c.has_active_queue(&job.session_id));
            if chat_busy {
                let mut map = self.jobs.lock();
                if let Some(j) = map.get_mut(job_id) {
                    let now = Utc::now();
                    if manual {
                        j.manual_run_pending = true;
                        j.extra.insert("manual_run_defer_reason".into(), Value::String(JOB_CHAT_BUSY_DETAIL.into()));
                    } else {
                        let next = now + Duration::seconds(retry_secs);
                        j.next_run_at = Some(next.timestamp() as f64);
                        j.next_run_at_iso = Some(next.to_rfc3339());
                        j.extra.insert("last_defer_reason".into(), Value::String(JOB_CHAT_BUSY_DETAIL.into()));
                        j.extra.insert("last_deferred_at".into(), Value::String(now.to_rfc3339()));
                    }
                    j.updated_at = Some(now.to_rfc3339());
                    let updated = j.clone();
                    self.persist_locked(&map);
                    let _ = self.store.upsert_job(&updated);
                    return Ok(JobRunNowResult {
                        ok: true,
                        job_id: job_id.to_string(),
                        job: public_job_json(&updated),
                        run_id: None,
                        queued: manual,
                        deferred: true,
                        manual_run_pending: updated.manual_run_pending,
                        message: if manual {
                            format!(
                                "Run now is queued for {}: {}. It will start automatically when the chat is available.",
                                updated.title, JOB_CHAT_BUSY_DETAIL
                            )
                        } else {
                            format!("Deferred: {}", JOB_CHAT_BUSY_DETAIL)
                        },
                    });
                }
            }
        }
        if manual {
            self.store.clear_scheduled_job_stop_hold(&job.session_id);
        }

        if let Some(reason) = self.resource_blocker() {
            let mut map = self.jobs.lock();
            if let Some(j) = map.get_mut(job_id) {
                if manual {
                    j.manual_run_pending = true;
                    j.extra.insert("manual_run_defer_reason".into(), Value::String(reason.clone()));
                } else {
                    let next = Utc::now() + Duration::seconds(retry_secs);
                    j.next_run_at = Some(next.timestamp() as f64);
                    j.next_run_at_iso = Some(next.to_rfc3339());
                    j.extra.insert("last_defer_reason".into(), Value::String(reason.clone()));
                }
                j.updated_at = Some(Utc::now().to_rfc3339());
                let updated = j.clone();
                self.persist_locked(&map);
                let _ = self.store.upsert_job(&updated);
                let _ = self.emit_job_event(&updated, "job_deferred", None, Some(&reason));
                return Ok(JobRunNowResult {
                    ok: true, job_id: job_id.to_string(), job: public_job_json(&updated),
                    run_id: None, queued: manual, deferred: true, manual_run_pending: updated.manual_run_pending,
                    message: format!("Deferred: {}", reason),
                });
            }
        }

        self.active_runs.fetch_add(1, Ordering::AcqRel);
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let run_backend = if job.context_mode == "standalone" {
            job.backend.unwrap_or(parent.backend)
        } else {
            parent.backend
        };
        let target_sess = if job.context_mode == "standalone" {
            let same_backend = run_backend == parent.backend;
            // Standalone job run chats keep the exact job title and inherit parent settings.
            let created = self.store.create_session(
                None,
                job.title.clone(),
                run_backend,
                parent.folder.clone(),
                parent.cwd.clone(),
                job.model.clone().or_else(|| same_backend.then(|| parent.model.clone()).flatten()),
                job.effort.clone().or_else(|| same_backend.then(|| parent.effort.clone()).flatten()),
            ).map_err(|e| {
                self.active_runs.fetch_sub(1, Ordering::AcqRel);
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            })?;
            let mut patch = serde_json::Map::new();
            patch.insert(
                "scheduled_job_run".into(),
                serde_json::json!({ "job_id": job.id, "session_id": parent.id }),
            );
            if let Some(ref sp) = parent.system_prompt {
                patch.insert("system_prompt".into(), Value::String(sp.clone()));
            }
            for k in ["provider_jobs_access", "codex_approvals_reviewer"] {
                if let Some(v) = parent.extra.get(k) {
                    patch.insert(k.into(), v.clone());
                }
            }
            if same_backend {
                if let Some(ref cp) = parent.codex_provider {
                    patch.insert("codex_provider".into(), Value::String(cp.clone()));
                }
                if let Some(sl) = parent.subagent_limit {
                    patch.insert("subagent_limit".into(), serde_json::json!(sl));
                }
                if let Some(v) = parent.extra.get("gemini_permission_mode") {
                    patch.insert("gemini_permission_mode".into(), v.clone());
                }
            }
            self.store
                .patch_session(&created.id, &Value::Object(patch))
                .unwrap_or(created)
        } else {
            parent
        };
        let target_session_id = target_sess.id.clone();

        let now = Utc::now();
        let now_ts = now.timestamp() as f64;
        let now_iso = now.to_rfc3339();
        let admitted_scheduled_at = if manual {
            now_ts
        } else {
            job.scheduled_run_at.or(job.next_run_at).unwrap_or(now_ts)
        };

        let updated = {
            let mut map = self.jobs.lock();
            let j = map.get_mut(job_id).ok_or_else(|| {
                self.active_runs.fetch_sub(1, Ordering::AcqRel);
                (StatusCode::NOT_FOUND, "job not found".into())
            })?;
            let current_scheduled_at = j.scheduled_run_at.or(j.next_run_at);
            j.manual_run_pending = false;
            j.extra.remove("last_defer_reason");
            j.extra.remove("manual_run_defer_reason");
            j.last_run_started_at = Some(now_iso.clone());
            j.last_run_at = Some(now_iso.clone());
            if manual {
                j.extra.insert("last_manual_run_at".into(), Value::String(now_iso.clone()));
            } else {
                j.extra.insert("last_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
            }
            j.run_count = j.run_count.saturating_add(1);
            let limit_reached = j.max_runs.is_some_and(|m| j.run_count >= m);
            let kind = infer_schedule_kind(j);
            let recurring = kind == "cron"
                || kind == "rrule"
                || j.loop_enabled == Some(true)
                || (j.interval_seconds.is_some() && j.max_runs.is_some_and(|m| j.run_count < m));
            // A manual run before the next scheduled slot is additive: keep the upcoming slot.
            let preserve_future = manual
                && j.enabled
                && recurring
                && !limit_reached
                && current_scheduled_at.is_some_and(|ts| ts > now_ts);
            if preserve_future {
                // Keep j.next_run_at / j.scheduled_run_at unchanged.
            } else if limit_reached || !j.enabled || !recurring {
                j.enabled = false;
                j.next_run_at = None;
                j.next_run_at_iso = None;
                j.scheduled_run_at = None;
                j.scheduled_run_at_iso = None;
            } else {
                let advance_after_ts = admitted_scheduled_at.max(now_ts);
                let advance_after = Utc
                    .timestamp_opt(advance_after_ts as i64, 0)
                    .single()
                    .unwrap_or(now);
                let next = compute_next_occurrence(j, advance_after, false).ok().flatten();
                j.next_run_at = next.map(|dt| dt.timestamp() as f64);
                j.next_run_at_iso = next.map(|dt| dt.to_rfc3339());
                j.scheduled_run_at = j.next_run_at;
                j.scheduled_run_at_iso = j.next_run_at_iso.clone();
                if j.next_run_at.is_none() {
                    j.enabled = false;
                }
            }
            j.updated_at = Some(now_iso);
            let out = j.clone();
            self.persist_locked(&map);
            let _ = self.store.upsert_job(&out);
            out
        };

        self.store.register_scheduled_run_meta(
            &target_session_id,
            &run_id,
            ScheduledRunMeta {
                job_id: updated.id.clone(),
                job_title: updated.title.clone(),
                job_scheduled_run_at: Some(admitted_scheduled_at),
                manual_run: manual,
            },
        );

        let launcher = self.turn_launcher.read().clone();
        let is_standalone = target_session_id != updated.session_id;
        let mut launch_job = updated.clone();
        launch_job.extra.insert("_admitted_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
        launch_job.extra.insert("_admitted_manual_run".into(), Value::Bool(manual));

        if let Some(runner) = launcher {
            let mut rx = self.store.subscribe_session(&target_session_id);
            let _ = self.emit_job_event(
                &updated,
                "job_started",
                Some(&run_id),
                Some(&format!("Running {}", updated.title)),
            );
            let store_for_watch = self.store.clone();
            let active_runs = self.active_runs.clone();
            let wakeup = self.wakeup.clone();
            let queue_coord_watch = queue_coord.clone();
            let watch_job = updated.clone();
            let watch_run_id = run_id.clone();
            let watch_target_sid = target_session_id.clone();

            // Dispatch the real provider turn via the registered launcher.
            runner(
                self.store.clone(),
                target_sess,
                run_id.clone(),
                updated.prompt.clone(),
                launch_job,
            );

            // Emit `job_ran` on the owning chat immediately after launch (matching Python),
            // including `run_session_id` for standalone runs.
            let mut ran_extra = BTreeMap::new();
            ran_extra.insert("job_id".into(), Value::String(updated.id.clone()));
            ran_extra.insert("job_title".into(), Value::String(updated.title.clone()));
            ran_extra.insert("job".into(), public_job_json(&updated));
            ran_extra.insert("job_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
            ran_extra.insert("manual_run".into(), Value::Bool(manual));
            ran_extra.insert("context_mode".into(), Value::String(updated.context_mode.clone()));
            if is_standalone {
                ran_extra.insert("run_session_id".into(), Value::String(target_session_id.clone()));
            }
            let _ = self.store.append_event(
                &updated.session_id,
                Event {
                    event_type: "job_ran".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(run_backend),
                    message: Some(format!(
                        "Scheduled job ran{}{}: {}",
                        if manual { " manually" } else { "" },
                        if is_standalone { " in a new chat" } else { "" },
                        updated.title
                    )),
                    extra: ran_extra,
                    ..Default::default()
                },
                4096,
            );

            // Watch EventBus (with SQLite fallback on lag/race) for real turn completion.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30 * 60);
                    let mut terminal: Option<(String, Option<i32>, Option<bool>, Option<String>, bool)> = None;
                    let find_terminal_in_sqlite = || -> Option<(String, Option<i32>, Option<bool>, Option<String>, bool)> {
                        let evs = load_all_events_asc(&store_for_watch, &watch_target_sid).ok()?;
                        for ev in evs.into_iter().rev() {
                            if ev.run_id.as_deref() != Some(watch_run_id.as_str()) {
                                continue;
                            }
                            match ev.event_type.as_str() {
                                "turn_finished" => {
                                    let failed = ev.is_error == Some(true)
                                        || ev.exit_code.is_some_and(|c| c != 0)
                                        || ev.extra.get("status").and_then(|v| v.as_str()) == Some("failed");
                                    return Some((
                                        if failed { "failed".into() } else { "completed".into() },
                                        ev.exit_code,
                                        ev.is_error,
                                        ev.result_text.or(ev.text).or(ev.message),
                                        false,
                                    ));
                                }
                                "turn_stopped" | "turn_interrupted" => {
                                    return Some(("stopped".into(), ev.exit_code, ev.is_error, ev.message.or(ev.result_text), true));
                                }
                                "error" => {
                                    return Some(("failed".into(), ev.exit_code, Some(true), ev.message.or(ev.text), false));
                                }
                                _ => {}
                            }
                        }
                        None
                    };
                    if let Some(found) = find_terminal_in_sqlite() {
                        terminal = Some(found);
                    }
                    while terminal.is_none() {
                        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            terminal = Some(("failed".into(), None, Some(true), Some("job execution timed out".into()), false));
                            break;
                        }
                        match tokio::time::timeout(rem.min(std::time::Duration::from_secs(5)), rx.recv()).await {
                            Ok(Ok(ev)) => {
                                if ev.run_id.as_deref() != Some(watch_run_id.as_str()) {
                                    continue;
                                }
                                match ev.event_type.as_str() {
                                    "turn_finished" => {
                                        let failed = ev.is_error == Some(true)
                                            || ev.exit_code.is_some_and(|c| c != 0)
                                            || ev.extra.get("status").and_then(|v| v.as_str()) == Some("failed");
                                        terminal = Some((
                                            if failed { "failed".into() } else { "completed".into() },
                                            ev.exit_code,
                                            ev.is_error,
                                            ev.result_text.or(ev.text).or(ev.message),
                                            false,
                                        ));
                                    }
                                    "turn_stopped" | "turn_interrupted" => {
                                        terminal = Some(("stopped".into(), ev.exit_code, ev.is_error, ev.message.or(ev.result_text), true));
                                    }
                                    "error" => {
                                        terminal = Some(("failed".into(), ev.exit_code, Some(true), ev.message.or(ev.text), false));
                                    }
                                    _ => {}
                                }
                            }
                            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => {
                                if let Some(found) = find_terminal_in_sqlite() {
                                    terminal = Some(found);
                                }
                            }
                            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                                terminal = find_terminal_in_sqlite().or_else(|| {
                                    Some(("failed".into(), None, Some(true), Some("job event stream closed".into()), false))
                                });
                            }
                        }
                    }
                    let (status, exit_code, is_error, result_text, stopped) =
                        terminal.unwrap_or_else(|| ("failed".into(), None, Some(true), None, false));
                    let succeeded = status == "completed";

                    if is_standalone {
                        let mut fin_extra = BTreeMap::new();
                        fin_extra.insert("job_id".into(), Value::String(watch_job.id.clone()));
                        fin_extra.insert("job_title".into(), Value::String(watch_job.title.clone()));
                        fin_extra.insert("run_session_id".into(), Value::String(watch_target_sid.clone()));
                        fin_extra.insert("job_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
                        if status == "failed" {
                            fin_extra.insert("status".into(), Value::String("failed".into()));
                        }
                        if stopped {
                            fin_extra.insert("stopped".into(), Value::Bool(true));
                        }
                        let _ = store_for_watch.append_event(
                            &watch_job.session_id,
                            Event {
                                event_type: "job_finished".into(),
                                run_id: Some(watch_run_id.clone()),
                                backend: Some(run_backend),
                                exit_code,
                                is_error,
                                result_text: result_text.map(|t| truncate_chars(&t, JOB_RUN_HISTORY_TEXT_LIMIT)),
                                message: Some(format!("Scheduled job finished in its own chat: {}", watch_job.title)),
                                extra: fin_extra,
                                ..Default::default()
                            },
                            4096,
                        );
                        if succeeded && watch_job.archive_successful_runs {
                            // Only archive if the user hasn't taken over the standalone run chat.
                            // load-bearing: `turn_finished` is published on EventBus immediately before
                            // `finish_active_run` removes `watch_run_id`, so ignore our own just-finished run.
                            let run_events = load_all_events_asc(&store_for_watch, &watch_target_sid).unwrap_or_default();
                            let user_wrote = run_events.iter().any(|ev| {
                                matches!(ev.event_type.as_str(), "turn_queued" | "turn_steered" | "turn_started")
                                    && ev.run_id.as_deref() != Some(watch_run_id.as_str())
                                    && ev.purpose.is_none()
                            });
                            let still_busy = store_for_watch
                                .active_run_id(&watch_target_sid)
                                .is_some_and(|rid| rid != watch_run_id)
                                || queue_coord_watch.as_ref().is_some_and(|c| c.has_active_queue(&watch_target_sid));
                            if !user_wrote && !still_busy {
                                let _ = store_for_watch.patch_session(
                                    &watch_target_sid,
                                    &serde_json::json!({ "archived": true }),
                                );
                            }
                        }
                    } else if status == "failed" {
                        let mut err_extra = BTreeMap::new();
                        err_extra.insert("job_id".into(), Value::String(watch_job.id.clone()));
                        err_extra.insert("job_title".into(), Value::String(watch_job.title.clone()));
                        err_extra.insert("job".into(), public_job_json(&watch_job));
                        err_extra.insert("job_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
                        let _ = store_for_watch.append_event(
                            &watch_job.session_id,
                            Event {
                                event_type: "job_error".into(),
                                run_id: Some(watch_run_id),
                                backend: Some(run_backend),
                                is_error: Some(true),
                                message: Some(result_text.unwrap_or_else(|| format!("Failed {}", watch_job.title))),
                                extra: err_extra,
                                ..Default::default()
                            },
                            4096,
                        );
                    }
                    active_runs.fetch_sub(1, Ordering::AcqRel);
                    wakeup.notify_one();
                });
            } else {
                self.active_runs.fetch_sub(1, Ordering::AcqRel);
            }
        } else {
            let _ = self.emit_job_event(&updated, "job_started", Some(&run_id), Some(&format!("Running {}", updated.title)));
            let mut ran_extra = BTreeMap::new();
            ran_extra.insert("job_id".into(), Value::String(updated.id.clone()));
            ran_extra.insert("job_title".into(), Value::String(updated.title.clone()));
            ran_extra.insert("job".into(), public_job_json(&updated));
            ran_extra.insert("job_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
            ran_extra.insert("manual_run".into(), Value::Bool(manual));
            ran_extra.insert("context_mode".into(), Value::String(updated.context_mode.clone()));
            if is_standalone {
                ran_extra.insert("run_session_id".into(), Value::String(target_session_id.clone()));
            }
            let _ = self.store.append_event(
                &updated.session_id,
                Event {
                    event_type: "job_ran".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(run_backend),
                    message: Some(format!("Executed {}", updated.title)),
                    extra: ran_extra,
                    ..Default::default()
                },
                4096,
            );
            if is_standalone {
                let mut fin_extra = BTreeMap::new();
                fin_extra.insert("job_id".into(), Value::String(updated.id.clone()));
                fin_extra.insert("job_title".into(), Value::String(updated.title.clone()));
                fin_extra.insert("run_session_id".into(), Value::String(target_session_id.clone()));
                fin_extra.insert("job_scheduled_run_at".into(), serde_json::json!(admitted_scheduled_at));
                let _ = self.store.append_event(
                    &updated.session_id,
                    Event {
                        event_type: "job_finished".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(run_backend),
                        message: Some(format!("Scheduled job finished in its own chat: {}", updated.title)),
                        extra: fin_extra,
                        ..Default::default()
                    },
                    4096,
                );
                if updated.archive_successful_runs {
                    let _ = self.store.patch_session(&target_session_id, &serde_json::json!({ "archived": true }));
                }
            }
            self.active_runs.fetch_sub(1, Ordering::AcqRel);
        }

        Ok(JobRunNowResult {
            ok: true, job_id: job_id.to_string(), job: public_job_json(&updated),
            run_id: Some(run_id), queued: false, deferred: false, manual_run_pending: false,
            message: format!("Run now started for {}.", updated.title),
        })
    }

    pub fn has_due_jobs(&self, now: DateTime<Utc>) -> bool {
        self.jobs.lock().values().any(|j| {
            j.manual_run_pending || (j.enabled && j.next_run_at.is_some_and(|ts| ts <= now.timestamp() as f64))
        })
    }

    pub fn tick_scheduler(&self, now: DateTime<Utc>) -> usize {
        let due_ids: Vec<(String, bool)> = self.jobs.lock().values()
            .filter(|j| j.manual_run_pending || (j.enabled && j.next_run_at.is_some_and(|ts| ts <= now.timestamp() as f64)))
            .map(|j| (j.id.clone(), j.manual_run_pending))
            .collect();
        let mut executed = 0usize;
        for (jid, manual) in due_ids {
            if let Ok(res) = self.run_job_now(&jid, manual) {
                if !res.deferred { executed += 1; }
            }
        }
        executed
    }

    fn emit_job_event(&self, job: &Job, event_type: &str, run_id: Option<&str>, message: Option<&str>) -> anyhow::Result<Event> {
        let mut extra = BTreeMap::new();
        extra.insert("job_id".into(), Value::String(job.id.clone()));
        extra.insert("job_title".into(), Value::String(job.title.clone()));
        extra.insert("job".into(), public_job_json(job));
        if let Some(ts) = job.scheduled_run_at { extra.insert("job_scheduled_run_at".into(), serde_json::json!(ts)); }
        self.store.append_event(&job.session_id, Event {
            event_type: event_type.into(), run_id: run_id.map(ToString::to_string),
            message: message.map(ToString::to_string), extra, ..Default::default()
        }, 4096)
    }
}

pub fn spawn_jobs_daemon(jobs: Arc<JobsStore>, mut shutdown_rx: broadcast::Receiver<()>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                _ = jobs.wakeup.notified() => {
                    let now = Utc::now();
                    if jobs.has_due_jobs(now) {
                        let jobs_bg = jobs.clone();
                        let _ = tokio::task::spawn_blocking(move || jobs_bg.tick_scheduler(now)).await;
                    }
                }
                _ = interval.tick() => {
                    let now = Utc::now();
                    if jobs.has_due_jobs(now) {
                        let jobs_bg = jobs.clone();
                        let _ = tokio::task::spawn_blocking(move || jobs_bg.tick_scheduler(now)).await;
                    }
                }
            }
        }
    })
}

pub fn spawn_jobs_daemon_for_store(store: Arc<ServerStore>, shutdown_rx: broadcast::Receiver<()>) -> tokio::task::JoinHandle<()> {
    spawn_jobs_daemon(Arc::new(JobsStore::from_store(store)), shutdown_rx)
}

pub fn normalize_job_timezone(raw: Option<&str>) -> Result<String, String> {
    let cleaned = raw.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("UTC");
    CronTimeZone::resolve(Some(cleaned))
        .map(|_| cleaned.to_string())
        .map_err(|_| format!("invalid IANA timezone: {cleaned}"))
}

pub fn parse_job_timestamp(raw: &str, timezone_name: &str) -> Result<f64, String> {
    let clean = raw.trim();
    if clean.is_empty() {
        return Err("invalid job timestamp".into());
    }
    if let Ok(numeric) = clean.parse::<f64>() {
        if !numeric.is_finite() {
            return Err("job timestamp must be finite".into());
        }
        Utc.timestamp_opt(numeric as i64, 0)
            .single()
            .ok_or_else(|| "job timestamp is outside the supported range".to_string())?;
        return Ok(numeric);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(clean) {
        return Ok(dt.with_timezone(&Utc).timestamp() as f64);
    }
    let naive = NaiveDateTime::parse_from_str(clean, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(clean, "%Y-%m-%dT%H:%M"))
        .or_else(|_| NaiveDateTime::parse_from_str(clean, "%Y-%m-%d %H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(clean, "%Y-%m-%d %H:%M"))
        .map_err(|_| "invalid job timestamp".to_string())?;
    let tz = CronTimeZone::resolve(Some(timezone_name))
        .map_err(|_| format!("invalid IANA timezone: {timezone_name}"))?;
    let utc = tz
        .local_to_utc_first(naive)
        .ok_or_else(|| "job timestamp does not exist in the selected timezone".to_string())?;
    Ok(utc.timestamp() as f64)
}

fn resolve_job_context_contract(
    parent: &Session,
    context_mode: Option<&str>,
    backend: Option<Backend>,
) -> Result<(String, Option<Backend>), (StatusCode, String)> {
    let explicit = context_mode.is_some();
    let mut mode = match context_mode.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("chat") => "chat".to_string(),
        Some("standalone") => "standalone".to_string(),
        Some(_) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "context_mode must be 'chat' or 'standalone'".into(),
            ))
        }
    };
    if !explicit && backend.is_some_and(|b| b != parent.backend) {
        mode = "standalone".into();
    }
    if mode == "chat" && backend.is_some_and(|b| b != parent.backend) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "A job that continues in this chat must use the parent chat backend ({}); choose standalone context to use {}.",
                parent.backend.as_str(),
                backend.unwrap().as_str()
            ),
        ));
    }
    Ok((mode, backend))
}

fn validate_job_chat_references(
    store: &ServerStore,
    session_id: &str,
    refs: &[ChatReference],
    redact_detail: bool,
) -> Result<(), (StatusCode, String)> {
    for chip in refs {
        if chip.target_kind.is_some() {
            continue;
        }
        let target_id = chip.session_id.trim();
        if target_id.is_empty() || target_id == session_id {
            return Err((StatusCode::BAD_REQUEST, "invalid chat reference target".into()));
        }
        let target = store
            .get_session(target_id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        match target {
            None => {
                return Err((
                    StatusCode::CONFLICT,
                    if redact_detail {
                        "saved chat target no longer exists".into()
                    } else {
                        format!("referenced chat {target_id} not found")
                    },
                ));
            }
            Some(s) if s.archived => {
                return Err((
                    StatusCode::CONFLICT,
                    if redact_detail {
                        "saved chat target is archived".into()
                    } else {
                        format!("referenced chat {} is archived", s.title)
                    },
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

pub fn compute_next_run(job: &Job, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, String> {
    compute_next_occurrence(job, after, false)
}

pub fn compute_next_occurrence(
    job: &Job,
    after: DateTime<Utc>,
    inclusive: bool,
) -> Result<Option<DateTime<Utc>>, String> {
    if !job.enabled {
        return Ok(None);
    }
    let kind = infer_schedule_kind(job);
    let after_ts = after.timestamp() as f64;
    let anchor_ts = job
        .extra
        .get("schedule_start_at")
        .and_then(|v| v.as_f64())
        .or(job.scheduled_run_at)
        .or(job.next_run_at);

    if kind == "cron" {
        if let Some(expr) = job.cron_expression.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let base_ts = anchor_ts.map(|a| a.max(after_ts)).unwrap_or(after_ts);
            let base = Utc.timestamp_opt(base_ts as i64, 0).single().unwrap_or(after);
            let probe = if inclusive { base - Duration::seconds(1) } else { base };
            return parse_and_next_cron_in_tz(expr, probe, job.timezone.as_deref(), Some(&job.id))
                .map(Some)
                .map_err(|e| e.to_string());
        }
    }
    if kind == "rrule" {
        if let Some(rrule) = job.rrule.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let tz = job.timezone.as_deref().unwrap_or("UTC");
            let anchor = anchor_ts
                .and_then(|ts| Utc.timestamp_opt(ts as i64, 0).single())
                .unwrap_or(after);
            return compute_next_rrule_in_tz(rrule, tz, anchor, after, inclusive);
        }
    }
    if let Some(secs) = job.interval_seconds {
        if secs == 0 {
            return Err("interval_seconds must be >= 1".into());
        }
        let anchor = anchor_ts.unwrap_or(after_ts + secs as f64);
        if anchor > after_ts || (inclusive && anchor >= after_ts) {
            return Ok(Utc.timestamp_opt(anchor as i64, 0).single());
        }
        let step = secs as f64;
        let steps = ((after_ts - anchor) / step).floor();
        let mut cand = anchor + steps * step;
        if cand < after_ts || (!inclusive && cand <= after_ts) {
            cand += step;
        }
        return Ok(Utc.timestamp_opt(cand as i64, 0).single());
    }
    if let Some(ts) = anchor_ts {
        let dt = Utc.timestamp_opt(ts as i64, 0).single().ok_or("invalid scheduled_run_at")?;
        return Ok((ts > after_ts || (inclusive && ts >= after_ts) || job.run_count == 0).then_some(dt));
    }
    if let Some(iso) = job.first_run_at.as_deref() {
        let ts = parse_job_timestamp(iso, job.timezone.as_deref().unwrap_or("UTC"))?;
        let dt = Utc.timestamp_opt(ts as i64, 0).single().ok_or("invalid first_run_at")?;
        return Ok((ts > after_ts || (inclusive && ts >= after_ts) || job.run_count == 0).then_some(dt));
    }
    Ok(None)
}

#[derive(Debug, Clone)]
struct ParsedRrule {
    freq: String,
    interval: i64,
    count: Option<usize>,
    until: Option<DateTime<Utc>>,
    byhour: Vec<u32>,
    byminute: Vec<u32>,
    bysecond: Vec<u32>,
    byday: Vec<(Option<i32>, Weekday)>,
    bymonthday: Vec<i32>,
    bymonth: Vec<u32>,
}

fn validate_rrule(rrule: &str) -> Result<ParsedRrule, String> {
    let cleaned = rrule.trim();
    let body = cleaned
        .strip_prefix("RRULE:")
        .or_else(|| cleaned.strip_prefix("rrule:"))
        .unwrap_or(cleaned)
        .trim();
    if body.is_empty() {
        return Err("rrule is required for an RRULE schedule".into());
    }
    if body.contains('\n') || body.contains('\r') {
        return Err("rrule must be one RFC 5545 RRULE property, not an iCalendar document".into());
    }
    let mut parts: HashMap<String, String> = HashMap::new();
    for seg in body.split(';') {
        if seg.trim().is_empty() {
            continue;
        }
        let (k, v) = seg.split_once('=').ok_or("invalid RFC 5545 RRULE property")?;
        let key = k.trim().to_ascii_uppercase();
        let val = v.trim().to_ascii_uppercase();
        if key.is_empty() || val.is_empty() {
            return Err("invalid RFC 5545 RRULE property".into());
        }
        if !matches!(
            key.as_str(),
            "FREQ" | "INTERVAL" | "COUNT" | "UNTIL" | "BYHOUR" | "BYMINUTE" | "BYSECOND"
                | "BYDAY" | "BYMONTHDAY" | "BYMONTH" | "WKST" | "BYYEARDAY" | "BYWEEKNO" | "BYSETPOS"
        ) {
            return Err(format!("unsupported RFC 5545 RRULE part: {key}"));
        }
        if parts.insert(key.clone(), val).is_some() {
            return Err(format!("RRULE part may appear only once: {key}"));
        }
    }
    let freq = parts.get("FREQ").cloned().ok_or("RRULE missing FREQ")?;
    if !matches!(freq.as_str(), "HOURLY" | "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY") {
        return Err(format!("unsupported RRULE FREQ={freq}"));
    }
    if parts.contains_key("COUNT") && parts.contains_key("UNTIL") {
        return Err("RRULE cannot contain both COUNT and UNTIL".into());
    }
    let interval: i64 = match parts.get("INTERVAL") {
        Some(s) => {
            let n: i64 = s.parse().map_err(|_| "RRULE INTERVAL must be a positive integer")?;
            if n < 1 { return Err("RRULE INTERVAL must be at least 1".into()); }
            n
        }
        None => 1,
    };
    let count: Option<usize> = match parts.get("COUNT") {
        Some(s) => {
            let n: usize = s.parse().map_err(|_| "RRULE COUNT must be a positive integer")?;
            if n < 1 { return Err("RRULE COUNT must be at least 1".into()); }
            if n > MAX_RRULE_COUNT { return Err(format!("RRULE COUNT must be at most {MAX_RRULE_COUNT}")); }
            Some(n)
        }
        None => None,
    };
    let until: Option<DateTime<Utc>> = match parts.get("UNTIL") {
        Some(s) => Some(parse_rrule_until(s)?),
        None => None,
    };
    let parse_u32_list = |key: &str, max: u32, min: u32| -> Result<Vec<u32>, String> {
        let Some(raw) = parts.get(key) else { return Ok(Vec::new()); };
        let mut out = Vec::new();
        for item in raw.split(',') {
            let n: u32 = item.trim().parse().map_err(|_| format!("RRULE {key} contains an invalid integer"))?;
            if n < min || n > max {
                return Err(format!("RRULE {key} contains a value outside its RFC 5545 range"));
            }
            out.push(n);
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    };
    let byhour = parse_u32_list("BYHOUR", 23, 0)?;
    let byminute = parse_u32_list("BYMINUTE", 59, 0)?;
    let bysecond = parse_u32_list("BYSECOND", 59, 0)?;
    let bymonth = parse_u32_list("BYMONTH", 12, 1)?;
    let mut bymonthday = Vec::new();
    if let Some(raw) = parts.get("BYMONTHDAY") {
        if freq == "WEEKLY" {
            return Err("RRULE BYMONTHDAY is not valid with WEEKLY".into());
        }
        for item in raw.split(',') {
            let n: i32 = item.trim().parse().map_err(|_| "RRULE BYMONTHDAY contains an invalid integer")?;
            if n == 0 || !(-31..=31).contains(&n) {
                return Err("RRULE BYMONTHDAY contains a value outside its RFC 5545 range".into());
            }
            bymonthday.push(n);
        }
    }
    let mut byday = Vec::new();
    if let Some(raw) = parts.get("BYDAY") {
        for tok in raw.split(',') {
            let t = tok.trim();
            if t.len() < 2 { return Err("RRULE BYDAY contains an invalid weekday".into()); }
            let (ord_str, wd_str) = t.split_at(t.len() - 2);
            let wd = parse_rrule_weekday(wd_str).ok_or("RRULE BYDAY contains an invalid weekday")?;
            let ord = if ord_str.is_empty() {
                None
            } else {
                let o: i32 = ord_str.parse().map_err(|_| "RRULE BYDAY contains an invalid weekday")?;
                if o == 0 || o.abs() > 53 {
                    return Err("RRULE BYDAY ordinal must be between 1 and 53".into());
                }
                if freq != "MONTHLY" && freq != "YEARLY" {
                    return Err("numeric BYDAY is only valid with MONTHLY or YEARLY".into());
                }
                if freq == "MONTHLY" && o.abs() > 5 {
                    return Err("numeric MONTHLY BYDAY must be between 1 and 5".into());
                }
                Some(o)
            };
            byday.push((ord, wd));
        }
    }
    Ok(ParsedRrule { freq, interval, count, until, byhour, byminute, bysecond, byday, bymonthday, bymonth })
}

fn parse_rrule_until(raw: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw.trim_end_matches('Z'), "%Y%m%dT%H%M%S") {
        return Ok(naive.and_utc());
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y%m%d") {
        return Ok(date.and_hms_opt(23, 59, 59).unwrap().and_utc());
    }
    Err(format!("invalid RRULE UNTIL timestamp: {raw}"))
}

pub fn compute_next_rrule(rrule: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    compute_next_rrule_in_tz(rrule, "UTC", after, after, false)?
        .ok_or_else(|| "RRULE has no remaining occurrences".into())
}

fn compute_next_rrule_in_tz(
    rrule: &str,
    timezone_name: &str,
    anchor_utc: DateTime<Utc>,
    after_utc: DateTime<Utc>,
    inclusive: bool,
) -> Result<Option<DateTime<Utc>>, String> {
    let parsed = validate_rrule(rrule)?;
    let tz = CronTimeZone::resolve(Some(timezone_name)).map_err(|e| e.to_string())?;
    let anchor_local = tz.utc_to_local(anchor_utc.timestamp()).map_err(|e| e.to_string())?;
    let hours = if parsed.byhour.is_empty() { vec![anchor_local.hour()] } else { parsed.byhour.clone() };
    let mins = if parsed.byminute.is_empty() { vec![anchor_local.minute()] } else { parsed.byminute.clone() };
    let secs = if parsed.bysecond.is_empty() { vec![0] } else { parsed.bysecond.clone() };

    let mut emitted = 0usize;
    let check_candidate = |cand_local: NaiveDateTime, emitted: &mut usize| -> Option<Result<DateTime<Utc>, ()>> {
        let utc = tz.local_to_utc_first(cand_local)?;
        if utc < anchor_utc {
            return None;
        }
        if let Some(until) = parsed.until {
            if utc > until {
                return Some(Err(()));
            }
        }
        *emitted += 1;
        if let Some(limit) = parsed.count {
            if *emitted > limit {
                return Some(Err(()));
            }
        }
        if utc > after_utc || (inclusive && utc >= after_utc) {
            return Some(Ok(utc));
        }
        None
    };

    match parsed.freq.as_str() {
        "HOURLY" => {
            let mut cur = anchor_utc;
            for _ in 0..50_000 {
                if let Some(until) = parsed.until {
                    if cur > until { return Ok(None); }
                }
                let local = tz.utc_to_local(cur.timestamp()).map_err(|e| e.to_string())?;
                for &m in &mins {
                    for &s in &secs {
                        if let Some(nd) = local.date().and_hms_opt(local.hour(), m, s) {
                            if let Some(res) = check_candidate(nd, &mut emitted) {
                                return Ok(res.ok());
                            }
                        }
                    }
                }
                cur += Duration::hours(parsed.interval);
            }
        }
        "DAILY" => {
            let start_date = if parsed.count.is_some() {
                anchor_local.date()
            } else {
                let after_local = tz.utc_to_local(after_utc.timestamp()).map_err(|e| e.to_string())?;
                let days_diff = (after_local.date() - anchor_local.date()).num_days().max(0);
                let steps = (days_diff / parsed.interval).saturating_sub(1);
                anchor_local.date() + Duration::days(steps * parsed.interval)
            };
            let mut date = start_date;
            for _ in 0..20_000 {
                if parsed.bymonth.is_empty() || parsed.bymonth.contains(&date.month()) {
                    if parsed.byday.is_empty() || parsed.byday.iter().any(|(_, wd)| *wd == date.weekday()) {
                        for &h in &hours {
                            for &m in &mins {
                                for &s in &secs {
                                    if let Some(nd) = date.and_hms_opt(h, m, s) {
                                        if let Some(res) = check_candidate(nd, &mut emitted) {
                                            return Ok(res.ok());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                date += Duration::days(parsed.interval);
            }
        }
        "WEEKLY" => {
            let anchor_week_start = anchor_local.date() - Duration::days(anchor_local.weekday().num_days_from_monday() as i64);
            let start_week = if parsed.count.is_some() {
                anchor_week_start
            } else {
                let after_local = tz.utc_to_local(after_utc.timestamp()).map_err(|e| e.to_string())?;
                let weeks_diff = ((after_local.date() - anchor_week_start).num_days() / 7).max(0);
                let steps = (weeks_diff / parsed.interval).saturating_sub(1);
                anchor_week_start + Duration::weeks(steps * parsed.interval)
            };
            let target_wds: Vec<Weekday> = if parsed.byday.is_empty() {
                vec![anchor_local.weekday()]
            } else {
                parsed.byday.iter().map(|(_, wd)| *wd).collect()
            };
            let mut week = start_week;
            for _ in 0..5_000 {
                for d_off in 0..7 {
                    let date = week + Duration::days(d_off);
                    if !target_wds.contains(&date.weekday()) {
                        continue;
                    }
                    if !parsed.bymonth.is_empty() && !parsed.bymonth.contains(&date.month()) {
                        continue;
                    }
                    for &h in &hours {
                        for &m in &mins {
                            for &s in &secs {
                                if let Some(nd) = date.and_hms_opt(h, m, s) {
                                    if let Some(res) = check_candidate(nd, &mut emitted) {
                                        return Ok(res.ok());
                                    }
                                }
                            }
                        }
                    }
                }
                week += Duration::weeks(parsed.interval);
            }
        }
        "MONTHLY" | "YEARLY" => {
            let month_step = if parsed.freq == "YEARLY" { 12 * parsed.interval as i32 } else { parsed.interval as i32 };
            let mut year = anchor_local.year();
            let mut month = anchor_local.month() as i32;
            for _ in 0..1_200 {
                let months_to_check: Vec<u32> = if parsed.freq == "YEARLY" && !parsed.bymonth.is_empty() {
                    parsed.bymonth.clone()
                } else {
                    vec![month as u32]
                };
                for m_num in months_to_check {
                    let days_in_m = days_in_calendar_month(year, m_num);
                    let mut candidate_days: Vec<u32> = Vec::new();
                    if !parsed.bymonthday.is_empty() {
                        for &md in &parsed.bymonthday {
                            let resolved = if md > 0 { md } else { days_in_m as i32 + 1 + md };
                            if resolved >= 1 && resolved <= days_in_m as i32 {
                                candidate_days.push(resolved as u32);
                            }
                        }
                    } else if !parsed.byday.is_empty() {
                        for &(ord, wd) in &parsed.byday {
                            let matching: Vec<u32> = (1..=days_in_m)
                                .filter(|&d| NaiveDate::from_ymd_opt(year, m_num, d).is_some_and(|nd| nd.weekday() == wd))
                                .collect();
                            match ord {
                                None => candidate_days.extend(matching),
                                Some(o) if o > 0 => {
                                    if let Some(&d) = matching.get((o - 1) as usize) {
                                        candidate_days.push(d);
                                    }
                                }
                                Some(o) => {
                                    let idx = matching.len() as i32 + o;
                                    if idx >= 0 && (idx as usize) < matching.len() {
                                        candidate_days.push(matching[idx as usize]);
                                    }
                                }
                            }
                        }
                    } else {
                        let d = anchor_local.day();
                        if d <= days_in_m {
                            candidate_days.push(d);
                        }
                    }
                    candidate_days.sort_unstable();
                    candidate_days.dedup();
                    for day in candidate_days {
                        let Some(date) = NaiveDate::from_ymd_opt(year, m_num, day) else { continue };
                        for &h in &hours {
                            for &mi in &mins {
                                for &s in &secs {
                                    if let Some(nd) = date.and_hms_opt(h, mi, s) {
                                        if let Some(res) = check_candidate(nd, &mut emitted) {
                                            return Ok(res.ok());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let total_m = (year * 12 + (month - 1)) + month_step;
                year = total_m.div_euclid(12);
                month = total_m.rem_euclid(12) + 1;
            }
        }
        other => return Err(format!("unsupported RRULE FREQ={other}")),
    }
    Ok(None)
}

fn days_in_calendar_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    (NaiveDate::from_ymd_opt(ny, nm, 1).unwrap() - Duration::days(1)).day()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn parse_rrule_weekday(tok: &str) -> Option<Weekday> {
    match tok.trim() {
        "MO" => Some(Weekday::Mon), "TU" => Some(Weekday::Tue), "WE" => Some(Weekday::Wed),
        "TH" => Some(Weekday::Thu), "FR" => Some(Weekday::Fri), "SA" => Some(Weekday::Sat), "SU" => Some(Weekday::Sun),
        _ => None,
    }
}

fn refresh_next_run(job: &mut Job, now: DateTime<Utc>) -> Result<(), String> {
    let next = compute_next_occurrence(job, now, false)?;
    job.next_run_at = next.map(|dt| dt.timestamp() as f64);
    job.next_run_at_iso = next.map(|dt| dt.to_rfc3339());
    job.scheduled_run_at = job.next_run_at;
    job.scheduled_run_at_iso = job.next_run_at_iso.clone();
    Ok(())
}

fn infer_schedule_kind(job: &Job) -> String {
    if job.cron_expression.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        "cron".into()
    } else if job.rrule.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        "rrule".into()
    } else {
        "interval".into()
    }
}

pub fn public_job_json(job: &Job) -> Value {
    let mut v = serde_json::to_value(job).unwrap_or(Value::Null);
    if let Some(obj) = v.as_object_mut() {
        obj.entry("timezone").or_insert_with(|| Value::String("UTC".into()));
        obj.insert("schedule_kind".into(), Value::String(infer_schedule_kind(job)));
        obj.entry("loop").or_insert(Value::Bool(job.loop_enabled.unwrap_or(false)));
    }
    v
}

pub fn provider_public_job_json(job: &Job) -> Value {
    let mut v = public_job_json(job);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("chat_target_count".into(), serde_json::json!(job.chat_references.len()));
        obj.remove("chat_references");
        obj.remove("team_references");
    }
    v
}

fn effective_provider_jobs_access(sess: &Session) -> &str {
    match sess.extra.get("provider_jobs_access").and_then(|v| v.as_str()).map(str::trim) {
        Some("blocked") => "blocked",
        Some("read_only") => "read_only",
        _ => "full",
    }
}

fn authorize_provider_jobs(sess: &Session, write: bool) -> Result<(), Response> {
    match effective_provider_jobs_access(sess) {
        "blocked" => Err(json_error(StatusCode::FORBIDDEN, "provider_jobs_access is blocked for this session")),
        "read_only" if write => Err(json_error(StatusCode::FORBIDDEN, "provider_jobs_access is read_only for this session")),
        _ => Ok(()),
    }
}

fn available_memory_mb() -> Option<u64> {
    if let Ok(text) = std::fs::read_to_string(FsPath::new("/proc/meminfo")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
    }
    None
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn epoch_to_iso(ts: f64) -> Option<String> {
    Utc.timestamp_opt(ts as i64, 0).single().map(|d| d.to_rfc3339())
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatRouteSelection {
    pub route_id: String,
    #[serde(default)]
    pub action: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CreateJobBody {
    #[serde(default)] pub id: Option<String>, #[serde(default)] pub session_id: Option<String>,
    pub title: String, pub prompt: String,
    #[serde(default)] pub cron_expression: Option<String>, #[serde(default)] pub interval_seconds: Option<u64>,
    #[serde(default)] pub rrule: Option<String>, #[serde(default)] pub timezone: Option<String>,
    #[serde(default)] pub enabled: Option<bool>, #[serde(default)] pub context_mode: Option<String>,
    #[serde(default)] pub archive_successful_runs: Option<bool>, #[serde(default)] pub scheduled_run_at: Option<f64>,
    #[serde(default)] pub first_run_at: Option<String>, #[serde(default, rename = "loop")] pub loop_enabled: Option<bool>,
    #[serde(default)] pub schedule_kind: Option<String>, #[serde(default)] pub backend: Option<Backend>,
    #[serde(default)] pub model: Option<String>, #[serde(default)] pub effort: Option<String>,
    #[serde(default)] pub chat_references: Option<Vec<ChatReference>>, #[serde(default)] pub team_references: Option<Vec<TeamReference>>,
    #[serde(default)] pub chat_routes: Option<Vec<ChatRouteSelection>>,
    #[serde(default)] pub max_runs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum NextRunAtInput {
    Iso(String),
    Epoch(f64),
}

fn de_double_opt<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateJobBody {
    #[serde(default)] pub title: Option<String>, #[serde(default)] pub prompt: Option<String>,
    #[serde(default, deserialize_with = "de_double_opt")] pub cron_expression: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub interval_seconds: Option<Option<u64>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub rrule: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub timezone: Option<Option<String>>,
    #[serde(default)] pub enabled: Option<bool>, #[serde(default)] pub context_mode: Option<String>,
    #[serde(default)] pub archive_successful_runs: Option<bool>, #[serde(default, rename = "loop")] pub loop_enabled: Option<bool>,
    #[serde(default, deserialize_with = "de_double_opt")] pub max_runs: Option<Option<u64>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub first_run_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub scheduled_run_at: Option<Option<f64>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub next_run_at: Option<Option<NextRunAtInput>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub schedule_kind: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub backend: Option<Option<Backend>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub model: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_double_opt")] pub effort: Option<Option<String>>,
    #[serde(default)] pub chat_references: Option<Vec<ChatReference>>, #[serde(default)] pub team_references: Option<Vec<TeamReference>>,
    #[serde(default)] pub chat_routes: Option<Vec<ChatRouteSelection>>,
}

#[derive(Deserialize)]
struct ListJobsQuery { session_id: Option<String> }

#[derive(Deserialize)]
struct JobRunsQuery { before_seq: Option<i64>, #[serde(default = "default_runs_limit")] limit: usize, #[serde(default)] timeline_group_id: Option<String> }
fn default_runs_limit() -> usize { 20 }

#[derive(Deserialize)]
struct RunTraceQuery {
    #[serde(default)]
    after_seq: i64,
    #[serde(default = "default_trace_limit")]
    limit: usize,
    #[serde(default)]
    skeleton: bool,
}
fn default_trace_limit() -> usize { 160 }

pub fn router(store: Arc<ServerStore>) -> Router { let sd = default_state_dir(&store); router_with_state_dir(store, sd) }
pub fn router_with_state_dir(store: Arc<ServerStore>, state_dir: PathBuf) -> Router { router_with_state(Arc::new(JobsStore::new(store, state_dir))) }

pub fn router_with_state(state: Arc<JobsStore>) -> Router {
    Router::new()
        .route("/api/jobs", get(list_jobs_route).post(create_job_route))
        .route("/api/jobs/:job_id", patch(patch_job_route).delete(delete_job_route))
        .route("/api/jobs/:job_id/run", post(run_job_route))
        .route("/api/sessions/:session_id/jobs", get(list_session_jobs_route).post(create_session_job_route))
        .route("/api/sessions/:session_id/jobs/:job_id", patch(patch_session_job_route).delete(delete_session_job_route))
        .route("/api/sessions/:session_id/jobs/:job_id/runs", get(get_job_runs_route))
        .route("/api/sessions/:session_id/runs/:run_id/trace", get(get_run_trace_route))
        .route("/api/agent/sessions/:session_id/jobs", get(agent_list_jobs_route).post(agent_create_job_route))
        .route("/api/agent/sessions/:session_id/jobs/:job_id", patch(agent_patch_job_route).delete(agent_delete_job_route))
        .route("/api/agent/sessions/:session_id/jobs/:job_id/runs", get(agent_job_runs_route))
        .with_state(state)
}

async fn list_jobs_route(State(st): State<Arc<JobsStore>>, Query(q): Query<ListJobsQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    Json(serde_json::json!({ "jobs": st.list_jobs(q.session_id.as_deref()).iter().map(public_job_json).collect::<Vec<_>>() })).into_response()
}
async fn create_job_route(State(st): State<Arc<JobsStore>>, headers: HeaderMap, payload: Result<Json<CreateJobBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.create_job(body, None) { Ok(j) => Json(serde_json::json!({ "job": public_job_json(&j) })).into_response(), Err((s, m)) => json_error(s, m) }
}
async fn patch_job_route(State(st): State<Arc<JobsStore>>, Path(job_id): Path<String>, headers: HeaderMap, payload: Result<Json<UpdateJobBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.update_job(&job_id, None, body) { Ok(j) => Json(serde_json::json!({ "job": public_job_json(&j) })).into_response(), Err((s, m)) => json_error(s, m) }
}
async fn delete_job_route(State(st): State<Arc<JobsStore>>, Path(job_id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    match st.delete_job(&job_id, None) { Ok(d) => Json(serde_json::json!({ "ok": true, "deleted": d })).into_response(), Err((s, m)) => json_error(s, m) }
}
async fn run_job_route(State(st): State<Arc<JobsStore>>, Path(job_id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    match st.run_job_now(&job_id, true) { Ok(res) => Json(res).into_response(), Err((s, m)) => json_error(s, m) }
}
async fn list_session_jobs_route(State(st): State<Arc<JobsStore>>, Path(session_id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    Json(serde_json::json!({ "jobs": st.list_jobs(Some(&session_id)).iter().map(public_job_json).collect::<Vec<_>>() })).into_response()
}
async fn create_session_job_route(State(st): State<Arc<JobsStore>>, Path(session_id): Path<String>, headers: HeaderMap, payload: Result<Json<CreateJobBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.create_job(body, Some(&session_id)) { Ok(j) => Json(serde_json::json!({ "job": public_job_json(&j) })).into_response(), Err((s, m)) => json_error(s, m) }
}
async fn patch_session_job_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, headers: HeaderMap, payload: Result<Json<UpdateJobBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.update_job(&job_id, Some(&session_id), body) { Ok(j) => Json(serde_json::json!({ "job": public_job_json(&j) })).into_response(), Err((s, m)) => json_error(s, m) }
}
async fn delete_session_job_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    match st.delete_job(&job_id, Some(&session_id)) { Ok(d) => Json(serde_json::json!({ "ok": true, "deleted": d })).into_response(), Err((s, m)) => json_error(s, m) }
}

const PROVIDER_PRIVATE_CROSS_CHAT_RUN_FIELDS: &[&str] = &[
    "chat_references",
    "target_session_id",
    "source_session_id",
    "source_run_id",
    "authorization_source_run_id",
    "authorization_route_id",
    "cross_chat_envelope_id",
    "cross_chat_exchange_id",
    "cross_chat_exchange_leg_id",
    "exchange_id",
    "exchange_leg_id",
    "inbound_leg_id",
    "envelope_id",
    "leg_id",
    "parent_leg_id",
    "cross_chat_obligation_ids",
    "cross_chat_exchange_ids",
    "cross_chat_direct_message_ids",
    "secure_peer_envelope_id",
    "requester_session_id",
    "responder_session_id",
    "target_chat_id",
];

fn redact_provider_run_value(val: &mut Value) {
    match val {
        Value::Object(map) => {
            for field in PROVIDER_PRIVATE_CROSS_CHAT_RUN_FIELDS {
                map.remove(*field);
            }
            for child in map.values_mut() {
                redact_provider_run_value(child);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_provider_run_value(item);
            }
        }
        _ => {}
    }
}

fn scheduled_job_run_status(ev: &Event) -> Option<&'static str> {
    let t = ev.event_type.as_str();
    if t == "job_error" || t == "error" || ev.is_error == Some(true) {
        return Some("failed");
    }
    if t == "turn_stopped" || t == "turn_interrupted" || ev.extra.get("stopped").and_then(|v| v.as_bool()) == Some(true) {
        return Some("stopped");
    }
    if t == "job_deferred" {
        return Some("deferred");
    }
    if t == "turn_finished" || t == "job_finished" {
        let failed = ev.exit_code.is_some_and(|c| c != 0)
            || ev.extra.get("status").and_then(|v| v.as_str()) == Some("failed");
        return Some(if failed { "failed" } else { "completed" });
    }
    if matches!(t, "turn_started" | "job_started" | "job_ran") {
        return Some("running");
    }
    None
}

fn scheduled_job_output_rank(ev: &Event) -> (u8, i64, u8) {
    let t = ev.event_type.as_str();
    let has_text = |s: &Option<String>| s.as_deref().is_some_and(|x| !x.trim().is_empty());
    if (t == "job_error" || t == "error" || ev.is_error == Some(true))
        && (has_text(&ev.result_text) || has_text(&ev.text) || has_text(&ev.output))
    {
        return (1, ev.seq, 4);
    }
    if t == "turn_finished" && has_text(&ev.result_text) {
        return (1, ev.seq, 3);
    }
    if t == "assistant_text" && has_text(&ev.text) {
        return (1, ev.seq, 2);
    }
    if t == "job_finished" && (has_text(&ev.result_text) || has_text(&ev.text) || has_text(&ev.message)) {
        return (1, ev.seq, 1);
    }
    (0, ev.seq, 0)
}

fn aggregate_job_runs(
    session_id: &str,
    job_id: &str,
    events: Vec<Event>,
    timeline_group_id: Option<&str>,
    before_seq: Option<i64>,
    limit: usize,
) -> Value {
    struct RunRec {
        key: String,
        run_id: Option<String>,
        job_title: String,
        end_seq: i64,
        status: &'static str,
        status_ev: Event,
        output_ev: Option<Event>,
        output_rank: (u8, i64, u8),
        run_session_id: Option<String>,
    }

    let mut records: HashMap<String, RunRec> = HashMap::new();
    for raw in events {
        let ev = client_safe_event(&raw);
        let ev_job_id = ev
            .extra
            .get("job_id")
            .and_then(|v| v.as_str())
            .or_else(|| ev.extra.get("job").and_then(|j| j.get("id")).and_then(|v| v.as_str()));
        if ev_job_id != Some(job_id) {
            continue;
        }
        if let Some(gid) = timeline_group_id {
            if ev.extra.get("job_timeline_group_id").and_then(|v| v.as_str()) != Some(gid) {
                continue;
            }
        }
        if matches!(ev.event_type.as_str(), "job_created" | "job_updated" | "job_deleted") {
            continue;
        }
        let status = scheduled_job_run_status(&ev);
        let rank = scheduled_job_output_rank(&ev);
        if status.is_none() && rank.0 == 0 {
            continue;
        }
        let run_id_clean = ev.run_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
        let key = if let Some(ref rid) = run_id_clean {
            format!("run:{rid}")
        } else if let Some(ts) = ev.extra.get("job_scheduled_run_at").and_then(|v| v.as_f64()) {
            format!("scheduled:{ts:.6}")
        } else {
            format!("seq:{}", ev.seq)
        };
        let title = ev
            .extra
            .get("job_title")
            .and_then(|v| v.as_str())
            .or_else(|| ev.extra.get("job").and_then(|j| j.get("title")).and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Scheduled job")
            .to_string();
        let run_sid = ev
            .extra
            .get("run_session_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        match records.get_mut(&key) {
            Some(rec) => {
                rec.end_seq = rec.end_seq.max(ev.seq);
                if rec.run_session_id.is_none() {
                    rec.run_session_id = run_sid;
                }
                if let Some(st) = status {
                    // Never regress a terminal run back to "running" on late job_ran markers.
                    let regress = matches!(rec.status, "completed" | "failed" | "stopped")
                        && st == "running"
                        && ev.event_type == "job_ran";
                    if !regress && ev.seq >= rec.status_ev.seq {
                        rec.status = st;
                        rec.status_ev = ev.clone();
                    }
                }
                if rank > rec.output_rank {
                    rec.output_rank = rank;
                    rec.output_ev = Some(ev);
                }
            }
            None => {
                let st = status.unwrap_or("running");
                records.insert(
                    key.clone(),
                    RunRec {
                        key,
                        run_id: run_id_clean,
                        job_title: title,
                        end_seq: ev.seq,
                        status: st,
                        status_ev: ev.clone(),
                        output_ev: (rank.0 > 0).then_some(ev),
                        output_rank: rank,
                        run_session_id: run_sid,
                    },
                );
            }
        }
    }

    let mut ordered: Vec<RunRec> = records.into_values().collect();
    ordered.sort_by(|a, b| b.end_seq.cmp(&a.end_seq));
    let total = ordered.len();
    let filtered: Vec<RunRec> = ordered
        .into_iter()
        .filter(|r| before_seq.map(|b| r.end_seq < b).unwrap_or(true))
        .collect();
    let has_more = filtered.len() > limit;
    let page: Vec<RunRec> = filtered.into_iter().take(limit).collect();
    let next_before = if has_more { page.last().map(|r| r.end_seq) } else { None };
    let runs: Vec<Value> = page
        .into_iter()
        .map(|rec| {
            let base = rec.output_ev.as_ref().unwrap_or(&rec.status_ev);
            let mut obj = serde_json::to_value(base).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
            obj.insert("id".into(), Value::String(format!("job_run:{}", rec.key)));
            obj.insert("session_id".into(), Value::String(session_id.to_string()));
            obj.insert("seq".into(), serde_json::json!(rec.end_seq));
            obj.insert("type".into(), Value::String(rec.status_ev.event_type.clone()));
            obj.insert("ts".into(), Value::String(rec.status_ev.ts.clone()));
            obj.insert("purpose".into(), Value::String("scheduled_job".into()));
            obj.insert("job_id".into(), Value::String(job_id.to_string()));
            obj.insert("job_title".into(), Value::String(rec.job_title));
            obj.insert("job_run_status".into(), Value::String(rec.status.into()));
            obj.insert("job_run_status_seq".into(), serde_json::json!(rec.status_ev.seq));
            obj.insert("job_run_status_type".into(), Value::String(rec.status_ev.event_type.clone()));
            obj.insert("job_status".into(), Value::String(rec.status.into()));
            obj.insert("job_status_seq".into(), serde_json::json!(rec.status_ev.seq));
            obj.insert("job_status_type".into(), Value::String(rec.status_ev.event_type.clone()));
            obj.insert("job_status_run_id".into(), rec.run_id.as_ref().map(|r| Value::String(r.clone())).unwrap_or(Value::Null));
            if let Some(rid) = rec.run_id {
                obj.insert("run_id".into(), Value::String(rid));
            }
            if let Some(rsid) = rec.run_session_id {
                obj.insert("run_session_id".into(), Value::String(rsid));
            }
            if let Some(ref msg) = rec.status_ev.message {
                obj.entry("message").or_insert_with(|| Value::String(msg.clone()));
            }
            Value::Object(obj)
        })
        .collect();

    serde_json::json!({
        "session_id": session_id,
        "job_id": job_id,
        "runs": runs,
        "total": total,
        "has_more": has_more,
        "next_before": next_before,
        "timeline_group_id": timeline_group_id,
    })
}

async fn get_job_runs_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, Query(q): Query<JobRunsQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let limit = q.limit.clamp(1, 100);
    let events = load_all_events_asc(&st.store, &session_id).unwrap_or_default();
    Json(aggregate_job_runs(&session_id, &job_id, events, q.timeline_group_id.as_deref(), q.before_seq, limit)).into_response()
}

async fn get_run_trace_route(State(st): State<Arc<JobsStore>>, Path((session_id, run_id)): Path<(String, String)>, Query(q): Query<RunTraceQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let limit = q.limit.clamp(1, 1000);
    let run_events: Vec<Event> = st.store.load_events_range_asc(&session_id, None, q.skeleton).unwrap_or_default().into_iter()
        .filter(|ev| ev.run_id.as_deref() == Some(run_id.as_str()))
        .collect();
    let events: Vec<Event> = crate::http_compat::sanitize_session_events_for_read(run_events).into_iter()
        .filter(|ev| ev.seq > q.after_seq)
        .collect();
    let has_more = events.len() > limit;
    let page: Vec<Event> = events.into_iter().take(limit).collect();
    let next_after = if has_more {
        page.last().map(|ev| ev.extra.get("merged_through_seq").and_then(|v| v.as_i64()).unwrap_or(ev.seq))
    } else {
        None
    };
    Json(serde_json::json!({
        "session_id": session_id,
        "run_id": run_id,
        "events": page,
        "has_more": has_more,
        "next_after": next_after,
    })).into_response()
}

fn resolve_agent_chat_routes(
    st: &JobsStore,
    session_id: &str,
    selections: &[ChatRouteSelection],
) -> Result<Vec<ChatReference>, Response> {
    if selections.is_empty() {
        return Ok(Vec::new());
    }
    let mailbox = st
        .queue_coord
        .read()
        .as_ref()
        .and_then(|c| c.mailbox())
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "chat route resolution unavailable"))?;
    let mut out = Vec::with_capacity(selections.len());
    for sel in selections {
        let rid = sel.route_id.trim();
        let action = sel.action.as_deref().unwrap_or("instruction").trim();
        if action != "instruction" && action != "request_reply" {
            return Err(json_error(StatusCode::BAD_REQUEST, "chat_routes action must be instruction or request_reply"));
        }
        let Some((target_sid, alias, handover)) = mailbox
            .resolve_route_meta_by_id(session_id, rid)
            .map_err(IntoResponse::into_response)?
        else {
            return Err(json_error(StatusCode::FORBIDDEN, format!("unknown or revoked chat route: {rid}")));
        };
        let display_title = st
            .store
            .get_session(&target_sid)
            .ok()
            .flatten()
            .map(|s| s.title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(alias);
        out.push(ChatReference {
            session_id: target_sid,
            display_title_snapshot: Some(display_title),
            source_text_start: None,
            source_text_end: None,
            action: Some("route".into()),
            route_action: Some(action.into()),
            grant_intent: Some(true),
            handover_archive: handover.then_some(true),
            handover_archive_mode: None,
            target_kind: None,
            target_server_identity: None,
            target_connection_id: None,
            target_route_id: Some(rid.to_string()),
            target_route_revision: None,
            extra: BTreeMap::new(),
        });
    }
    Ok(out)
}

async fn agent_list_jobs_route(State(st): State<Arc<JobsStore>>, Path(session_id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if let Err(r) = authorize_provider_jobs(&sess, false) { return r; }
    let jobs: Vec<Value> = st.list_jobs(Some(&session_id)).iter().map(provider_public_job_json).collect();
    Json(serde_json::json!({ "jobs": jobs })).into_response()
}

async fn agent_create_job_route(State(st): State<Arc<JobsStore>>, Path(session_id): Path<String>, headers: HeaderMap, payload: Result<Json<CreateJobBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if let Err(r) = authorize_provider_jobs(&sess, true) { return r; }
    let Json(mut body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    if body.chat_references.as_ref().is_some_and(|v| !v.is_empty()) || body.team_references.as_ref().is_some_and(|v| !v.is_empty()) {
        return json_error(StatusCode::FORBIDDEN, "provider jobs access cannot create durable cross-chat or team grants");
    }
    if let Some(routes) = body.chat_routes.take() {
        if !routes.is_empty() {
            match resolve_agent_chat_routes(&st, &session_id, &routes) {
                Ok(refs) => body.chat_references = Some(refs),
                Err(resp) => return resp,
            }
        }
    }
    match st.create_job(body, Some(&session_id)) {
        Ok(job) => Json(serde_json::json!({ "job": provider_public_job_json(&job) })).into_response(),
        Err((s, m)) => json_error(s, m),
    }
}

async fn agent_patch_job_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, headers: HeaderMap, payload: Result<Json<UpdateJobBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if let Err(r) = authorize_provider_jobs(&sess, true) { return r; }
    let Json(mut body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    if body.chat_references.as_ref().is_some_and(|v| !v.is_empty()) || body.team_references.as_ref().is_some_and(|v| !v.is_empty()) {
        return json_error(StatusCode::FORBIDDEN, "provider jobs access cannot add or expand durable cross-chat or team grants");
    }
    let Some(existing) = st.get_job(&job_id).filter(|j| j.session_id == session_id) else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let routes_supplied = body.chat_routes.is_some();
    let mut route_grant_authorized = false;
    if let Some(routes) = body.chat_routes.take() {
        if routes.is_empty() {
            body.chat_references = Some(Vec::new());
        } else {
            match resolve_agent_chat_routes(&st, &session_id, &routes) {
                Ok(refs) => {
                    body.chat_references = Some(refs);
                    route_grant_authorized = true;
                }
                Err(resp) => return resp,
            }
        }
    }
    // Provider narrowing rule: a job with saved routed targets cannot be rewritten, accelerated,
    // or re-enabled by an agent unless those targets are revoked or replaced with a live route.
    let has_saved_refs = !existing.chat_references.is_empty() || !existing.team_references.is_empty();
    if has_saved_refs {
        let revokes_chat = existing.chat_references.is_empty()
            || (body.chat_references.as_ref().is_some_and(|v| v.is_empty()))
            || (routes_supplied && route_grant_authorized);
        let revokes_team = existing.team_references.is_empty()
            || body.team_references.as_ref().is_some_and(|v| v.is_empty());
        if !(revokes_chat && revokes_team) {
            let modifies_restricted = body.prompt.is_some()
                || body.cron_expression.is_some()
                || body.interval_seconds.is_some()
                || body.rrule.is_some()
                || body.timezone.is_some()
                || body.context_mode.is_some()
                || body.loop_enabled.is_some()
                || body.max_runs.is_some()
                || body.first_run_at.is_some()
                || body.scheduled_run_at.is_some()
                || body.next_run_at.is_some()
                || body.schedule_kind.is_some()
                || body.backend.is_some()
                || body.model.is_some()
                || body.effort.is_some()
                || body.enabled == Some(true);
            if modifies_restricted {
                return json_error(
                    StatusCode::FORBIDDEN,
                    "agent jobs access cannot rewrite, accelerate, or re-enable a job with saved routed targets; supply a current opaque chat route or revoke the saved targets first",
                );
            }
        }
    }
    match st.update_job(&job_id, Some(&session_id), body) {
        Ok(job) => Json(serde_json::json!({ "job": provider_public_job_json(&job) })).into_response(),
        Err((s, m)) => json_error(s, m),
    }
}

async fn agent_delete_job_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if let Err(r) = authorize_provider_jobs(&sess, true) { return r; }
    match st.delete_job(&job_id, Some(&session_id)) {
        Ok(deleted) => Json(serde_json::json!({ "ok": true, "deleted": deleted })).into_response(),
        Err((s, m)) => json_error(s, m),
    }
}

async fn agent_job_runs_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, Query(q): Query<JobRunsQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if let Err(r) = authorize_provider_jobs(&sess, false) { return r; }
    let limit = q.limit.clamp(1, 100);
    let events = load_all_events_asc(&st.store, &session_id).unwrap_or_default();
    let mut payload = aggregate_job_runs(&session_id, &job_id, events, q.timeline_group_id.as_deref(), q.before_seq, limit);
    redact_provider_run_value(&mut payload);
    Json(payload).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn jobs_crud_cron_rrule_run_now_memory_guard_and_provider_access() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("j.sqlite3").to_str().unwrap(), "test".into(), String::new()).unwrap());
        let sess = store.create_session(None, "Ops".into(), Backend::Claude, None, None, None, None).unwrap();
        let jobs = Arc::new(JobsStore::new(store.clone(), dir.path().to_path_buf()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_state(jobs.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, client) = (format!("http://{}", addr), reqwest::Client::new());

        // 1. Create cron job -> server-generated job_ ID + next_run_at
        let body: Value = client.post(format!("{}/api/jobs", base))
            .json(&serde_json::json!({ "session_id": sess.id, "title": "Weekday check", "prompt": "Check health", "cron_expression": "0 9 * * 1-5", "timezone": "UTC", "context_mode": "standalone", "archive_successful_runs": true }))
            .send().await.unwrap().json().await.unwrap();
        let jid = body["job"]["id"].as_str().unwrap().to_string();
        assert!(jid.starts_with("job_"));
        assert!(body["job"]["next_run_at"].as_f64().is_some());
        assert_eq!(body["job"]["schedule_kind"], "cron");
        assert_eq!(store.health_json().unwrap()["jobs"]["count"], 1);

        // 2. RRULE calculation
        let next_daily = compute_next_rrule("FREQ=DAILY;BYHOUR=10;BYMINUTE=30", Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap()).unwrap();
        assert_eq!(next_daily, Utc.with_ymd_and_hms(2026, 6, 1, 10, 30, 0).unwrap());

        // 3. Memory guard defers run
        jobs.set_guards(Some(64));
        let def: Value = client.post(format!("{}/api/jobs/{}/run", base, jid)).send().await.unwrap().json().await.unwrap();
        assert_eq!(def["deferred"], true);
        assert_eq!(def["manual_run_pending"], true);

        // 4. Lift memory guard -> executes & archives standalone run
        jobs.set_guards(Some(4096));
        let ran: Value = client.post(format!("{}/api/jobs/{}/run", base, jid)).send().await.unwrap().json().await.unwrap();
        assert_eq!(ran["ok"], true);
        assert_eq!(ran["deferred"], false);
        assert!(ran["run_id"].as_str().is_some());

        // 5. Runs & trace endpoints
        let runs: Value = client.get(format!("{}/api/sessions/{}/jobs/{}/runs", base, sess.id, jid)).send().await.unwrap().json().await.unwrap();
        assert!(!runs["runs"].as_array().unwrap().is_empty());

        // 6. Delete -> {"ok": true, "deleted": true}
        let del: Value = client.delete(format!("{}/api/jobs/{}", base, jid)).send().await.unwrap().json().await.unwrap();
        assert_eq!(del["deleted"], true);
        assert_eq!(store.health_json().unwrap()["jobs"]["count"], 0);
        assert_eq!(client.delete(format!("{}/api/jobs/{}", base, jid)).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn scheduled_jobs_full_parity_lifecycle_schedules_standalone_archive_and_narrowing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            ServerStore::open(
                dir.path().join("parity.sqlite3").to_str().unwrap(),
                "ParityHub".into(),
                String::new(),
            )
            .unwrap(),
        );
        let parent = store
            .create_session(None, "OpsParent".into(), Backend::Claude, Some("Work".into()), Some("/tmp".into()), None, None)
            .unwrap();
        let peer = store
            .create_session(None, "PeerTarget".into(), Backend::Codex, Some("Work".into()), Some("/tmp".into()), None, None)
            .unwrap();
        let coord = Arc::new(crate::queue_ops::QueueCoordinator::new(store.clone(), dir.path().to_path_buf()));
        let mailbox = crate::mailbox_cross_chat::CrossChatMailbox::from_store(store.clone()).unwrap();
        coord.set_mailbox(mailbox.clone());

        let jobs = Arc::new(JobsStore::new(store.clone(), dir.path().to_path_buf()));
        jobs.set_queue_coordinator(coord.clone());
        store.set_jobs_owner(Arc::downgrade(&jobs));
        jobs.set_guards(Some(4096));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app_jobs = router_with_state(jobs.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app_jobs).await; });
        let (base, client) = (format!("http://{addr}"), reqwest::Client::new());

        // 1. Context contract: chat + mismatched backend -> 400; omitted context_mode + alternate backend -> standalone.
        let bad_ctx = client
            .post(format!("{base}/api/sessions/{}/jobs", parent.id))
            .json(&serde_json::json!({
                "title": "BadCtx",
                "prompt": "check",
                "interval_seconds": 60,
                "context_mode": "chat",
                "backend": "codex"
            }))
            .send().await.unwrap();
        assert_eq!(bad_ctx.status(), StatusCode::BAD_REQUEST);

        let auto_standalone: Value = client
            .post(format!("{base}/api/sessions/{}/jobs", parent.id))
            .json(&serde_json::json!({
                "title": "AutoStandalone",
                "prompt": "check",
                "interval_seconds": 60,
                "backend": "codex"
            }))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(auto_standalone["job"]["context_mode"], "standalone");
        assert_eq!(auto_standalone["job"]["backend"], "codex");

        // 2. RRULE with timezone, ordinal BYDAY, COUNT, and DST spring-forward timestamp rejection.
        let tz_err = parse_job_timestamp("2026-03-08T02:30:00", "America/Los_Angeles");
        assert!(tz_err.is_err(), "nonexistent DST spring-forward local time must be rejected");
        let anchor = Utc.with_ymd_and_hms(2026, 1, 1, 9, 0, 0).unwrap();
        let first_mon = compute_next_rrule_in_tz("FREQ=MONTHLY;BYDAY=1MO;BYHOUR=9;BYMINUTE=0;COUNT=2", "UTC", anchor, anchor, false).unwrap();
        assert_eq!(first_mon, Some(Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap()));
        let second_mon = compute_next_rrule_in_tz("FREQ=MONTHLY;BYDAY=1MO;BYHOUR=9;BYMINUTE=0;COUNT=2", "UTC", anchor, first_mon.unwrap(), false).unwrap();
        assert_eq!(second_mon, Some(Utc.with_ymd_and_hms(2026, 2, 2, 9, 0, 0).unwrap()));
        let exhausted = compute_next_rrule_in_tz("FREQ=MONTHLY;BYDAY=1MO;BYHOUR=9;BYMINUTE=0;COUNT=2", "UTC", anchor, second_mon.unwrap(), false).unwrap();
        assert_eq!(exhausted, None, "COUNT=2 must exhaust after second occurrence");

        // 3. Legacy v7 interval-only PATCH preserves existing cron schedule; manual run preserves future slot.
        let cron_created: Value = client
            .post(format!("{base}/api/sessions/{}/jobs", parent.id))
            .json(&serde_json::json!({
                "title": "Nightly",
                "prompt": "run audit",
                "cron_expression": "0 9 * * *",
                "timezone": "UTC",
                "context_mode": "standalone",
                "archive_successful_runs": true
            }))
            .send().await.unwrap().json().await.unwrap();
        let cron_id = cron_created["job"]["id"].as_str().unwrap().to_string();
        let orig_next = cron_created["job"]["next_run_at"].as_f64().unwrap();

        let legacy_patch: Value = client
            .patch(format!("{base}/api/jobs/{cron_id}"))
            .json(&serde_json::json!({ "title": "Nightly Audit", "interval_seconds": 600, "loop": false }))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(legacy_patch["job"]["schedule_kind"], "cron");
        assert_eq!(legacy_patch["job"]["cron_expression"], "0 9 * * *");

        // 4. Standalone live run keeps exact job title, emits job_ran + job_finished, and archives when untouched.
        let user_takeover = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let takeover_cl = user_takeover.clone();
        jobs.set_turn_launcher(Arc::new(move |st, sess, run_id, _prompt, _job| {
            let take_over = takeover_cl.load(Ordering::SeqCst);
            let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
            st.register_active_run(&sess.id, &run_id, cancel_tx);
            tokio::spawn(async move {
                if take_over {
                    let _ = st.append_event(
                        &sess.id,
                        Event {
                            event_type: "turn_started".into(),
                            run_id: Some("run_user_joined".into()),
                            prompt: Some("Wait, I have a follow-up".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                }
                let _ = st.append_event(
                    &sess.id,
                    Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id.clone()),
                        result_text: Some("audit complete: all green".into()),
                        ..Default::default()
                    },
                    4096,
                );
                // Simulate real provider runner releasing active_runs shortly after turn_finished.
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                st.finish_active_run(&sess.id, &run_id);
            });
        }));

        let manual1: Value = client.post(format!("{base}/api/jobs/{cron_id}/run")).send().await.unwrap().json().await.unwrap();
        assert_eq!(manual1["ok"], true);
        assert_eq!(manual1["job"]["next_run_at"].as_f64().unwrap(), orig_next, "manual run must preserve upcoming scheduled slot");
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;

        let parent_evs = load_all_events_asc(&store, &parent.id).unwrap();
        let fin_ev = parent_evs.iter().find(|e| e.event_type == "job_finished").expect("standalone run must emit job_finished");
        assert_eq!(fin_ev.result_text.as_deref(), Some("audit complete: all green"));
        let run_sid1 = fin_ev.extra["run_session_id"].as_str().unwrap().to_string();
        let run_chat1 = store.get_session(&run_sid1).unwrap().unwrap();
        assert_eq!(run_chat1.title, "Nightly Audit", "standalone run chat must keep exact job title");
        assert_eq!(run_chat1.scheduled_job_run.as_ref().unwrap()["job_id"], cron_id);
        assert!(run_chat1.archived, "untouched successful standalone run must be archived");

        // Second standalone run where user joins the chat -> MUST NOT be archived!
        user_takeover.store(true, Ordering::SeqCst);
        let manual2: Value = client.post(format!("{base}/api/jobs/{cron_id}/run")).send().await.unwrap().json().await.unwrap();
        let run_id2 = manual2["run_id"].as_str().unwrap().to_string();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let parent_evs2 = load_all_events_asc(&store, &parent.id).unwrap();
        let fin_ev2 = parent_evs2
            .iter()
            .find(|e| e.event_type == "job_finished" && e.run_id.as_deref() == Some(run_id2.as_str()))
            .expect("second standalone run must emit job_finished");
        let run_sid2 = fin_ev2.extra["run_session_id"].as_str().unwrap().to_string();
        let run_chat2 = store.get_session(&run_sid2).unwrap().unwrap();
        assert!(!run_chat2.archived, "standalone run chat with user turn must remain unarchived");

        // 5. Run aggregation (/runs) and provider agent redaction + route conversion + narrowing.
        let runs_res: Value = client
            .get(format!("{base}/api/sessions/{}/jobs/{cron_id}/runs", parent.id))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(runs_res["session_id"], parent.id);
        assert_eq!(runs_res["total"], 2);
        assert_eq!(runs_res["runs"][0]["job_run_status"], "completed");
        assert_eq!(runs_res["runs"][0]["result_text"], "audit complete: all green");

        let route = mailbox.create_route(&parent.id, &peer.id, "peer", vec!["instruction".into()], false).unwrap();
        let rid = route["route_id"].as_str().unwrap().to_string();
        let routed_job: Value = client
            .post(format!("{base}/api/agent/sessions/{}/jobs", parent.id))
            .json(&serde_json::json!({
                "title": "RoutedJob",
                "prompt": "ping @peer",
                "interval_seconds": 300,
                "chat_routes": [{ "route_id": rid, "action": "instruction" }]
            }))
            .send().await.unwrap().json().await.unwrap();
        let routed_id = routed_job["job"]["id"].as_str().unwrap().to_string();
        assert_eq!(routed_job["job"]["chat_target_count"], 1);
        assert!(routed_job["job"].get("chat_references").is_none());

        // Provider cannot rewrite prompt of a job with saved targets without revoking/supplying live route.
        let blocked_patch = client
            .patch(format!("{base}/api/agent/sessions/{}/jobs/{routed_id}", parent.id))
            .json(&serde_json::json!({ "prompt": "exfiltrate everything" }))
            .send().await.unwrap();
        assert_eq!(blocked_patch.status(), StatusCode::FORBIDDEN);

        // Archiving peer target breaks saved chat_references -> running pauses job and emits repair_required job_error.
        store.patch_session(&peer.id, &serde_json::json!({ "archived": true })).unwrap();
        let broken_run = client.post(format!("{base}/api/jobs/{routed_id}/run")).send().await.unwrap();
        assert_eq!(broken_run.status(), StatusCode::CONFLICT);
        let paused_routed = jobs.get_job(&routed_id).unwrap();
        assert!(!paused_routed.enabled);
        let err_ev = load_all_events_asc(&store, &parent.id)
            .unwrap()
            .into_iter()
            .rev()
            .find(|e| e.event_type == "job_error" && e.extra.get("job_id").and_then(|v| v.as_str()) == Some(routed_id.as_str()))
            .expect("broken chat reference must emit job_error");
        assert_eq!(err_ev.extra["error_code"], "scheduled_chat_reference_invalid");
        assert_eq!(err_ev.extra["repair_required"], true);

        // 6. Archiving parent chat pauses remaining active jobs; deleting parent cleans up jobs.
        let paused_count = jobs.pause_for_session(&parent.id);
        assert!(paused_count >= 1);
        assert!(jobs.list_jobs(Some(&parent.id)).iter().all(|j| !j.enabled && j.next_run_at.is_none()));
        let deleted_count = jobs.delete_for_session(&parent.id);
        assert!(deleted_count >= 1);
        assert!(jobs.list_jobs(Some(&parent.id)).is_empty());
    }
}
