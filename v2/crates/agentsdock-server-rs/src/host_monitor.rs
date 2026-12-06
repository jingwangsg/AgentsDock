//! Host memory & concurrency guardrails, bounded JSONL host health monitor,
//! `/api/diagnostics/host` payload, and `/api/connect-proof` router (`A-06`, `A-14`).

use crate::config::agentsdock_setting;
use crate::store::ServerStore;
use anyhow::Result;
use axum::{
    extract::{RawQuery, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub const DEFAULT_MIN_START_AVAILABLE_MEM_MB: u64 = 2048;
pub const DEFAULT_JOB_MIN_AVAILABLE_MEM_MB: u64 = 2048;
pub const DEFAULT_MAX_ACTIVE_AGENT_RUNS: usize = 0;
pub const DEFAULT_HOST_HEALTH_MAX_BYTES: u64 = 20 * 1024 * 1024;
pub const DEFAULT_HOST_MONITOR_INTERVAL_SECONDS: u64 = 30;
pub const CONNECT_PROOF_MAX_BYTES: usize = 1024;
pub const CONNECT_PROOF_PATH: &str = "/api/connect-proof";

static MEM_CACHE: LazyLock<Mutex<Option<(Instant, Option<u64>)>>> =
    LazyLock::new(|| Mutex::new(None));

/// Parse Linux `/proc/meminfo` for `MemAvailable:` (reported in kB -> MiB).
pub fn parse_proc_meminfo_available_mb(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

/// Parse macOS `vm_stat` output (reclaimable pages: free + inactive + speculative + purgeable).
pub fn parse_vm_stat_available_mb(stdout: &str, fallback_page_size: u64) -> Option<u64> {
    let mut page_size = fallback_page_size.max(4096);
    let mut pages: HashMap<String, u64> = HashMap::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.starts_with("Mach Virtual Memory Statistics") {
            if let Some(idx) = line.find("page size of ") {
                let after = &line[idx + "page size of ".len()..];
                if let Some(num_str) = after.split_whitespace().next() {
                    if let Ok(parsed) = num_str.parse::<u64>() {
                        if parsed > 0 {
                            page_size = parsed;
                        }
                    }
                }
            }
            continue;
        }
        let Some((name, raw_val)) = line.split_once(':') else {
            continue;
        };
        let digits = raw_val.trim().trim_end_matches('.');
        if let Ok(count) = digits.parse::<u64>() {
            pages.insert(name.trim().to_ascii_lowercase(), count);
        }
    }
    if pages.is_empty() {
        return None;
    }
    let reclaimable: u64 = [
        "pages free",
        "pages inactive",
        "pages speculative",
        "pages purgeable",
    ]
    .iter()
    .map(|k| pages.get(*k).copied().unwrap_or(0))
    .sum();
    Some(reclaimable.saturating_mul(page_size) / (1024 * 1024))
}

/// Read available host memory in MiB (Linux `/proc/meminfo`, macOS `vm_stat` + `sysctl hw.pagesize`).
/// Caches briefly (2 seconds) to avoid spawning `vm_stat` repeatedly under request bursts.
pub fn read_available_memory_mb() -> Option<u64> {
    {
        let cache = MEM_CACHE.lock();
        if let Some((at, val)) = *cache {
            if at.elapsed() < Duration::from_secs(2) {
                return val;
            }
        }
    }
    let measured = read_available_memory_mb_uncached();
    *MEM_CACHE.lock() = Some((Instant::now(), measured));
    measured
}

/// Direct Mach `host_statistics64(HOST_VM_INFO64)` + `sysconf(_SC_PAGESIZE)` FFI on macOS,
/// eliminating periodic `sysctl`/`vm_stat` subprocess forks.
#[cfg(target_os = "macos")]
fn macos_available_memory_mb_ffi() -> Option<u64> {
    use std::os::raw::{c_int, c_long};

    // Stable rev0 prefix of `struct vm_statistics64` (24 x u32 = 96 bytes).
    // Note: in Mach `vm_statistics64`, `free_count` already includes `speculative_count`.
    #[repr(C, align(8))]
    #[derive(Default)]
    struct VmStatistics64Rev0 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
    }

    const HOST_VM_INFO64: c_int = 4;
    const HOST_VM_INFO64_REV0_COUNT: u32 =
        (std::mem::size_of::<VmStatistics64Rev0>() / std::mem::size_of::<u32>()) as u32;
    const SC_PAGESIZE: c_int = 29;

    extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics64(
            host_priv: u32,
            flavor: c_int,
            host_info_out: *mut c_int,
            host_info_out_cnt: *mut u32,
        ) -> c_int;
        fn sysconf(name: c_int) -> c_long;
    }

    let page_size = unsafe { sysconf(SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    let mut stats = VmStatistics64Rev0::default();
    let mut count = HOST_VM_INFO64_REV0_COUNT;
    let kr = unsafe {
        host_statistics64(
            mach_host_self(),
            HOST_VM_INFO64,
            (&mut stats as *mut VmStatistics64Rev0).cast::<c_int>(),
            &mut count,
        )
    };
    if kr != 0 {
        return None;
    }
    let reclaimable = (stats.free_count as u64)
        .saturating_add(stats.inactive_count as u64)
        .saturating_add(stats.purgeable_count as u64);
    Some(reclaimable.saturating_mul(page_size as u64) / (1024 * 1024))
}

/// Uncached host available memory measurement.
pub fn read_available_memory_mb_uncached() -> Option<u64> {
    if cfg!(target_os = "linux") {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        return parse_proc_meminfo_available_mb(&text);
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(mb) = macos_available_memory_mb_ffi() {
            return Some(mb);
        }
        let page_size = Command::new("sysctl")
            .args(["-n", "hw.pagesize"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
            .unwrap_or(4096);
        let out = Command::new("vm_stat")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        return parse_vm_stat_available_mb(&String::from_utf8_lossy(&out.stdout), page_size);
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn configured_min_start_available_mem_mb() -> u64 {
    agentsdock_setting("MIN_START_AVAILABLE_MEM_MB")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MIN_START_AVAILABLE_MEM_MB)
}

pub fn configured_max_active_agent_runs() -> usize {
    agentsdock_setting("MAX_ACTIVE_AGENT_RUNS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_ACTIVE_AGENT_RUNS)
}

pub fn configured_host_health_max_bytes() -> u64 {
    agentsdock_setting("HOST_HEALTH_MAX_BYTES")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_HOST_HEALTH_MAX_BYTES)
}

/// Format actionable low-memory message matching `server/agent_server.py`.
pub fn low_available_memory_message(available_mb: u64, minimum_mb: u64, action: &str) -> String {
    let minimum = if minimum_mb >= 1024 && minimum_mb % 1024 == 0 {
        format!("{} GiB ({minimum_mb} MiB)", minimum_mb / 1024)
    } else {
        format!("{minimum_mb} MiB")
    };
    format!(
        "low available memory on the server: {available_mb} MiB available; \
         at least {minimum} required to {action}. \
         Close unused applications or stop other agent runs on the server, then retry."
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnBlocker {
    pub code: &'static str,
    pub message: String,
    pub status: StatusCode,
}

impl IntoResponse for TurnBlocker {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "detail": self.message }))).into_response()
    }
}

/// Evaluate memory & active-run concurrency guardrails before starting an interactive turn.
pub fn turn_start_blocker(active_runs_count: usize) -> Option<TurnBlocker> {
    turn_start_blocker_with_limits(
        active_runs_count,
        read_available_memory_mb(),
        configured_min_start_available_mem_mb(),
        configured_max_active_agent_runs(),
    )
}

pub fn turn_start_blocker_with_limits(
    active_runs_count: usize,
    available_mem_mb: Option<u64>,
    min_mem_mb: u64,
    max_active_runs: usize,
) -> Option<TurnBlocker> {
    if max_active_runs > 0 && active_runs_count >= max_active_runs {
        return Some(TurnBlocker {
            code: "max_active_agent_runs",
            message: format!("server already has {active_runs_count} active agent run(s)"),
            status: StatusCode::SERVICE_UNAVAILABLE,
        });
    }
    if min_mem_mb > 0 {
        if let Some(avail) = available_mem_mb {
            if avail < min_mem_mb {
                return Some(TurnBlocker {
                    code: "low_available_memory",
                    message: low_available_memory_message(avail, min_mem_mb, "start an agent turn"),
                    status: StatusCode::SERVICE_UNAVAILABLE,
                });
            }
        }
    }
    None
}

pub fn host_pressure_snapshot() -> Value {
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let available_mem_mb = read_available_memory_mb();
    let start_min_mem = configured_min_start_available_mem_mb();
    let start_max_runs = configured_max_active_agent_runs();
    let job_min_mem = agentsdock_setting("JOB_MIN_AVAILABLE_MEM_MB")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_JOB_MIN_AVAILABLE_MEM_MB);
    let job_max_runs = agentsdock_setting("JOB_MAX_ACTIVE_RUNS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    json!({
        "cpu_count": cpu_count,
        "available_mem_mb": available_mem_mb,
        "job_min_available_mem_mb": job_min_mem,
        "job_max_active_runs": job_max_runs,
        "start_min_available_mem_mb": start_min_mem,
        "start_max_active_runs": start_max_runs,
    })
}

