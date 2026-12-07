use crate::store::ServerStore;
use crate::surfaces_folders::{
    atomic_write_json, check_auth, default_state_dir, json_error, load_all_events_asc,
};
use agentsdock_core::features::parse_and_next_cron_in_tz;
use agentsdock_core::timeline::client_safe_event;
use agentsdock_proto::{Backend, ChatReference, Event, Job, Session, TeamReference};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc, Weekday};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;

pub const DEFAULT_JOB_MIN_AVAILABLE_MEM_MB: u64 = 512;
pub const DEFAULT_JOB_MAX_ACTIVE_RUNS: usize = 4;
pub const DEFAULT_JOB_BUSY_RETRY_SECONDS: i64 = 60;
pub const JOB_CHAT_BUSY_DETAIL: &str = "chat already has a running turn";
pub const JOB_STOPPED_BY_USER_DETAIL: &str = "chat was explicitly stopped by the user";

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
    active_runs: Arc<AtomicUsize>,
    min_available_mem_mb: u64,
    max_active_runs: usize,
    mem_override_mb: Mutex<Option<u64>>,
    queue_coord: RwLock<Option<Arc<crate::queue_ops::QueueCoordinator>>>,
    turn_launcher: RwLock<Option<JobTurnLauncher>>,
}

impl JobsStore {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        let mut map = HashMap::new();
        for j in store.list_jobs().unwrap_or_default() {
            if !j.id.is_empty() { map.insert(j.id.clone(), j); }
        }
        if let Ok(text) = std::fs::read_to_string(state_dir.join("jobs_state.json")) {
            if let Ok(p) = serde_json::from_str::<PersistedJobs>(&text) {
                map.clear();
                for j in p.jobs { map.insert(j.id.clone(), j); }
            }
        }
        store.set_jobs_count(map.len());
        let min_mem = std::env::var("JOB_MIN_AVAILABLE_MEM_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_JOB_MIN_AVAILABLE_MEM_MB);
        let max_runs = std::env::var("JOB_MAX_ACTIVE_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_JOB_MAX_ACTIVE_RUNS);
        Self {
            store, state_dir, jobs: Mutex::new(map), active_runs: Arc::new(AtomicUsize::new(0)),
            min_available_mem_mb: min_mem, max_active_runs: max_runs, mem_override_mb: Mutex::new(None),
            queue_coord: RwLock::new(None), turn_launcher: RwLock::new(None),
        }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Self { let sd = default_state_dir(&store); Self::new(store, sd) }
    pub fn set_guards(&self, min_mem_mb: Option<u64>) { *self.mem_override_mb.lock() = min_mem_mb; }
    pub fn set_queue_coordinator(&self, coord: Arc<crate::queue_ops::QueueCoordinator>) {
        *self.queue_coord.write() = Some(coord);
    }
    pub fn set_turn_launcher(&self, launcher: JobTurnLauncher) {
        *self.turn_launcher.write() = Some(launcher);
    }
    pub fn enable_live_execution(&self, coord: Arc<crate::queue_ops::QueueCoordinator>) {
        self.set_queue_coordinator(coord);
        self.set_turn_launcher(Arc::new(|store, sess, run_id, prompt, _job| {
            let _ = store.append_event(
                &sess.id,
                Event {
                    event_type: "turn_started".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(sess.backend),
                    prompt: Some(prompt.clone()),
                    ..Default::default()
                },
                4096,
            );
            crate::providers::spawn_provider_turn(store, sess, run_id, prompt);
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

    pub fn create_job(&self, req: CreateJobBody, forced_session_id: Option<&str>) -> Result<Job, (StatusCode, String)> {
        let session_id = forced_session_id.map(ToString::to_string).or(req.session_id)
            .filter(|s| !s.trim().is_empty()).ok_or((StatusCode::UNPROCESSABLE_ENTITY, "session_id is required".into()))?;
        let sess = self.store.get_session(&session_id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((StatusCode::NOT_FOUND, "session not found".into()))?;
        let title = req.title.trim().to_string();
        let prompt = req.prompt.trim().to_string();
        if title.is_empty() || prompt.is_empty() {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "title and prompt must not be empty".into()));
        }
        let context_mode = match req.context_mode.as_deref().unwrap_or("chat") {
            "chat" => "chat".to_string(),
            "standalone" => "standalone".to_string(),
            _ => return Err((StatusCode::UNPROCESSABLE_ENTITY, "context_mode must be 'chat' or 'standalone'".into())),
        };
        let id = req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
            .unwrap_or_else(|| format!("job_{}", &Uuid::new_v4().simple().to_string()[..16]));
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let mut job = Job {
            id: id.clone(), session_id: session_id.clone(), title, prompt,
            cron_expression: req.cron_expression.and_then(non_empty), interval_seconds: req.interval_seconds,
            timezone: Some(req.timezone.and_then(non_empty).unwrap_or_else(|| "UTC".into())),
            enabled: req.enabled.unwrap_or(true), context_mode,
            archive_successful_runs: req.archive_successful_runs.unwrap_or(false),
            next_run_at: None, next_run_at_iso: None, scheduled_run_at: req.scheduled_run_at,
            scheduled_run_at_iso: req.scheduled_run_at.and_then(epoch_to_iso),
            first_run_at: req.first_run_at.and_then(non_empty), last_run_at: None, last_run_started_at: None,
            loop_enabled: req.loop_enabled, manual_run_pending: false,
            schedule_kind: req.schedule_kind.and_then(non_empty), rrule: req.rrule.and_then(non_empty),
            backend: req.backend.or(Some(sess.backend)), model: req.model.and_then(non_empty),
            effort: req.effort.and_then(non_empty), chat_references: req.chat_references.unwrap_or_default(),
            team_references: req.team_references.unwrap_or_default(), run_count: 0, max_runs: req.max_runs,
            created_at: Some(now_iso.clone()), updated_at: Some(now_iso), extra: BTreeMap::new(),
        };
        job.schedule_kind = Some(infer_schedule_kind(&job));
        refresh_next_run(&mut job, now).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;

        let mut map = self.jobs.lock();
        map.insert(id, job.clone());
        self.persist_locked(&map);
        let _ = self.store.upsert_job(&job);
        Ok(job)
    }

    pub fn update_job(&self, job_id: &str, expected_session_id: Option<&str>, patch: UpdateJobBody) -> Result<Job, (StatusCode, String)> {
        let mut map = self.jobs.lock();
        let existing = map.get(job_id).cloned().ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
        if expected_session_id.is_some_and(|sid| existing.session_id != sid) { return Err((StatusCode::NOT_FOUND, "job not found".into())); }
        let mut job = existing;
        if let Some(t) = patch.title { let c = t.trim().to_string(); if c.is_empty() { return Err((StatusCode::UNPROCESSABLE_ENTITY, "title must not be empty".into())); } job.title = c; }
        if let Some(p) = patch.prompt { let c = p.trim().to_string(); if c.is_empty() { return Err((StatusCode::UNPROCESSABLE_ENTITY, "prompt must not be empty".into())); } job.prompt = c; }
        if let Some(v) = patch.cron_expression { job.cron_expression = v.and_then(non_empty); }
        if let Some(v) = patch.interval_seconds { job.interval_seconds = v; }
        if let Some(v) = patch.rrule { job.rrule = v.and_then(non_empty); }
        if let Some(v) = patch.timezone { job.timezone = Some(v.and_then(non_empty).unwrap_or_else(|| "UTC".into())); }
        if let Some(v) = patch.enabled { job.enabled = v; }
        if let Some(v) = patch.context_mode {
            if v != "chat" && v != "standalone" { return Err((StatusCode::UNPROCESSABLE_ENTITY, "context_mode must be 'chat' or 'standalone'".into())); }
            job.context_mode = v;
        }
        if let Some(v) = patch.archive_successful_runs { job.archive_successful_runs = v; }
        if let Some(v) = patch.loop_enabled { job.loop_enabled = Some(v); }
        if let Some(v) = patch.max_runs { job.max_runs = v; }
        if let Some(v) = patch.first_run_at { job.first_run_at = v.and_then(non_empty); }
        if let Some(v) = patch.scheduled_run_at { job.scheduled_run_at = v; job.scheduled_run_at_iso = v.and_then(epoch_to_iso); }
        if let Some(v) = patch.schedule_kind {
            job.schedule_kind = v.and_then(non_empty).map(|k| if k == "once" { "interval".into() } else { k });
        }
        if let Some(v) = patch.backend { job.backend = v; }
        if let Some(v) = patch.model { job.model = v.and_then(non_empty); }
        if let Some(v) = patch.effort { job.effort = v.and_then(non_empty); }
        if let Some(v) = patch.chat_references { job.chat_references = v; }
        if let Some(v) = patch.team_references { job.team_references = v; }
        job.schedule_kind = Some(infer_schedule_kind(&job));
        job.updated_at = Some(Utc::now().to_rfc3339());
        if let Some(explicit_next) = patch.next_run_at {
            match explicit_next {
                None => {
                    job.next_run_at = None;
                    job.next_run_at_iso = None;
                }
                Some(NextRunAtInput::Epoch(ts)) => {
                    job.next_run_at = Some(ts);
                    job.next_run_at_iso = epoch_to_iso(ts);
                }
                Some(NextRunAtInput::Iso(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        job.next_run_at = None;
                        job.next_run_at_iso = None;
                    } else {
                        let dt = chrono::DateTime::parse_from_rfc3339(trimmed)
                            .map_err(|_| (StatusCode::UNPROCESSABLE_ENTITY, "next_run_at must be an RFC3339 timestamp".into()))?;
                        let utc = dt.with_timezone(&Utc);
                        job.next_run_at = Some(utc.timestamp() as f64);
                        job.next_run_at_iso = Some(utc.to_rfc3339());
                    }
                }
            }
        } else {
            refresh_next_run(&mut job, Utc::now()).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
        }
        map.insert(job_id.to_string(), job.clone());
        self.persist_locked(&map);
        let _ = self.store.upsert_job(&job);
        Ok(job)
    }

    pub fn delete_job(&self, job_id: &str, expected_session_id: Option<&str>) -> Result<bool, (StatusCode, String)> {
        let mut map = self.jobs.lock();
        let existing = map.get(job_id).ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
        if expected_session_id.is_some_and(|sid| existing.session_id != sid) {
            return Err((StatusCode::NOT_FOUND, "job not found".into()));
        }
        map.remove(job_id);
        let remaining = map.len();
        self.persist_locked(&map);
        drop(map);
        let _ = self.store.delete_job(job_id);
        self.store.set_jobs_count(remaining);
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
        let job = self.get_job(job_id).ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
        let parent = self.store.get_session(&job.session_id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((StatusCode::NOT_FOUND, "session not found".into()))?;
        if parent.archived {
            return Err((StatusCode::CONFLICT, "unarchive this chat before running scheduled jobs".into()));
        }

        let retry_secs = std::env::var("JOB_BUSY_RETRY_SECONDS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .map(|s| s.max(5))
            .unwrap_or(DEFAULT_JOB_BUSY_RETRY_SECONDS);
        let queue_coord = self.queue_coord.read().clone();

        // A chat-context job never piles duplicate ticks into the user's follow-up queue while its
        // chat is busy or explicitly stopped by the user (matching Python `JOB_CHAT_BUSY_DETAIL` /
        // `SCHEDULED_JOB_STOP_HOLDS`). Automatic occurrences defer silently and retry after
        // `JOB_BUSY_RETRY_SECONDS`; manual Run Now marks `manual_run_pending` until the chat frees.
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
                if manual { j.manual_run_pending = true; }
                j.updated_at = Some(Utc::now().to_rfc3339());
                let updated = j.clone();
                self.persist_locked(&map);
                let _ = self.store.upsert_job(&updated);
                let _ = self.emit_job_event(&updated, "job_deferred", None, Some(&reason));
                return Ok(JobRunNowResult {
                    ok: true, job_id: job_id.to_string(), job: public_job_json(&updated),
                    run_id: None, queued: false, deferred: true, manual_run_pending: updated.manual_run_pending,
                    message: format!("Deferred: {}", reason),
                });
            }
        }

        self.active_runs.fetch_add(1, Ordering::AcqRel);
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let target_sess = if job.context_mode == "standalone" {
            let created = self.store.create_session(
                None, format!("{} (Job)", job.title), job.backend.unwrap_or(parent.backend),
                parent.folder.clone(), parent.cwd.clone(),
                job.model.clone().or_else(|| parent.model.clone()),
                job.effort.clone().or_else(|| parent.effort.clone()),
            ).map_err(|e| { self.active_runs.fetch_sub(1, Ordering::AcqRel); (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()) })?;
            // load-bearing: standalone job run chats keep the job's title; agents and auto-title must not rename them.
            self.store
                .patch_session(&created.id, &serde_json::json!({ "scheduled_job_run": true }))
                .unwrap_or(created)
        } else { parent };
        let target_session_id = target_sess.id.clone();

        let (now, now_iso) = (Utc::now(), Utc::now().to_rfc3339());
        let updated = {
            let mut map = self.jobs.lock();
            let j = map.get_mut(job_id).ok_or((StatusCode::NOT_FOUND, "job not found".into()))?;
            j.manual_run_pending = false;
            j.extra.remove("last_defer_reason");
            j.extra.remove("manual_run_defer_reason");
            j.last_run_started_at = Some(now_iso.clone());
            j.last_run_at = Some(now_iso.clone());
            j.run_count = j.run_count.saturating_add(1);
            if j.max_runs.is_some_and(|m| j.run_count >= m) || j.schedule_kind.as_deref() == Some("once") {
                j.enabled = false; j.next_run_at = None; j.next_run_at_iso = None;
            } else { let _ = refresh_next_run(j, now); }
            j.updated_at = Some(now_iso);
            let out = j.clone();
            self.persist_locked(&map);
            let _ = self.store.upsert_job(&out);
            out
        };

        let launcher = self.turn_launcher.read().clone();

        if let Some(runner) = launcher {
            let _ = self.emit_job_event(
                &updated,
                "job_started",
                Some(&run_id),
                Some(&format!("Running {}", updated.title)),
            );
            let mut rx = self.store.subscribe_session(&target_session_id);
            let store_for_watch = self.store.clone();
            let active_runs = self.active_runs.clone();
            let watch_job = updated.clone();
            let watch_run_id = run_id.clone();
            let watch_target_sid = target_session_id.clone();

            // Dispatch the real provider turn via the registered launcher.
            runner(
                self.store.clone(),
                target_sess,
                run_id.clone(),
                updated.prompt.clone(),
                updated.clone(),
            );

            // Watch EventBus for real turn completion before emitting `job_ran`/`job_error`
            // and archiving standalone runs.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30 * 60);
                    let mut succeeded = false;
                    let mut err_detail: Option<String> = None;
                    loop {
                        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            err_detail = Some("job execution timed out".into());
                            break;
                        }
                        match tokio::time::timeout(rem, rx.recv()).await {
                            Ok(Ok(ev)) => {
                                if ev.run_id.as_deref() != Some(watch_run_id.as_str()) {
                                    continue;
                                }
                                match ev.event_type.as_str() {
                                    "turn_finished" => {
                                        succeeded = true;
                                        break;
                                    }
                                    "turn_stopped" => {
                                        err_detail = Some("job turn stopped".into());
                                        break;
                                    }
                                    "error" => {
                                        err_detail = ev.message.or(ev.text).or_else(|| Some("job turn failed".into()));
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                            _ => {
                                err_detail = Some("job event stream closed".into());
                                break;
                            }
                        }
                    }
                    let mut extra = BTreeMap::new();
                    extra.insert("job_id".into(), Value::String(watch_job.id.clone()));
                    extra.insert("job".into(), public_job_json(&watch_job));
                    if let Some(ts) = watch_job.scheduled_run_at {
                        extra.insert("job_scheduled_run_at".into(), serde_json::json!(ts));
                    }
                    let (ev_type, msg) = if succeeded {
                        ("job_ran", format!("Executed {}", watch_job.title))
                    } else {
                        (
                            "job_error",
                            err_detail.unwrap_or_else(|| format!("Failed {}", watch_job.title)),
                        )
                    };
                    let _ = store_for_watch.append_event(
                        &watch_job.session_id,
                        Event {
                            event_type: ev_type.into(),
                            run_id: Some(watch_run_id),
                            message: Some(msg),
                            extra,
                            ..Default::default()
                        },
                        4096,
                    );
                    if succeeded
                        && watch_job.context_mode == "standalone"
                        && watch_job.archive_successful_runs
                        && watch_target_sid != watch_job.session_id
                    {
                        let _ = store_for_watch
                            .patch_session(&watch_target_sid, &serde_json::json!({ "archived": true }));
                    }
                    active_runs.fetch_sub(1, Ordering::AcqRel);
                });
            } else {
                self.active_runs.fetch_sub(1, Ordering::AcqRel);
            }
        } else {
            let _ = self.emit_job_event(&updated, "job_started", Some(&run_id), Some(&format!("Running {}", updated.title)));
            let _ = self.emit_job_event(&updated, "job_ran", Some(&run_id), Some(&format!("Executed {}", updated.title)));
            if job.context_mode == "standalone" && job.archive_successful_runs && target_session_id != job.session_id {
                let _ = self.store.patch_session(&target_session_id, &serde_json::json!({ "archived": true }));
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

pub fn compute_next_run(job: &Job, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, String> {
    if !job.enabled { return Ok(None); }
    if let Some(expr) = job.cron_expression.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return parse_and_next_cron_in_tz(expr, after, job.timezone.as_deref(), Some(&job.id))
            .map(Some)
            .map_err(|e| e.to_string());
    }
    if let Some(rrule) = job.rrule.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return compute_next_rrule(rrule, after).map(Some);
    }
    if let Some(secs) = job.interval_seconds {
        if secs == 0 { return Err("interval_seconds must be >= 1".into()); }
        return Ok(Some(after + Duration::seconds(secs as i64)));
    }
    if let Some(ts) = job.scheduled_run_at {
        let dt = Utc.timestamp_opt(ts as i64, 0).single().ok_or("invalid scheduled_run_at")?;
        return Ok((dt > after || job.run_count == 0).then_some(dt));
    }
    if let Some(iso) = job.first_run_at.as_deref() {
        let dt = DateTime::parse_from_rfc3339(iso).map(|d| d.with_timezone(&Utc)).map_err(|e| format!("invalid first_run_at: {}", e))?;
        return Ok((dt > after || job.run_count == 0).then_some(dt));
    }
    Ok(None)
}

pub fn compute_next_rrule(rrule: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let mut parts: HashMap<String, String> = HashMap::new();
    for seg in rrule.trim().trim_start_matches("RRULE:").split(';') {
        if let Some((k, v)) = seg.split_once('=') {
            parts.insert(k.trim().to_ascii_uppercase(), v.trim().to_ascii_uppercase());
        }
    }
    let freq = parts.get("FREQ").map(String::as_str).ok_or("RRULE missing FREQ")?;
    let interval: i64 = parts.get("INTERVAL").and_then(|s| s.parse().ok()).filter(|&n| n >= 1).unwrap_or(1);
    let target_hour: Option<u32> = parts.get("BYHOUR").and_then(|s| s.split(',').next()).and_then(|s| s.parse().ok());
    let target_min: Option<u32> = parts.get("BYMINUTE").and_then(|s| s.split(',').next()).and_then(|s| s.parse().ok());
    let byday: Vec<Weekday> = parts.get("BYDAY").map(|s| s.split(',').filter_map(parse_rrule_weekday).collect()).unwrap_or_default();
    let bymonthday: Option<u32> = parts.get("BYMONTHDAY").and_then(|s| s.split(',').next()).and_then(|s| s.parse().ok());

    match freq {
        "HOURLY" => Ok(after + Duration::hours(interval)),
        "DAILY" => {
            let h = target_hour.unwrap_or(after.hour());
            let m = target_min.unwrap_or(after.minute());
            let mut d = after.date_naive().and_hms_opt(h.min(23), m.min(59), 0).unwrap().and_utc();
            if d <= after { d += Duration::days(interval); }
            Ok(d)
        }
        "WEEKLY" => {
            let h = target_hour.unwrap_or(after.hour());
            let m = target_min.unwrap_or(after.minute());
            for offset in 0..=(7 * interval + 7) {
                let day = after.date_naive() + Duration::days(offset);
                if byday.is_empty() || byday.contains(&day.weekday()) {
                    let dt = day.and_hms_opt(h.min(23), m.min(59), 0).unwrap().and_utc();
                    if dt > after { return Ok(dt); }
                }
            }
            Ok(after + Duration::weeks(interval))
        }
        "MONTHLY" => {
            let dom = bymonthday.unwrap_or(after.day()).clamp(1, 28);
            let h = target_hour.unwrap_or(after.hour());
            let m = target_min.unwrap_or(after.minute());
            let mut year = after.year();
            let mut month = after.month();
            for _ in 0..24 {
                if let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month, dom) {
                    let dt = date.and_hms_opt(h.min(23), m.min(59), 0).unwrap().and_utc();
                    if dt > after { return Ok(dt); }
                }
                let next_m = month + interval as u32;
                year += ((next_m - 1) / 12) as i32;
                month = ((next_m - 1) % 12) + 1;
            }
            Ok(after + Duration::days(30 * interval))
        }
        other => Err(format!("unsupported RRULE FREQ={}", other)),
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
    let next = compute_next_run(job, now)?;
    job.next_run_at = next.map(|dt| dt.timestamp() as f64);
    job.next_run_at_iso = next.map(|dt| dt.to_rfc3339());
    if job.scheduled_run_at.is_none() {
        job.scheduled_run_at = job.next_run_at;
        job.scheduled_run_at_iso = job.next_run_at_iso.clone();
    }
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
}

#[derive(Deserialize)]
struct ListJobsQuery { session_id: Option<String> }

#[derive(Deserialize)]
struct JobRunsQuery { before_seq: Option<i64>, #[serde(default = "default_runs_limit")] limit: usize, #[serde(default)] timeline_group_id: Option<String> }
fn default_runs_limit() -> usize { 20 }

#[derive(Deserialize)]
struct RunTraceQuery { #[serde(default)] after_seq: i64, #[serde(default = "default_trace_limit")] limit: usize }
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

async fn get_job_runs_route(State(st): State<Arc<JobsStore>>, Path((session_id, job_id)): Path<(String, String)>, Query(q): Query<JobRunsQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let limit = q.limit.clamp(1, 100);
    let events = load_all_events_asc(&st.store, &session_id).unwrap_or_default();
    let all_for_job: Vec<Event> = events.into_iter().rev()
        .filter(|ev| ev.extra.get("job_id").and_then(|v| v.as_str()) == Some(job_id.as_str()))
        .filter(|ev| q.timeline_group_id.as_deref().map_or(true, |gid| ev.extra.get("job_timeline_group_id").and_then(|v| v.as_str()) == Some(gid)))
        .map(|ev| client_safe_event(&ev))
        .collect();
    let total = all_for_job.len();
    let matched: Vec<Event> = all_for_job.into_iter()
        .filter(|ev| q.before_seq.map(|b| ev.seq < b).unwrap_or(true))
        .collect();
    let has_more = matched.len() > limit;
    let runs: Vec<Event> = matched.into_iter().take(limit).collect();
    let next_before = if has_more { runs.last().map(|ev| ev.seq) } else { None };
    Json(serde_json::json!({
        "job_id": job_id,
        "runs": runs,
        "total": total,
        "has_more": has_more,
        "next_before": next_before,
        "timeline_group_id": q.timeline_group_id,
    })).into_response()
}

async fn get_run_trace_route(State(st): State<Arc<JobsStore>>, Path((session_id, run_id)): Path<(String, String)>, Query(q): Query<RunTraceQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let limit = q.limit.clamp(1, 1000);
    let run_events: Vec<Event> = load_all_events_asc(&st.store, &session_id).unwrap_or_default().into_iter()
        .filter(|ev| ev.run_id.as_deref() == Some(run_id.as_str()))
        .map(|ev| client_safe_event(&ev))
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
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    if body.chat_references.as_ref().is_some_and(|v| !v.is_empty()) || body.team_references.as_ref().is_some_and(|v| !v.is_empty()) {
        return json_error(StatusCode::FORBIDDEN, "provider jobs access cannot create durable cross-chat or team grants");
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
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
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
    get_job_runs_route(State(st), Path((session_id, job_id)), Query(q), headers).await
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
}
