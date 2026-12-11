use agentsdock_desktop_host::{ipc::dispatch_ipc, state::DesktopHostState};
use agentsdock_proto::{Backend, Event};
use agentsdock_server_rs::http_compat::build_router;
use agentsdock_server_rs::store::ServerStore;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path_and_query: String,
    accept_encoding: Option<String>,
    if_none_match: Option<String>,
    status: u16,
    content_encoding: Option<String>,
    wire_bytes: usize,
}

async fn spawn_measuring_proxy(
    upstream_base: String,
    simulated_rtt_ms: u64,
) -> (
    String,
    Arc<Mutex<Vec<RecordedReq>>>,
    tokio::task::JoinHandle<()>,
) {
    let records: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = records.clone();
    let client = reqwest::Client::builder()
        .no_gzip()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let app = Router::new().fallback(move |req: Request| {
        let upstream_base = upstream_base.clone();
        let records = rec_clone.clone();
        let client = client.clone();
        async move {
            if simulated_rtt_ms > 0 {
                tokio::time::sleep(Duration::from_millis(simulated_rtt_ms)).await;
            }
            let method = req.method().clone();
            let path_and_query = req
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_else(|| "/".to_string());
            let accept_encoding = req
                .headers()
                .get(header::ACCEPT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let if_none_match = req
                .headers()
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let url = format!("{upstream_base}{path_and_query}");
            let mut rb = client.request(method.clone(), &url);
            for (k, v) in req.headers() {
                let low = k.as_str().to_ascii_lowercase();
                if matches!(low.as_str(), "host" | "connection" | "content-length" | "transfer-encoding") {
                    continue;
                }
                rb = rb.header(k.as_str(), v.as_bytes());
            }
            let body_bytes = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap_or_default();
            if !body_bytes.is_empty() {
                rb = rb.body(body_bytes);
            }
            let Ok(resp) = rb.send().await else {
                return (StatusCode::BAD_GATEWAY, "upstream error").into_response();
            };
            let status = resp.status();
            let content_encoding = resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let mut resp_headers = axum::http::HeaderMap::new();
            for (k, v) in resp.headers() {
                let low = k.as_str().to_ascii_lowercase();
                if matches!(low.as_str(), "connection" | "transfer-encoding") {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    axum::http::HeaderName::from_bytes(k.as_str().as_bytes()),
                    axum::http::HeaderValue::from_bytes(v.as_bytes()),
                ) {
                    resp_headers.append(hn, hv);
                }
            }
            let wire_bytes = resp.bytes().await.unwrap_or_default();
            records.lock().push(RecordedReq {
                method: method.to_string(),
                path_and_query,
                accept_encoding,
                if_none_match,
                status: status.as_u16(),
                content_encoding,
                wire_bytes: wire_bytes.len(),
            });
            (status, resp_headers, Body::from(wire_bytes)).into_response()
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), records, handle)
}

fn seed_heavy_chat(store: &ServerStore, title: &str, tool_count: usize, tool_bytes: usize) -> String {
    let sess = store
        .create_session(None, title.into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let big_output = "INFO: compiling module step output line 0123456789abcdef\n"
        .repeat(tool_bytes / 57 + 1);
    for i in 0..tool_count {
        let _ = store
            .append_event(
                &sess.id,
                Event {
                    event_type: "user_message".into(),
                    prompt: Some(format!("Turn {i}: run diagnostics")),
                    ..Default::default()
                },
                8192,
            )
            .unwrap();
        let _ = store
            .append_event(
                &sess.id,
                Event {
                    event_type: "tool_finished".into(),
                    run_id: Some(format!("run-{i}")),
                    tool_id: Some(format!("tool-{i}")),
                    output: Some(format!("--- tool {i} start ---\n{big_output}\n--- tool {i} end ---")),
                    ..Default::default()
                },
                8192,
            )
            .unwrap();
        let _ = store
            .append_event(
                &sess.id,
                Event {
                    event_type: "assistant_text".into(),
                    text: Some(format!("Finished diagnostic step {i}.")),
                    ..Default::default()
                },
                8192,
            )
            .unwrap();
    }
    sess.id
}

#[tokio::test]
async fn mirror_mode_aligns_compression_skeleton_cache_reopen_etag_and_summary_coalescing_with_mobile() {
    let hub_tok = "hub-mirror-token-0123456789abcdef01234".to_string();
    let rem_tok = "rem-mirror-token-0123456789abcdef01234".to_string();

    // 1. Start real upstream Remote server (`remote-gpu`) with 40 sessions + heavy tool-output chats
    let rem_dir = tempfile::tempdir().unwrap();
    let rem_store = Arc::new(
        ServerStore::open(
            rem_dir.path().join("rem.sqlite3").to_str().unwrap(),
            "ident-remote-gpu".into(),
            rem_tok.clone(),
        )
        .unwrap(),
    );
    let rem_heavy_1 = seed_heavy_chat(&rem_store, "Remote Heavy Chat 1", 10, 64 * 1024);
    let rem_heavy_2 = seed_heavy_chat(&rem_store, "Remote Heavy Chat 2", 6, 48 * 1024);
    for i in 0..38 {
        let _ = rem_store.create_session(None, format!("Remote Session {i}"), Backend::Codex, None, None, None, None);
    }
    let rem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rem_addr = rem_listener.local_addr().unwrap();
    let rem_app = build_router(rem_store.clone());
    let rem_srv = tokio::spawn(async move {
        let _ = axum::serve(rem_listener, rem_app).await;
    });

    // 2. Start real Mirrored Mac Hub (`mac-a`) with 80 sessions + heavy chats + registered remote
    let hub_dir = tempfile::tempdir().unwrap();
    let hub_store = Arc::new(
        ServerStore::open(
            hub_dir.path().join("hub.sqlite3").to_str().unwrap(),
            "ident-mac-a".into(),
            hub_tok.clone(),
        )
        .unwrap(),
    );
    let hub_heavy_1 = seed_heavy_chat(&hub_store, "Hub Heavy Chat 1", 10, 64 * 1024);
    let hub_heavy_2 = seed_heavy_chat(&hub_store, "Hub Heavy Chat 2", 6, 48 * 1024);
    for i in 0..78 {
        let _ = hub_store.create_session(None, format!("Hub Session {i}"), Backend::Claude, None, None, None, None);
    }
    let hub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_listener.local_addr().unwrap();
    let hub_app = build_router(hub_store.clone());
    let hub_srv = tokio::spawn(async move {
        let _ = axum::serve(hub_listener, hub_app).await;
    });

    // Register remote on hub
    let setup_client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reg_resp = setup_client
        .post(format!("http://{hub_addr}/api/admin/remote-servers"))
        .header("X-AgentsDock-Token", &hub_tok)
        .json(&json!({
            "name": "Remote GPU",
            "ssh_host": format!("http://{rem_addr}"),
            "install_dir": "~/.agentsdock-server",
            "remote_port": rem_addr.port(),
            "token": rem_tok,
        }))
        .send()
        .await
        .unwrap();
    let reg_status = reg_resp.status();
    let reg: Value = reg_resp.json().await.unwrap();
    let remote_id = reg["id"]
        .as_str()
        .or_else(|| reg["server"]["id"].as_str())
        .unwrap_or_else(|| panic!("register remote failed status={reg_status} body={reg}"))
        .to_string();

    // 3. Wrap Hub in HTTP measuring proxy (20ms simulated LAN/Tailscale RTT)
    let (proxy_url, http_log, proxy_srv) = spawn_measuring_proxy(format!("http://{hub_addr}"), 20).await;

    let user_dir = tempfile::tempdir().unwrap();
    let ren_dir = tempfile::tempdir().unwrap();
    let state = DesktopHostState::new(
        user_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-tok".into(),
        Some(proxy_url.clone()),
        Some(hub_tok.clone()),
    )
    .unwrap();

    // Assertion A: Startup bootstrap + immediate renderer `servers:refresh` must coalesce (no 2x bootstrap)
    http_log.lock().clear();
    let boot = dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    let _refresh = dispatch_ipc(&state, "servers:refresh", &[]).await.unwrap();
    let boot_reqs = http_log.lock().clone();
    let health_hits = boot_reqs.iter().filter(|r| r.path_and_query == "/api/health").count();
    let sessions_hits = boot_reqs
        .iter()
        .filter(|r| r.path_and_query == "/api/sessions?summary=true")
        .count();
    assert_eq!(health_hits, 1, "immediate servers:refresh must coalesce with app:bootstrap");
    assert_eq!(sessions_hits, 1, "sessions summary must be fetched once across bootstrap+refresh");
    assert!(
        boot_reqs
            .iter()
            .any(|r| r.path_and_query == "/api/sessions?summary=true" && r.content_encoding.as_deref() == Some("gzip")),
        "sessions summary must negotiate gzip end-to-end"
    );

    // Assertion B: Switch to mirrored remote + immediate `servers:refresh` coalesces and never derives QUIC target
    let remote_pid = boot["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["serverUrl"].as_str().unwrap_or("").contains(&format!("/api/remote/{remote_id}")))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    http_log.lock().clear();
    let _sw = dispatch_ipc(&state, "servers:switch", &[json!(remote_pid)]).await.unwrap();
    let _sw_refresh = dispatch_ipc(&state, "servers:refresh", &[]).await.unwrap();
    let sw_reqs = http_log.lock().clone();
    let rem_health_hits = sw_reqs
        .iter()
        .filter(|r| r.path_and_query.ends_with("/api/health"))
        .count();
    assert_eq!(rem_health_hits, 1, "servers:switch + immediate servers:refresh must not double-bootstrap");
    let (rem_qaddr, rem_qfp) = state.profile_quic_target(&remote_pid);
    assert!(rem_qaddr.is_none() && rem_qfp.is_none(), "proxied /api/remote/* profile must never derive QUIC target");

    // Assertion C: Cold `timeline:open` on heavy remote chat sends `skeleton=true`, skips 656KB rehydration,
    // preserves gzip end-to-end, and supports on-demand `timeline:blob` expansion with LRU caching.
    http_log.lock().clear();
    let snap = dispatch_ipc(&state, "timeline:open", &[json!(rem_heavy_1)]).await.unwrap();
    let open_reqs = http_log.lock().clone();
    let open_get = open_reqs
        .iter()
        .find(|r| r.path_and_query.contains(&format!("/api/sessions/{rem_heavy_1}?")))
        .expect("expected GET /api/sessions/:id");
    assert!(open_get.path_and_query.contains("skeleton=true"), "timeline:open must send skeleton=true");
    assert_eq!(open_get.content_encoding.as_deref(), Some("gzip"), "remote proxied timeline must preserve gzip");
    let events = snap["events"].as_array().unwrap();
    let blob_events: Vec<&Value> = events
        .iter()
        .filter(|e| e.get("output_blob").is_some_and(|b| b.is_object()))
        .collect();
    assert_eq!(blob_events.len(), 10, "expected 10 compacted output_blob events");
    let rehydrated_outputs: usize = events
        .iter()
        .filter_map(|e| e.get("output").and_then(|o| o.as_str()).map(str::len))
        .sum();
    assert_eq!(rehydrated_outputs, 0, "skeleton timeline must not rehydrate oversized outputs inline");
    let ipc_json_bytes = serde_json::to_vec(&snap).unwrap().len();
    assert!(ipc_json_bytes < 100_000, "skeleton IPC payload must stay compact, got {ipc_json_bytes}B");

    // On-demand `timeline:trace` must also pass `skeleton=true` and avoid rehydrating oversized outputs
    http_log.lock().clear();
    let trace_page = dispatch_ipc(
        &state,
        "timeline:trace",
        &[json!(rem_heavy_1), json!("run-0"), json!(0), json!(0), json!(160)],
    )
    .await
    .unwrap();
    let trace_reqs = http_log.lock().clone();
    assert!(
        trace_reqs
            .iter()
            .any(|r| r.path_and_query.contains("/runs/run-0/trace") && r.path_and_query.contains("skeleton=true")),
        "timeline:trace must request skeleton=true, got {trace_reqs:?}"
    );
    let trace_evs = trace_page["events"].as_array().unwrap();
    assert_eq!(trace_evs.len(), 1);
    assert!(trace_evs[0].get("output_blob").and_then(|v| v.as_object()).is_some());
    assert!(
        trace_evs[0].get("output").and_then(|v| v.as_str()).is_none(),
        "skeleton timeline:trace must not rehydrate oversized output inline"
    );

    // On-demand `timeline:blob` fetch + LRU cache hit + digest validation
    let first_sha = blob_events[0]["output_blob"]["sha256"].as_str().unwrap().to_string();
    http_log.lock().clear();
    let blob1 = dispatch_ipc(&state, "timeline:blob", &[json!(first_sha)]).await.unwrap();
    let blob2 = dispatch_ipc(&state, "timeline:blob", &[json!(first_sha)]).await.unwrap();
    assert_eq!(blob1, blob2);
    assert!(blob1["text"].as_str().unwrap().contains("--- tool 0 start ---"));
    assert!(blob1["text"].as_str().unwrap().len() > 60_000);
    let blob_reqs = http_log
        .lock()
        .iter()
        .filter(|r| r.path_and_query.contains(&format!("/api/blobs/{first_sha}")))
        .count();
    assert_eq!(blob_reqs, 1, "second timeline:blob read must hit LRU cache with 0 network calls");
    assert!(dispatch_ipc(&state, "timeline:blob", &[json!("invalid-sha")]).await.is_err());

    // Assertion D: Disk cache persists across process restart (`timeline:cached` returns cached tail)
    let _ = dispatch_ipc(&state, "timeline:open", &[json!(rem_heavy_2)]).await.unwrap();
    state.shutdown();
    let restarted = DesktopHostState::new(
        user_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-tok-2".into(),
        None,
        None,
    )
    .unwrap();
    let cached_after_restart = dispatch_ipc(&restarted, "timeline:cached", &[json!(rem_heavy_1)])
        .await
        .unwrap();
    assert!(
        cached_after_restart["events"].as_array().map(Vec::len) == Some(30),
        "timeline:cached must hydrate persisted snapshot from SQLite WAL after restart"
    );
    assert_eq!(cached_after_restart["historyVerified"], false);
    restarted.shutdown();

    // Assertion E: Real WS + Chat switch A -> B -> A promotes parked warm stream with 0 Syncing flash
    // and live WS events keep `timeline_cache` intact.
    let ws_user_dir = tempfile::tempdir().unwrap();
    let ws_state = DesktopHostState::new(
        ws_user_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-tok-ws".into(),
        Some(format!("http://{hub_addr}")),
        Some(hub_tok.clone()),
    )
    .unwrap();
    let mut ev_rx = ws_state.event_tx.subscribe();
    let _ = dispatch_ipc(&ws_state, "app:bootstrap", &[]).await.unwrap();
    let snap_a = dispatch_ipc(&ws_state, "timeline:open", &[json!(hub_heavy_1)]).await.unwrap();
    let after_a = snap_a["latest_seq"].as_u64().unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Ok(env) = ev_rx.recv().await {
            if env.name == "server:sync" && env.payload["sessionId"] == hub_heavy_1 && env.payload["state"] == "live" {
                break;
            }
        }
    })
    .await
    .unwrap();

    // Receive live WS event while viewing Chat A
    let _ = hub_store
        .append_event(
            &hub_heavy_1,
            Event {
                event_type: "assistant_text".into(),
                text: Some("Live event while viewing A".into()),
                ..Default::default()
            },
            8192,
        )
        .unwrap();
    let mut live_seq = after_a;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Ok(env) = ev_rx.recv().await {
            if env.name == "server:event" && env.payload["event"]["session_id"] == hub_heavy_1 {
                live_seq = env.payload["event"]["seq"].as_u64().unwrap_or(live_seq);
                if live_seq > after_a {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();

    // Switch A -> B -> A; parked stream promotes instantaneously with zero `syncing` flash
    let _ = dispatch_ipc(&ws_state, "timeline:unsubscribe", &[json!(hub_heavy_1)]).await.unwrap();
    let _ = dispatch_ipc(&ws_state, "timeline:open", &[json!(hub_heavy_2)]).await.unwrap();
    let _ = dispatch_ipc(&ws_state, "timeline:unsubscribe", &[json!(hub_heavy_2)]).await.unwrap();
    while ev_rx.try_recv().is_ok() {}
    let t_reopen = Instant::now();
    let _ = dispatch_ipc(&ws_state, "timeline:subscribe", &[json!(hub_heavy_1), json!(live_seq)]).await.unwrap();
    let mut saw_syncing_flash = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Ok(env) = ev_rx.recv().await {
            if env.name == "server:sync" && env.payload["sessionId"] == hub_heavy_1 {
                if env.payload["state"] == "syncing" {
                    saw_syncing_flash = true;
                }
                if env.payload["state"] == "live" {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(!saw_syncing_flash, "parked warm stream reopen must never flash syncing");
    assert!(t_reopen.elapsed() < Duration::from_millis(200), "warm reopen must be near-instant");
    let cached_a = ws_state
        .get_cached_timeline(&ws_state.active_profile_id(), &hub_heavy_1)
        .expect("live WS event must keep timeline_cache intact");
    assert!(cached_a["latest_seq"].as_u64().unwrap_or(0) >= live_seq);

    // Assertion F: Burst of 20 real session_summary broadcasts coalesces into <= 4 SSE frames
    tokio::time::sleep(Duration::from_millis(100)).await;
    while ev_rx.try_recv().is_ok() {}
    for i in 0..20 {
        let _ = hub_store.patch_session(&hub_heavy_2, &json!({ "title": format!("Burst Title {i}") }));
    }
    tokio::time::sleep(Duration::from_millis(260)).await;
    let sse_count = Arc::new(AtomicUsize::new(0));
    let mut saw_final_title = false;
    while let Ok(env) = ev_rx.try_recv() {
        if env.name == "server:sessions" {
            sse_count.fetch_add(1, Ordering::SeqCst);
            if env.payload["sessions"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s["title"] == "Burst Title 19"))
            {
                saw_final_title = true;
            }
        }
    }
    let bursts = sse_count.load(Ordering::SeqCst);
    assert!(saw_final_title, "coalesced server:sessions must deliver the final session summary");
    assert!(
        (1..=4).contains(&bursts),
        "20 rapid session_summary pushes must coalesce into 1..=4 SSE frames, got {bursts}"
    );

    // Assertion G: ETag 304 on repeated `sessions:list` saves 100% of body wire bytes
    let etag_dir = tempfile::tempdir().unwrap();
    let etag_state = DesktopHostState::new(
        etag_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-tok-etag".into(),
        Some(proxy_url.clone()),
        Some(hub_tok.clone()),
    )
    .unwrap();
    http_log.lock().clear();
    let list1 = dispatch_ipc(&etag_state, "sessions:list", &[]).await.unwrap();
    let list2 = dispatch_ipc(&etag_state, "sessions:list", &[]).await.unwrap();
    assert_eq!(list1, list2);
    let etag_reqs = http_log.lock().clone();
    assert_eq!(etag_reqs.len(), 2);
    assert_eq!(etag_reqs[0].method, "GET");
    assert!(
        etag_reqs[0]
            .accept_encoding
            .as_deref()
            .unwrap_or("")
            .contains("gzip"),
        "desktop host must request gzip compression on HTTP requests"
    );
    assert_eq!(etag_reqs[0].status, 200);
    assert!(
        etag_reqs[1].if_none_match.is_some(),
        "second request must send If-None-Match from cached ETag"
    );
    assert_eq!(etag_reqs[1].status, 304);
    assert_eq!(etag_reqs[1].wire_bytes, 0);

    // Assertion H: Legacy non-skeleton server tool outputs > 12,000 chars are compacted before IPC,
    // while diff/patch change signals remain intact.
    let big_plain = "x".repeat(25_000);
    let big_diff = format!("diff --git a/f.rs b/f.rs\n@@ -1 +1 @@\n+{}\n", "y".repeat(25_000));
    let plain_c = big_plain.clone();
    let diff_c = big_diff.clone();
    let legacy_app = Router::new()
        .route("/api/health", get(|| async { Json(json!({ "ok": true, "version": "1.0.0", "capabilities": {} })) }))
        .route(
            "/api/sessions/:sid",
            get(move || {
                let p = plain_c.clone();
                let d = diff_c.clone();
                async move {
                    Json(json!({
                        "session": { "id": "s-legacy", "title": "Legacy", "backend": "claude" },
                        "events": [
                            { "id": "e1", "seq": 1, "session_id": "s-legacy", "type": "tool_finished", "output": p },
                            { "id": "e2", "seq": 2, "session_id": "s-legacy", "type": "tool_finished", "output": d }
                        ],
                        "queued_turns": [],
                        "latest_seq": 2
                    }))
                }
            }),
        );
    let legacy_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let legacy_addr = legacy_l.local_addr().unwrap();
    let legacy_srv = tokio::spawn(async move {
        let _ = axum::serve(legacy_l, legacy_app).await;
    });
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_state = DesktopHostState::new(
        legacy_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-tok-legacy".into(),
        Some(format!("http://{legacy_addr}")),
        Some("legacy-tok".into()),
    )
    .unwrap();
    let _ = dispatch_ipc(&legacy_state, "app:bootstrap", &[]).await.unwrap();
    let legacy_snap = dispatch_ipc(&legacy_state, "timeline:open", &[json!("s-legacy")])
        .await
        .unwrap();
    let legacy_evs = legacy_snap["events"].as_array().unwrap();
    let out1 = legacy_evs[0]["output"].as_str().unwrap();
    let out2 = legacy_evs[1]["output"].as_str().unwrap();
    assert!(out1.len() < 13_000 && out1.contains("[AgentsDock omitted 13000 characters from this tool output]"));
    assert_eq!(out2.len(), big_diff.len(), "change-signal diff outputs must not be truncated");

    legacy_state.shutdown();
    legacy_srv.abort();
    etag_state.shutdown();
    ws_state.shutdown();
    proxy_srv.abort();
    hub_srv.abort();
    rem_srv.abort();
}

#[tokio::test]
async fn mirror_sync_parallelizes_remote_switch_ws_open_reconcile_and_compacts_cached_older_pages() {
    use axum::extract::ws::{Message as AxWsMsg, WebSocketUpgrade};
    use axum::extract::{Path as AxPath, RawQuery};

    const SIM_RTT_MS: u64 = 120;
    let hub_tok = "hub-par-token-0123456789abcdef01234".to_string();
    let rem_tok = "rem-par-token-0123456789abcdef01234".to_string();

    // 1. Real remote server with a 60-turn heavy chat (180 events > TIMELINE_TAIL_LIMIT=120)
    let rem_dir = tempfile::tempdir().unwrap();
    let rem_store = Arc::new(
        ServerStore::open(
            rem_dir.path().join("rem.sqlite3").to_str().unwrap(),
            "ident-par-remote".into(),
            rem_tok.clone(),
        )
        .unwrap(),
    );
    let heavy_sid = seed_heavy_chat(&rem_store, "Heavy Parallel Chat", 60, 16 * 1024);
    let rem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rem_addr = rem_listener.local_addr().unwrap();
    let rem_app = build_router(rem_store.clone());
    let rem_srv = tokio::spawn(async move {
        let _ = axum::serve(rem_listener, rem_app).await;
    });

    // 2. Real Hub proxying that remote
    let hub_dir = tempfile::tempdir().unwrap();
    let hub_store = Arc::new(
        ServerStore::open(
            hub_dir.path().join("hub.sqlite3").to_str().unwrap(),
            "ident-par-hub".into(),
            hub_tok.clone(),
        )
        .unwrap(),
    );
    let hub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_listener.local_addr().unwrap();
    let hub_app = build_router(hub_store.clone());
    let hub_srv = tokio::spawn(async move {
        let _ = axum::serve(hub_listener, hub_app).await;
    });

    let setup_client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reg: Value = setup_client
        .post(format!("http://{hub_addr}/api/admin/remote-servers"))
        .header("X-AgentsDock-Token", &hub_tok)
        .json(&json!({
            "name": "Slow Remote GPU",
            "ssh_host": format!("http://{rem_addr}"),
            "install_dir": "~/.agentsdock-server",
            "remote_port": rem_addr.port(),
            "token": rem_tok,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let remote_id = reg["id"]
        .as_str()
        .or_else(|| reg["server"]["id"].as_str())
        .unwrap()
        .to_string();

    // 3. Wrap Hub in measuring proxy with 120ms simulated RTT per HTTP request
    let (proxy_url, http_log, proxy_srv) =
        spawn_measuring_proxy(format!("http://{hub_addr}"), SIM_RTT_MS).await;

    let user_dir = tempfile::tempdir().unwrap();
    let ren_dir = tempfile::tempdir().unwrap();
    let state = DesktopHostState::new(
        user_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-par".into(),
        Some(proxy_url.clone()),
        Some(hub_tok.clone()),
    )
    .unwrap();
    let boot = dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    let remote_pid = boot["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["serverUrl"].as_str().unwrap_or("").contains(&format!("/api/remote/{remote_id}")))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Assertion 1: `servers:switch` to `/api/remote/*` runs `/api/health` in parallel with
    // sessions/jobs/folders/catalog (1 RTT instead of 2 serial RTTs).
    http_log.lock().clear();
    let t_sw = Instant::now();
    let _sw = dispatch_ipc(&state, "servers:switch", &[json!(remote_pid)]).await.unwrap();
    let sw_elapsed = t_sw.elapsed();
    let sw_reqs = http_log.lock().clone();
    assert!(
        sw_reqs.iter().any(|r| r.path_and_query.ends_with("/api/health")),
        "expected /api/health during remote switch"
    );
    assert!(
        sw_reqs.iter().any(|r| r.path_and_query.ends_with("/api/sessions?summary=true")),
        "expected /api/sessions?summary=true during remote switch"
    );
    assert!(
        sw_elapsed < Duration::from_millis(SIM_RTT_MS * 2 - 20),
        "remote servers:switch must overlap /api/health with bootstrap batch (< {}ms), took {:?}",
        SIM_RTT_MS * 2 - 20,
        sw_elapsed
    );

    // Assertion 2: `timeline:older` sends `compact=true&skeleton=true`, strips historical
    // tool_finished events, and persists the prepended page into `timeline_cache` (across restart).
    http_log.lock().clear();
    let snap = dispatch_ipc(&state, "timeline:open", &[json!(heavy_sid)]).await.unwrap();
    let tail_events = snap["events"].as_array().unwrap();
    assert_eq!(tail_events.len(), 120);
    assert_eq!(snap["hasMoreEvents"], true);
    let before_seq = snap["nextTimelineBefore"].as_u64().unwrap();
    assert_eq!(before_seq, 61);

    http_log.lock().clear();
    let older = dispatch_ipc(&state, "timeline:older", &[json!(heavy_sid), json!(before_seq), json!(480)])
        .await
        .unwrap();
    let older_reqs = http_log.lock().clone();
    let older_req = older_reqs
        .iter()
        .find(|r| r.path_and_query.contains(&format!("/api/sessions/{heavy_sid}?")))
        .expect("expected GET /api/sessions/:id for timeline:older");
    assert!(
        older_req.path_and_query.contains("compact=true"),
        "timeline:older must request compact=true, got {}",
        older_req.path_and_query
    );
    assert!(
        older_req.path_and_query.contains("limit=240"),
        "timeline:older compact page must clamp limit=480 to 240, got {}",
        older_req.path_and_query
    );
    assert!(
        older_req.path_and_query.contains("skeleton=true"),
        "timeline:older must request skeleton=true, got {}",
        older_req.path_and_query
    );
    let older_events = older["events"].as_array().unwrap();
    assert_eq!(older_events.len(), 40, "60 older events = 20 turns x (user_message + assistant_text), omitting 20 tool_finished");
    assert!(
        older_events.iter().all(|e| e["type"] != "tool_finished"),
        "compact=true older page must omit tool_finished events"
    );
    assert_eq!(older["hasMoreEvents"], false);

    // Prepend must be persisted in RAM and SQLite disk cache across restart.
    let cached_now = dispatch_ipc(&state, "timeline:cached", &[json!(heavy_sid)]).await.unwrap();
    assert_eq!(cached_now["events"].as_array().map(Vec::len), Some(160));
    assert_eq!(cached_now["events"][0]["seq"], 1);
    assert_eq!(cached_now["hasMoreEvents"], false);
    assert!(cached_now["nextTimelineBefore"].is_null());

    state.shutdown();
    let restarted = DesktopHostState::new(
        user_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-par-2".into(),
        None,
        None,
    )
    .unwrap();
    let cached_disk = dispatch_ipc(&restarted, "timeline:cached", &[json!(heavy_sid)]).await.unwrap();
    assert_eq!(
        cached_disk["events"].as_array().map(Vec::len),
        Some(160),
        "prepended compact older page must persist across restart"
    );
    assert_eq!(cached_disk["hasMoreEvents"], false);
    restarted.shutdown();

    // Assertion 3: Parallel WS + HTTP on BOTH cold `timeline:open` AND warm `timeline:subscribe`
    // with lag > 20 (60 events) against a simulated-RTT HTTP+WS server (< 2 RTTs each).
    let delay_events = Arc::new(Mutex::new((1u64..=10).map(|seq| json!({
        "id": format!("e-{seq}"),
        "seq": seq,
        "session_id": "s-delay",
        "type": "assistant_text",
        "text": format!("msg {seq}"),
    })).collect::<Vec<Value>>()));
    let ws_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (live_tx, _) = tokio::sync::broadcast::channel::<Value>(32);

    let ev_http = delay_events.clone();
    let ev_sess = delay_events.clone();
    let ws_q_log = ws_queries.clone();
    let ws_live_tx = live_tx.clone();
    let delay_app = Router::new()
        .route("/api/health", get(|| async {
            Json(json!({ "ok": true, "version": "2.0.0", "server_identity": "ident-delay", "capabilities": { "skeleton_events_v1": { "available": true } } }))
        }))
        .route("/api/sessions", get(move || {
            let evs = ev_sess.clone();
            async move {
                let latest = evs.lock().last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
                Json(json!({
                    "sessions": [{
                        "id": "s-delay",
                        "title": "Delayed Chat",
                        "backend": "codex",
                        "latest_event_seq": latest,
                        "history_revision": 0,
                        "running": false,
                    }]
                }))
            }
        }))
        .route("/api/sessions/:sid", get(move |AxPath(_sid): AxPath<String>, RawQuery(q): RawQuery| {
            let evs = ev_http.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(SIM_RTT_MS)).await;
                let qs = q.unwrap_or_default();
                let after = qs.split('&').find_map(|p| p.strip_prefix("after=")).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                let all = evs.lock().clone();
                let latest = all.last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
                let slice: Vec<Value> = if after > 0 {
                    all.into_iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > after).collect()
                } else {
                    all
                };
                Json(json!({
                    "session": { "id": "s-delay", "title": "Delayed Chat", "backend": "codex", "latest_event_seq": latest, "history_revision": 0, "running": false },
                    "events": slice,
                    "queued_turns": [],
                    "latest_seq": latest,
                    "has_more": false,
                    "events_omitted_after": 0,
                }))
            }
        }))
        .route("/api/sessions/:sid/events", get(move |RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
            let ws_q_log = ws_q_log.clone();
            let live_tx = ws_live_tx.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(SIM_RTT_MS)).await;
                ws_q_log.lock().push(q.unwrap_or_default());
                ws.protocols(["agentsdock-events-v1"]).on_upgrade(move |mut socket| async move {
                    let mut rx = live_tx.subscribe();
                    while let Ok(ev) = rx.recv().await {
                        if socket.send(AxWsMsg::Text(ev.to_string())).await.is_err() {
                            break;
                        }
                    }
                })
            }
        }));
    let delay_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let delay_addr = delay_l.local_addr().unwrap();
    let delay_srv = tokio::spawn(async move {
        let _ = axum::serve(delay_l, delay_app).await;
    });

    let delay_dir = tempfile::tempdir().unwrap();
    let delay_state = DesktopHostState::new(
        delay_dir.path().to_path_buf(),
        ren_dir.path().to_path_buf(),
        "bridge-delay".into(),
        Some(format!("http://{delay_addr}")),
        Some("delay-tok".into()),
    )
    .unwrap();
    let mut ev_rx = delay_state.event_tx.subscribe();
    let _ = dispatch_ipc(&delay_state, "app:bootstrap", &[]).await.unwrap();

    // 3a. Cold `timeline:open` overlaps HTTP (120ms) and WS (120ms) -> live in ~1 RTT (< 220ms)
    while ev_rx.try_recv().is_ok() {}
    let t_open = Instant::now();
    let open_snap = dispatch_ipc(&delay_state, "timeline:open", &[json!("s-delay")]).await.unwrap();
    assert_eq!(open_snap["latest_seq"], 10);
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Ok(env) = ev_rx.recv().await {
            if env.name == "server:sync" && env.payload["sessionId"] == "s-delay" && env.payload["state"] == "live" {
                break;
            }
        }
    })
    .await
    .unwrap();
    let open_live_elapsed = t_open.elapsed();
    assert!(
        open_live_elapsed < Duration::from_millis(SIM_RTT_MS * 2 - 20),
        "cold timeline:open must overlap HTTP and WS handshakes (< {}ms), took {:?}",
        SIM_RTT_MS * 2 - 20,
        open_live_elapsed
    );
    assert!(
        ws_queries.lock().last().is_some_and(|q| q.contains("after=10")),
        "parallel cold open WS must start at known_latest_seq=10, got {:?}",
        ws_queries.lock()
    );

    // Confirm live event 11 arrives immediately over the preconnected WS
    let _ = live_tx.send(json!({ "id": "e-11", "seq": 11, "session_id": "s-delay", "type": "assistant_text", "text": "live 11" }));
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Ok(env) = ev_rx.recv().await {
            if env.name == "server:event" && env.payload["event"]["seq"] == 11 {
                break;
            }
        }
    })
    .await
    .unwrap();

    // 3b. Warm `timeline:subscribe` with 60-event lag (> old cap 20) overlaps HTTP delta and WS at after=70
    delay_state.unsubscribe_session_ws("s-delay");
    {
        let mut evs = delay_events.lock();
        for seq in 11..=70u64 {
            evs.push(json!({ "id": format!("e-{seq}"), "seq": seq, "session_id": "s-delay", "type": "assistant_text", "text": format!("lag {seq}") }));
        }
    }
    let _ = dispatch_ipc(&delay_state, "sessions:list", &[]).await.unwrap();
    ws_queries.lock().clear();
    while ev_rx.try_recv().is_ok() {}
    let t_sub = Instant::now();
    let _ = dispatch_ipc(&delay_state, "timeline:subscribe", &[json!("s-delay"), json!(10)]).await.unwrap();
    let mut saw_merge = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Ok(env) = ev_rx.recv().await {
            if env.name == "server:timeline" && env.payload["sessionId"] == "s-delay" && env.payload["mode"] == "merge" {
                saw_merge = true;
            }
            if env.name == "server:sync" && env.payload["sessionId"] == "s-delay" && env.payload["state"] == "live" {
                break;
            }
        }
    })
    .await
    .unwrap();
    let sub_elapsed = t_sub.elapsed();
    assert!(saw_merge, "expected HTTP delta merge during warm subscribe");
    assert!(
        sub_elapsed < Duration::from_millis(SIM_RTT_MS * 2 - 20),
        "warm timeline:subscribe with 60-event lag must overlap HTTP delta and WS (< {}ms), took {:?}",
        SIM_RTT_MS * 2 - 20,
        sub_elapsed
    );
    assert!(
        ws_queries.lock().last().is_some_and(|q| q.contains("after=70")),
        "parallel warm subscribe WS must start at known_latest_seq=70 (not stale 10), got {:?}",
        ws_queries.lock()
    );

    delay_state.shutdown();
    delay_srv.abort();
    proxy_srv.abort();
    hub_srv.abort();
    rem_srv.abort();
}