pub fn build_host_health_record() -> Value {
    json!({
        "ts": Utc::now().to_rfc3339(),
        "pressure": host_pressure_snapshot(),
        "active_runs": [],
        "top_processes": [],
        "jobs": 0,
    })
}

/// Append one compact JSON line to `path`, rotating to `<path>.1` once size exceeds `max_bytes`.
pub fn write_bounded_jsonl(path: &Path, record: &Value, max_bytes: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > max_bytes {
            let mut rotated_name = path.as_os_str().to_os_string();
            rotated_name.push(".1");
            let rotated = PathBuf::from(rotated_name);
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(path, &rotated);
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(record)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

/// Read the last `limit` valid JSON records from a JSONL file.
pub fn tail_jsonl_file(path: &Path, limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut records: Vec<Value> = text
        .lines()
        .rev()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(trimmed).ok()
        })
        .take(limit)
        .collect();
    records.reverse();
    records
}

/// Spawn the background host health monitor loop writing bounded `<state_dir>/host_health.jsonl`.
pub fn spawn_host_monitor_loop(
    state_dir: PathBuf,
    shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let interval_secs = agentsdock_setting("HOST_MONITOR_INTERVAL_SECONDS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_HOST_MONITOR_INTERVAL_SECONDS)
        .max(5);
    spawn_host_monitor_loop_with_interval(
        state_dir,
        shutdown_rx,
        Duration::from_secs(interval_secs),
        configured_host_health_max_bytes(),
    )
}

pub fn spawn_host_monitor_loop_with_interval(
    state_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
    interval: Duration,
    max_bytes: u64,
) -> tokio::task::JoinHandle<()> {
    let log_path = state_dir.join("host_health.jsonl");
    tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let path_clone = log_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let record = build_host_health_record();
                let _ = write_bounded_jsonl(&path_clone, &record, max_bytes);
            })
            .await;

            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

/// Build JSON payload for `GET /api/diagnostics/host`.
pub fn host_diagnostics_json(state_dir: &Path) -> Value {
    host_diagnostics_json_with_limit(state_dir, 40)
}

pub fn host_diagnostics_json_with_limit(state_dir: &Path, limit: usize) -> Value {
    let log_path = state_dir.join("host_health.jsonl");
    let capped = limit.clamp(1, 500);
    let records = tail_jsonl_file(&log_path, capped);
    json!({
        "latest": build_host_health_record(),
        "records": records,
        "log_path": log_path.to_string_lossy(),
    })
}

// ============================================================================
// `/api/connect-proof` (RFC 2104 HMAC-SHA256, uncompressed Content-Length <= 1024)
// ============================================================================

/// Compute RFC 2104 HMAC-SHA256 hex digest.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut k = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        k[..32].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; BLOCK_SIZE];
    let mut opad = [0u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}

/// Validate a connect-proof nonce: lowercase hex, 32..=128 chars (clients send 64-hex).
pub fn is_valid_connect_proof_nonce(nonce: &str) -> bool {
    (32..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Compute the exact `connect_proof_v1` proof matching `server/agent_server.py`.
pub fn compute_connect_proof(auth_token: &str, server_identity: &str, nonce: &str) -> String {
    let msg = format!("agentsdock-connect-proof-v1\n{nonce}\n{server_identity}");
    hmac_sha256_hex(auth_token.as_bytes(), msg.as_bytes())
}

#[derive(Clone)]
struct ConnectProofState {
    server_identity: String,
    auth_token: Option<String>,
    store: Option<Arc<ServerStore>>,
}

/// Router serving `GET /api/connect-proof?nonce=<hex>` using `store`'s identity and
/// configured token (`AGENTSDOCK_AGENT_TOKEN` verified against `store.authorize_token`).
pub fn connect_proof_router(store: Arc<ServerStore>) -> Router {
    let env_token = agentsdock_setting("AGENTSDOCK_AGENT_TOKEN")
        .filter(|t| !t.is_empty() && store.authorize_token(Some(t)));
    let state = ConnectProofState {
        server_identity: store.server_identity().to_string(),
        auth_token: env_token,
        store: Some(store),
    };
    Router::new()
        .route(CONNECT_PROOF_PATH, get(connect_proof_handler))
        .with_state(state)
}

/// Router serving `GET /api/connect-proof?nonce=<hex>` with an explicit server identity and token.
pub fn connect_proof_router_with_token(server_identity: String, auth_token: String) -> Router {
    let state = ConnectProofState {
        server_identity,
        auth_token: (!auth_token.is_empty()).then_some(auth_token),
        store: None,
    };
    Router::new()
        .route(CONNECT_PROOF_PATH, get(connect_proof_handler))
        .with_state(state)
}

async fn connect_proof_handler(
    State(state): State<ConnectProofState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let token = match state.auth_token.as_deref() {
        Some(t) if !t.is_empty() => t,
        _ => {
            if let Some(ref store) = state.store {
                if !store.has_auth_token() {
                    return not_found_json();
                }
            }
            return not_found_json();
        }
    };
    // Require exact `nonce=<32..=128 lowercase hex>` with no extra query parameters.
    let Some(query) = raw_query.as_deref() else {
        return not_found_json();
    };
    let Some(nonce) = query.strip_prefix("nonce=") else {
        return not_found_json();
    };
    if !is_valid_connect_proof_nonce(nonce) {
        return not_found_json();
    }
    let proof = compute_connect_proof(token, &state.server_identity, nonce);
    let body = serde_json::to_vec(&json!({ "proof": proof })).unwrap_or_default();
    if body.len() > CONNECT_PROOF_MAX_BYTES {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": "connect proof payload exceeded limit" })),
        )
            .into_response();
    }
    let len_hdr = HeaderValue::from_str(&body.len().to_string()).unwrap();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (header::CONTENT_LENGTH, len_hdr),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

fn not_found_json() -> Response {
    let body = br#"{"detail":"not found"}"#.to_vec();
    let len_hdr = HeaderValue::from_str(&body.len().to_string()).unwrap();
    (
        StatusCode::NOT_FOUND,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (header::CONTENT_LENGTH, len_hdr),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parse_proc_meminfo_and_vm_stat() {
        let meminfo = "MemTotal:       16384000 kB\nMemFree:         1024000 kB\nMemAvailable:    4194304 kB\n";
        assert_eq!(parse_proc_meminfo_available_mb(meminfo), Some(4096));

        let vm_stat = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                               10000.
Pages active:                             50000.
Pages inactive:                           20000.
Pages speculative:                         2000.
Pages purgeable:                            768.
";
        // (10000 + 20000 + 2000 + 768) * 16384 / 1048576 = 32768 / 64 = 512 MiB
        assert_eq!(parse_vm_stat_available_mb(vm_stat, 4096), Some(512));
    }

    #[test]
    fn read_available_memory_mb_works_on_current_host() {
        let mb = read_available_memory_mb_uncached();
        assert!(mb.is_some(), "expected host memory measurement on macOS/Linux");
        assert!(mb.unwrap() > 0);
    }

    #[test]
    fn turn_start_blocker_enforces_memory_and_concurrency_limits() {
        let mem_block = turn_start_blocker_with_limits(0, Some(1024), 2048, 0).unwrap();
        assert_eq!(mem_block.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(mem_block.message.contains("1024 MiB available"));
        assert!(mem_block.message.contains("2 GiB (2048 MiB)"));

        let run_block = turn_start_blocker_with_limits(4, Some(8192), 2048, 4).unwrap();
        assert_eq!(run_block.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(run_block.message.contains("4 active agent run(s)"));

        assert!(turn_start_blocker_with_limits(1, Some(4096), 2048, 4).is_none());
    }

    #[test]
    fn write_bounded_jsonl_rotates_and_tails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host_health.jsonl");
        for i in 0..10 {
            write_bounded_jsonl(&path, &json!({ "seq": i, "pad": "x".repeat(40) }), 120).unwrap();
        }
        let rotated = dir.path().join("host_health.jsonl.1");
        assert!(rotated.exists(), "expected rotation file when max_bytes exceeded");
        let tail = tail_jsonl_file(&path, 5);
        assert!(!tail.is_empty());
        assert_eq!(tail.last().unwrap()["seq"], 9);
    }

    #[tokio::test]
    async fn host_monitor_loop_writes_records_and_stops_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = watch::channel(false);
        let handle = spawn_host_monitor_loop_with_interval(
            dir.path().to_path_buf(),
            rx,
            Duration::from_millis(30),
            1024 * 1024,
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        let diag = host_diagnostics_json(dir.path());
        assert!(diag["records"].as_array().unwrap().len() >= 1);
        assert!(diag["log_path"]
            .as_str()
            .unwrap()
            .ends_with("host_health.jsonl"));
    }

    #[tokio::test]
    async fn connect_proof_router_validates_nonce_and_returns_exact_hmac() {
        let token = "tok_secret_123";
        let identity = "srv_deadbeef01234567";
        let app = connect_proof_router_with_token(identity.into(), token.into());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let nonce = "a".repeat(64);
        let resp = client
            .get(format!("http://{addr}/api/connect-proof?nonce={nonce}"))
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers().get("content-encoding").is_none());
        let content_len: usize = resp
            .headers()
            .get("content-length")
            .expect("explicit numeric Content-Length required")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(content_len <= CONNECT_PROOF_MAX_BYTES);
        let body: Value = resp.json().await.unwrap();
        let expected = compute_connect_proof(token, identity, &nonce);
        assert_eq!(body["proof"], expected);

        // Invalid nonces and extra query params must return 404 JSON.
        for bad_q in ["", "nonce=short", "nonce=ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ", &format!("nonce={nonce}&extra=1")] {
            let bad = client
                .get(format!("http://{addr}/api/connect-proof?{bad_q}"))
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status(), 404, "bad query {bad_q:?} must 404");
        }

        server.abort();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_mach_ffi_available_memory_matches_vm_stat() {
        let ffi_mb = macos_available_memory_mb_ffi().expect("Mach host_statistics64 should succeed");
        assert!(ffi_mb > 0, "expected positive available memory MiB");
        let out = Command::new("vm_stat").output().unwrap();
        assert!(out.status.success());
        let vm_mb = parse_vm_stat_available_mb(&String::from_utf8_lossy(&out.stdout), 16384)
            .expect("vm_stat parse");
        let diff = ffi_mb.abs_diff(vm_mb);
        // Memory fluctuates slightly between consecutive samples; allow generous tolerance
        // while proving units (pages -> MiB) and reclaimable page accounting match vm_stat.
        let tol = (vm_mb / 5).max(512);
        assert!(
            diff <= tol,
            "Mach FFI ({ffi_mb} MiB) diverged from vm_stat ({vm_mb} MiB) by {diff} MiB"
        );
    }
}
