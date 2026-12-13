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
        ServerStore::open_isolated(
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
        ServerStore::open_isolated(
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

    // A renderer behind the parked stream must receive only the missing rows.
    dispatch_ipc(&ws_state, "timeline:unsubscribe", &[json!(hub_heavy_1)]).await.unwrap();
    dispatch_ipc(&ws_state, "timeline:subscribe", &[json!(hub_heavy_1), json!(after_a)]).await.unwrap();
    let page = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let env = ev_rx.recv().await.unwrap();
            if env.name == "server:timeline" && env.payload["sessionId"] == hub_heavy_1 {
                break env.payload;
            }
        }
    }).await.unwrap();
    let events = page["snapshot"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "after={after_a} first={} latest={live_seq}", events[0]["seq"]);
    assert_eq!(events[0]["seq"], live_seq);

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
        ServerStore::open_isolated(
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
        ServerStore::open_isolated(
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

    // Assertion 2: `timeline:older` sends `visible=true&skeleton=true` (never `compact=true`) so
    // native reasoning, tool traces, and checkpoints are preserved, and persists the prepended
    // page into `timeline_cache` (across restart).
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
        !older_req.path_and_query.contains("compact=true"),
        "timeline:older must NOT request compact=true (which drops reasoning/tools/checkpoints), got {}",
        older_req.path_and_query
    );
    assert!(
        older_req.path_and_query.contains("visible=true"),
        "timeline:older must request visible=true, got {}",
        older_req.path_and_query
    );
    assert!(
        older_req.path_and_query.contains("limit=240"),
        "timeline:older page must clamp limit=480 to 240, got {}",
        older_req.path_and_query
    );
    assert!(
        older_req.path_and_query.contains("skeleton=true"),
        "timeline:older must request skeleton=true, got {}",
        older_req.path_and_query
    );
    let older_events = older["events"].as_array().unwrap();
    assert_eq!(older_events.len(), 60, "60 older events = 20 turns x (user_message + tool_finished + assistant_text)");
    assert!(
        older_events.iter().any(|e| e["type"] == "tool_finished"),
        "visible+skeleton older page must retain tool_finished trace entries"
    );
    assert_eq!(older["hasMoreEvents"], false);

    // Prepend must be persisted in RAM and SQLite disk cache across restart.
    let cached_now = dispatch_ipc(&state, "timeline:cached", &[json!(heavy_sid)]).await.unwrap();
    assert_eq!(cached_now["events"].as_array().map(Vec::len), Some(180));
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
        Some(180),
        "prepended visible+skeleton older page must persist across restart"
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

#[tokio::test]
async fn adversarial_regressions_older_reasoning_hung_ws_profile_pinning_stale_http_and_queue_reorder() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1. R1-02: older paging retains reasoning, tool_finished, code_diff, turn_checkpoint across cold open, older page, and cache reload.
    let dir = tempfile::tempdir().unwrap();
    let tok = "tok-r1";
    let store = Arc::new(
        ServerStore::open_isolated(dir.path().join("s.sqlite3").to_str().unwrap(), "S".into(), tok.into()).unwrap(),
    );
    let sess = store.create_session(None, "Reasoning Chat".into(), Backend::Codex, None, None, None, None).unwrap();
    let sid = sess.id.clone();
    // Seed 1 early turn with reasoning + tool + code_diff + turn_checkpoint, then 130 later events so early turn is in older page.
    let _ = store.append_event(&sid, Event { event_type: "user_message".into(), text: Some("u0".into()), ..Default::default() }, 4096);
    let _ = store.append_event(&sid, Event { event_type: "turn_checkpoint".into(), text: Some("ckpt-0".into()), ..Default::default() }, 4096);
    let _ = store.append_event(&sid, Event { event_type: "reasoning".into(), text: Some("native thinking".into()), ..Default::default() }, 4096);
    let _ = store.append_event(&sid, Event { event_type: "tool_finished".into(), tool_name: Some("bash".into()), output: Some("x".repeat(20_000)), ..Default::default() }, 4096);
    let _ = store.append_event(&sid, Event { event_type: "code_diff".into(), text: Some("+line".into()), ..Default::default() }, 4096);
    let _ = store.append_event(&sid, Event { event_type: "assistant_text".into(), text: Some("a0".into()), ..Default::default() }, 4096);
    for i in 1..=130 {
        let _ = store.append_event(&sid, Event { event_type: "assistant_text".into(), text: Some(format!("later {i}")), ..Default::default() }, 4096);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(store.clone());
    let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

    let udir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let state = DesktopHostState::new(
        udir.path().to_path_buf(),
        rdir.path().to_path_buf(),
        "bt".into(),
        Some(format!("http://{addr}")),
        Some(tok.into()),
    ).unwrap();
    let _ = dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    let open = dispatch_ipc(&state, "timeline:open", &[json!(sid)]).await.unwrap();
    let before = open["nextTimelineBefore"].as_u64().unwrap();
    let older = dispatch_ipc(&state, "timeline:older", &[json!(sid), json!(before), json!(120)]).await.unwrap();
    let older_types: Vec<&str> = older["events"].as_array().unwrap().iter().filter_map(|e| e["type"].as_str()).collect();
    assert!(older_types.contains(&"reasoning"), "older page must preserve reasoning: {older_types:?}");
    assert!(older_types.contains(&"tool_finished"), "older page must preserve tool_finished: {older_types:?}");
    assert!(older_types.contains(&"code_diff"), "older page must preserve code_diff: {older_types:?}");
    assert!(older_types.contains(&"turn_checkpoint"), "older page must preserve turn_checkpoint: {older_types:?}");

    // 2. R1-10: late HTTP delta (seq 100, running=true) must NOT overwrite newer WS turn_finished (seq 101, running=false).
    let pid = state.active_profile_id();
    state.set_cached_timeline(&pid, "s-stale", json!({
        "session": { "id": "s-stale", "running": true, "history_revision": 1 },
        "events": [{ "id": "e100", "seq": 100, "type": "turn_started" }],
        "latest_seq": 100,
    }));
    state.append_cached_timeline_event(
        &pid,
        "s-stale",
        &json!({ "id": "e101", "seq": 101, "type": "turn_finished" }),
        false,
    );
    assert_eq!(state.get_cached_timeline(&pid, "s-stale").unwrap()["session"]["running"], false);
    state.merge_cached_timeline(
        &pid,
        "s-stale",
        100,
        &json!({
            "session": { "id": "s-stale", "running": true, "history_revision": 1 },
            "events": [],
            "latest_seq": 100,
        }),
    );
    assert_eq!(
        state.get_cached_timeline(&pid, "s-stale").unwrap()["session"]["running"],
        false,
        "late empty HTTP delta at seq 100 must not revert running=false from WS seq 101"
    );

    // 3. R1-21: turn_queue_reordered with `queued_ids` (no `positions`) updates cached queuedTurns order.
    state.set_cached_timeline(&pid, "s-q", json!({
        "session": { "id": "s-q", "running": true },
        "events": [],
        "latest_seq": 10,
        "queuedAsOfSeq": 10,
        "queuedTurns": [
            { "queued_id": "a", "position": 0, "prompt": "first" },
            { "queued_id": "b", "position": 1, "prompt": "second" }
        ]
    }));
    state.append_cached_timeline_event(
        &pid,
        "s-q",
        &json!({ "id": "e11", "seq": 11, "type": "turn_queue_reordered", "queued_ids": ["b", "a"] }),
        false,
    );
    let cached_q = state.get_cached_timeline(&pid, "s-q").unwrap();
    let reordered_ids: Vec<&str> = cached_q["queuedTurns"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["queued_id"].as_str())
        .collect();
    assert_eq!(reordered_ids, vec!["b", "a"], "queued_ids-only reorder event must reorder cached queuedTurns");
    state.shutdown();
    srv.abort();

    // 4. R1-04: hung WS upgrade (accepts TCP, never replies) must NOT block `timeline:open`.
    let hung_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_addr = hung_listener.local_addr().unwrap();
    let hung_srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = hung_listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = match sock.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    _ => return,
                };
                let head = String::from_utf8_lossy(&buf[..n]);
                if head.contains("Upgrade: websocket") || head.contains("upgrade: websocket") {
                    // Accept socket and never respond to WS Upgrade.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return;
                }
                let body = if head.starts_with("GET /api/health") {
                    r#"{"ok":true,"server_identity":"srv_hung","capabilities":{"timeline_skeleton_v1":true}}"#.to_string()
                } else if head.starts_with("GET /api/sessions?") {
                    r#"{"sessions":[{"id":"s-hung","title":"Hung WS","backend":"codex","latest_event_seq":5,"history_revision":1}]}"#.to_string()
                } else if head.starts_with("GET /api/sessions/s-hung") {
                    r#"{"session":{"id":"s-hung","title":"Hung WS","backend":"codex","latest_event_seq":5,"history_revision":1},"events":[{"id":"e5","seq":5,"type":"assistant_text","text":"hello"}],"latest_seq":5,"has_more":false}"#.to_string()
                } else {
                    "{}".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    let udir_h = tempfile::tempdir().unwrap();
    let rdir_h = tempfile::tempdir().unwrap();
    let hung_state = DesktopHostState::new(
        udir_h.path().to_path_buf(),
        rdir_h.path().to_path_buf(),
        "bt-h".into(),
        Some(format!("http://{hung_addr}")),
        Some("tok".into()),
    ).unwrap();
    let _ = dispatch_ipc(&hung_state, "sessions:list", &[]).await.unwrap();
    let t0 = Instant::now();
    let opened = tokio::time::timeout(
        Duration::from_secs(3),
        dispatch_ipc(&hung_state, "timeline:open", &[json!("s-hung")]),
    )
    .await
    .expect("timeline:open must not hang when WS upgrade never responds")
    .unwrap();
    assert_eq!(opened["events"][0]["text"], "hello");
    assert!(t0.elapsed() < Duration::from_secs(2), "timeline:open took too long: {:?}", t0.elapsed());
    hung_state.shutdown();
    hung_srv.abort();

    // 5. R1-05 & R1-08: slow DELETE on profile A while switching to B (same sid) must NOT touch B,
    // and 404 `remote_not_found` must NOT delete cache or return true (while 404 `Session not found` does).
    let del_gate = Arc::new(tokio::sync::Notify::new());
    let del_gate_a = Arc::clone(&del_gate);
    let srv_a_app = axum::Router::new()
        .route("/api/health", axum::routing::get(|| async { axum::Json(json!({"ok":true,"server_identity":"srv_A"})) }))
        .route("/api/sessions", axum::routing::get(|| async {
            axum::Json(json!({"sessions":[{"id":"shared-sid","title":"A Chat","backend":"codex"}]}))
        }))
        .route("/api/sessions/shared-sid", axum::routing::delete(move || {
            let g = Arc::clone(&del_gate_a);
            async move {
                g.notified().await;
                axum::Json(json!({"deleted": true}))
            }
        }))
        .route("/api/sessions/ghost-sid", axum::routing::delete(|| async {
            (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"detail": "Session not found"})))
        }))
        .route("/api/sessions/bad-route-sid", axum::routing::delete(|| async {
            (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"detail": {"code": "remote_not_found", "remote_id": "gone"}})))
        }));
    let srv_b_app = axum::Router::new()
        .route("/api/health", axum::routing::get(|| async { axum::Json(json!({"ok":true,"server_identity":"srv_B"})) }))
        .route("/api/sessions", axum::routing::get(|| async {
            axum::Json(json!({"sessions":[{"id":"shared-sid","title":"B Chat","backend":"codex"}]}))
        }));
    let lis_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = lis_a.local_addr().unwrap();
    let task_a = tokio::spawn(async move { let _ = axum::serve(lis_a, srv_a_app).await; });
    let lis_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = lis_b.local_addr().unwrap();
    let task_b = tokio::spawn(async move { let _ = axum::serve(lis_b, srv_b_app).await; });

    let udir_ab = tempfile::tempdir().unwrap();
    let rdir_ab = tempfile::tempdir().unwrap();
    let ab_state = DesktopHostState::new(
        udir_ab.path().to_path_buf(),
        rdir_ab.path().to_path_buf(),
        "bt-ab".into(),
        Some(format!("http://{addr_a}")),
        Some("tok-a".into()),
    ).unwrap();
    let pid_a = ab_state.active_profile_id();
    let prof_b = dispatch_ipc(&ab_state, "servers:update", &[Value::Null, json!({
        "name": "Server B",
        "serverUrl": format!("http://{addr_b}"),
        "accessToken": "tok-b"
    })]).await.unwrap();
    let pid_b = prof_b["id"].as_str().or_else(|| prof_b["profile"]["id"].as_str()).unwrap().to_string();
    // Seed sessions on B, then switch back to A and seed A.
    let _ = dispatch_ipc(&ab_state, "servers:switch", &[json!(pid_b)]).await.unwrap();
    let _ = dispatch_ipc(&ab_state, "sessions:list", &[]).await.unwrap();
    let _ = dispatch_ipc(&ab_state, "servers:switch", &[json!(pid_a)]).await.unwrap();
    let _ = dispatch_ipc(&ab_state, "sessions:list", &[]).await.unwrap();

    // R1-08: `remote_not_found` 404 errors and preserves cache; `Session not found` 404 returns true.
    ab_state.set_cached_timeline(&pid_a, "bad-route-sid", json!({"session":{"id":"bad-route-sid"},"events":[]}));
    assert!(dispatch_ipc(&ab_state, "sessions:remove", &[json!("bad-route-sid")]).await.is_err());
    assert!(ab_state.get_cached_timeline(&pid_a, "bad-route-sid").is_some(), "remote_not_found 404 must keep cache");
    assert_eq!(dispatch_ipc(&ab_state, "sessions:remove", &[json!("ghost-sid")]).await.unwrap(), json!(true));

    // R1-05: Start slow DELETE on A, switch to B before DELETE resolves -> A cleaned, B untouched!
    let ab_clone = Arc::clone(&ab_state);
    let del_fut = tokio::spawn(async move {
        dispatch_ipc(&ab_clone, "sessions:remove", &[json!("shared-sid")]).await
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = dispatch_ipc(&ab_state, "servers:switch", &[json!(pid_b)]).await.unwrap();
    let _ = dispatch_ipc(&ab_state, "sessions:list", &[]).await.unwrap();
    del_gate.notify_one();
    assert_eq!(del_fut.await.unwrap().unwrap(), json!(true));
    assert!(
        ab_state.get_runtime_sessions(&pid_b).iter().any(|s| s["id"] == "shared-sid"),
        "Profile B's session with same ID must survive slow DELETE on Profile A"
    );
    assert!(
        ab_state.get_runtime_sessions(&pid_a).iter().all(|s| s["id"] != "shared-sid"),
        "Profile A's deleted session must be removed from Profile A's runtime"
    );

    // 6. R1-03: preconnected WS for profile A must be dropped if profile switches to B before
    // `timeline:open` completes (never canceling B's subscription or writing A events under B).
    let open_gate = Arc::new(tokio::sync::Notify::new());
    let open_gate_a = Arc::clone(&open_gate);
    let srv_a_ws = axum::Router::new()
        .route("/api/health", axum::routing::get(|| async { axum::Json(json!({"ok":true,"server_identity":"srv_WS_A"})) }))
        .route("/api/sessions", axum::routing::get(|| async {
            axum::Json(json!({"sessions":[{"id":"same-sid","title":"A WS","backend":"codex","latest_event_seq":5,"history_revision":1}]}))
        }))
        .route("/api/sessions/same-sid", axum::routing::get(move || {
            let g = Arc::clone(&open_gate_a);
            async move {
                g.notified().await;
                axum::Json(json!({
                    "session": {"id":"same-sid","title":"A WS","backend":"codex","latest_event_seq":5,"history_revision":1},
                    "events": [{"id":"a5","seq":5,"type":"assistant_text","text":"from A"}],
                    "latest_seq": 5,
                    "has_more": false
                }))
            }
        }))
        .route("/api/sessions/same-sid/events", axum::routing::get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
            ws.protocols(["agentsdock-events-v1"]).on_upgrade(|mut sock| async move {
                use axum::extract::ws::Message;
                let _ = sock.send(Message::Text(json!({
                    "type": "event",
                    "event": {"id":"a6","seq":6,"session_id":"same-sid","type":"assistant_text","text":"LEAKED_FROM_A"}
                }).to_string())).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            })
        }));
    let srv_b_ws = axum::Router::new()
        .route("/api/health", axum::routing::get(|| async { axum::Json(json!({"ok":true,"server_identity":"srv_WS_B"})) }))
        .route("/api/sessions", axum::routing::get(|| async {
            axum::Json(json!({"sessions":[{"id":"same-sid","title":"B WS","backend":"codex","latest_event_seq":1,"history_revision":1}]}))
        }))
        .route("/api/sessions/same-sid", axum::routing::get(|| async {
            axum::Json(json!({
                "session": {"id":"same-sid","title":"B WS","backend":"codex","latest_event_seq":1,"history_revision":1},
                "events": [{"id":"b1","seq":1,"type":"assistant_text","text":"from B"}],
                "latest_seq": 1,
                "has_more": false
            }))
        }))
        .route("/api/sessions/same-sid/events", axum::routing::get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
            ws.protocols(["agentsdock-events-v1"]).on_upgrade(|mut sock| async move {
                use axum::extract::ws::Message;
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = sock.send(Message::Text(json!({
                    "type": "event",
                    "event": {"id":"b2","seq":2,"session_id":"same-sid","type":"assistant_text","text":"from B live"}
                }).to_string())).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            })
        }));
    let la_ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let aa_ws = la_ws.local_addr().unwrap();
    let ta_ws = tokio::spawn(async move { let _ = axum::serve(la_ws, srv_a_ws).await; });
    let lb_ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ab_ws = lb_ws.local_addr().unwrap();
    let tb_ws = tokio::spawn(async move { let _ = axum::serve(lb_ws, srv_b_ws).await; });

    let udir_ws = tempfile::tempdir().unwrap();
    let rdir_ws = tempfile::tempdir().unwrap();
    let ws_state = DesktopHostState::new(
        udir_ws.path().to_path_buf(),
        rdir_ws.path().to_path_buf(),
        "bt-ws".into(),
        Some(format!("http://{aa_ws}")),
        Some("tok-a".into()),
    ).unwrap();
    let mut ws_ev_rx = ws_state.event_tx.subscribe();
    let pid_ws_a = ws_state.active_profile_id();
    let prof_ws_b = dispatch_ipc(&ws_state, "servers:update", &[Value::Null, json!({
        "name": "WS B",
        "serverUrl": format!("http://{ab_ws}"),
        "accessToken": "tok-b"
    })]).await.unwrap();
    let pid_ws_b = prof_ws_b["id"].as_str().or_else(|| prof_ws_b["profile"]["id"].as_str()).unwrap().to_string();
    let _ = dispatch_ipc(&ws_state, "sessions:list", &[]).await.unwrap();

    // Start slow timeline:open on A (preconnected WS to A connects immediately while HTTP waits on open_gate).
    let ws_state_c = Arc::clone(&ws_state);
    let open_a_fut = tokio::spawn(async move {
        dispatch_ipc(&ws_state_c, "timeline:open", &[json!("same-sid")]).await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    // Switch to B and open B's `same-sid`.
    let _ = dispatch_ipc(&ws_state, "servers:switch", &[json!(pid_ws_b)]).await.unwrap();
    let _ = dispatch_ipc(&ws_state, "sessions:list", &[]).await.unwrap();
    let _ = dispatch_ipc(&ws_state, "timeline:open", &[json!("same-sid")]).await.unwrap();
    // Release A's slow HTTP open so it finishes AFTER we are on B.
    open_gate.notify_one();
    let _ = open_a_fut.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Assert NO event from A was emitted under B's profileId and B's cached timeline has NO A text!
    let mut leaked_a = false;
    while let Ok(env) = ws_ev_rx.try_recv() {
        if env.name == "server:event" && env.payload["profileId"] == pid_ws_b {
            if env.payload["event"]["text"] == "LEAKED_FROM_A" {
                leaked_a = true;
            }
        }
    }
    assert!(!leaked_a, "Preconnected WS from server A must NEVER emit events under server B");
    let b_cached = ws_state.get_cached_timeline(&pid_ws_b, "same-sid").unwrap();
    let b_texts: Vec<&str> = b_cached["events"].as_array().unwrap().iter().filter_map(|e| e["text"].as_str()).collect();
    assert!(!b_texts.contains(&"LEAKED_FROM_A") && !b_texts.contains(&"from A"), "B cache contaminated by A: {b_texts:?}");
    assert_eq!(pid_ws_a.is_empty(), false);

    ws_state.shutdown();
    ta_ws.abort();
    tb_ws.abort();

    ab_state.shutdown();
    task_a.abort();
    task_b.abort();
}

async fn isolated_host(app: Router) -> (tempfile::TempDir, Arc<DesktopHostState>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let state = DesktopHostState::new(
        dir.path().into(), dir.path().into(), "test".into(), Some(url), Some("test-token".into()),
    ).unwrap();
    (dir, state, server)
}

#[tokio::test]
async fn tombstone_response_removes_local_chat_but_unsuccessful_delete_keeps_it() {
    let app = Router::new().route("/api/sessions/:sid", axum::routing::delete(
        |axum::extract::Path(sid): axum::extract::Path<String>| async move {
            Json(json!({"ok": sid == "gone", "deleted": false}))
        },
    ));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    state.set_runtime_sessions(&pid, vec![json!({"id":"gone"}), json!({"id":"keep"})]);
    for sid in ["keep", "gone"] {
        state.start_port_forward(pid.clone(), state.profile_generation(), sid.into(), 8080, None).await.unwrap();
        state.set_cached_timeline(&pid, sid, json!({"session":{"id":sid},"events":[]}));
        let removed = dispatch_ipc(&state, "sessions:remove", &[json!(sid)]).await.unwrap();
        assert_eq!(removed, sid == "gone");
        assert_eq!(state.get_cached_timeline(&pid, sid).is_some(), sid == "keep");
    }
    assert_eq!(state.get_runtime_sessions(&pid), vec![json!({"id":"keep"})]);
    let remaining_ports = state.list_ports_for_profile(&pid);
    assert_eq!(remaining_ports.len(), 1);
    assert_eq!(remaining_ports[0].session_id, "keep");
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn replacing_endpoint_during_stop_and_delete_does_not_touch_new_server() {
    let ready = Arc::new(tokio::sync::Barrier::new(3));
    let release = Arc::new(tokio::sync::Barrier::new(3));
    let request = ready.clone();
    let response = release.clone();
    let app = Router::new().fallback(move |method: axum::http::Method| {
        let (request, response) = (request.clone(), response.clone());
        async move {
            request.wait().await;
            response.wait().await;
            Json(match method {
                axum::http::Method::DELETE => json!({"deleted":true}),
                axum::http::Method::POST => json!({"ok":true,"stopped":false}),
                _ => panic!("unexpected request on original endpoint"),
            })
        }
    });
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    let [delete, stop] = ["sessions:remove", "turns:stop"].map(|operation| {
        let host = Arc::clone(&state);
        tokio::spawn(async move { dispatch_ipc(&host, operation, &[json!("s")]).await })
    });
    tokio::time::timeout(Duration::from_secs(3), ready.wait()).await.unwrap();
    let replacement = Router::new().route("/api/health", get(|| async {
        Json(json!({"ok":true, "active":[], "server_identity":"replacement"}))
    }));
    let (_new_dir, new_state, new_server) = isolated_host(replacement).await;
    let url = new_state.active_profile().unwrap().server_url;
    state.upsert_profile(Some(&pid), &json!({"serverUrl":url}), false).unwrap();
    let health = json!({"active":["s"], "server_identity":"replacement"});
    state.set_runtime_health(&pid, health.clone());
    state.set_cached_timeline(&pid, "s", json!({"session":{"id":"s"},"events":[]}));
    state.set_runtime_sessions(&pid, vec![json!({"id":"s"})]);
    release.wait().await;
    assert!(delete.await.unwrap().is_err());
    assert!(stop.await.unwrap().is_err());
    assert_eq!(state.get_runtime_health(&pid), Some(health));
    assert_eq!(state.get_runtime_sessions(&pid), vec![json!({"id":"s"})]);
    assert!(state.get_cached_timeline(&pid, "s").is_some());
    state.shutdown();
    new_state.shutdown();
    server.abort();
    new_server.abort();
}

#[tokio::test]
async fn deletion_invalidates_inflight_open_without_affecting_another_chat() {
    let gate = Arc::new(tokio::sync::Barrier::new(3));
    let ready = gate.clone();
    let release = gate.clone();
    let app = Router::new()
        .route("/api/sessions/:sid", get(move |axum::extract::Path(sid): axum::extract::Path<String>| {
            let barrier = gate.clone();
            async move {
                barrier.wait().await;
                barrier.wait().await;
                Json(json!({"session":{"id":sid},"events":[],"latest_seq":0}))
            }
        }))
        .route("/api/session-summaries/events", get(move |ws: axum::extract::ws::WebSocketUpgrade| {
            let barrier = ready.clone();
            async move {
                ws.protocols(["agentsdock-session-summaries-v4"]).on_upgrade(|mut socket| async move {
                    barrier.wait().await;
                    socket.send(axum::extract::ws::Message::Text(json!({
                        "type":"session_deleted", "session_id":"gone", "server_identity":"test-server"
                    }).to_string())).await.unwrap();
                    let _ = socket.recv().await;
                })
            }
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    state.set_runtime_health(&pid, json!({"server_identity":"test-server"}));
    state.set_runtime_sessions(&pid, vec![json!({"id":"gone"}), json!({"id":"live"})]);
    let mut rx = state.event_tx.subscribe();
    state.spawn_hub_event_stream();
    let [gone, live] = ["gone", "live"].map(|sid| {
        let host = Arc::clone(&state);
        tokio::spawn(async move { dispatch_ipc(&host, "timeline:open", &[json!(sid)]).await })
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while rx.recv().await.unwrap().name != "server:sessions" {}
    }).await.unwrap();
    assert_eq!(state.get_runtime_sessions(&pid), vec![json!({"id":"live"})]);
    release.wait().await;
    assert!(gone.await.unwrap().is_err());
    live.await.unwrap().unwrap();
    assert!(state.get_cached_timeline(&pid, "gone").is_none());
    assert!(state.get_cached_timeline(&pid, "live").is_some());
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn reconnect_rejects_wrong_server_deletion_and_list() {
    let probed = Arc::new(tokio::sync::Notify::new());
    let signal = probed.clone();
    let lists = Arc::new(AtomicUsize::new(0));
    let requests = lists.clone();
    let app = Router::new()
        .route("/api/health", get(move || {
            signal.notify_one();
            async { Json(json!({"server_identity":"other"})) }
        }))
        .route("/api/sessions", get(move || {
            requests.fetch_add(1, Ordering::SeqCst);
            async { Json(json!({"sessions":[]})) }
        }))
        .route("/api/session-summaries/events", get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
            ws.protocols(["agentsdock-session-summaries-v4"]).on_upgrade(|mut socket| async move {
                let _ = socket.send(axum::extract::ws::Message::Text(json!({
                    "type":"session_deleted", "session_id":"s", "server_identity":"other"
                }).to_string())).await;
            })
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    state.set_runtime_health(&pid, json!({"server_identity":"original"}));
    state.set_runtime_sessions(&pid, vec![json!({"id":"s"})]);
    state.set_cached_timeline(&pid, "s", json!({"session":{"id":"s"},"events":[]}));
    state.spawn_hub_event_stream();
    tokio::time::timeout(Duration::from_secs(3), probed.notified()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(lists.load(Ordering::SeqCst), 0);
    assert_eq!(state.get_runtime_health(&pid).unwrap()["server_identity"], "original");
    assert_eq!(state.get_runtime_sessions(&pid), vec![json!({"id":"s"})]);
    assert!(state.get_cached_timeline(&pid, "s").is_some());
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn equal_sequence_reconcile_keeps_health_cache_and_renderer_idle() {
    let terminal = json!({"type":"turn_finished","id":"end","seq":101});
    let event = terminal.clone();
    let app = Router::new().route("/api/sessions/s", get(move || {
        let event = event.clone();
        async move {
            Json(json!({"session":{"id":"s","running":true}, "events":[event],"latest_seq":101}))
        }
    }));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    state.set_runtime_health(&pid, json!({"active":[]}));
    state.set_cached_timeline(&pid, "s", json!({"session":{"id":"s","running":true},"events":[],"latest_seq":100}));
    state.append_cached_timeline_event(&pid, "s", &terminal, false);
    let mut rx = state.event_tx.subscribe();
    dispatch_ipc(&state, "timeline:subscribe", &[json!("s"), json!(100)]).await.unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let packet = rx.recv().await.unwrap();
            if packet.name == "server:timeline" { break packet.payload }
        }
    }).await.unwrap();
    assert_eq!(state.get_cached_timeline(&pid, "s").unwrap()["session"]["running"], false);
    assert_eq!(delivered["snapshot"]["session"]["running"], false);
    assert_eq!(state.get_runtime_health(&pid).unwrap()["active"], json!([]));
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn delayed_bootstrap_cannot_undo_a_delete_or_prune_an_inflight_creation() {
    let catalog = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::new(tokio::sync::Notify::new());
    let signal = seen.clone();
    let gate = catalog.clone();
    let app = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok":true,"server_identity":"s"})) }))
        .route("/api/sessions", get(move || {
            signal.notify_one();
            async { Json(json!({"sessions":[{"id":"A"}]})) }
        }).post(|| async { Json(json!({"session":{"id":"B"}})) }))
        .route("/api/sessions/A", axum::routing::delete(|| async { Json(json!({"deleted":true})) }))
        .route("/api/runtime/catalog", get(move || {
            let gate = gate.clone();
            async move { gate.notified().await; Json(json!({"backends":{}})) }
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    let host = state.clone();
    let boot = tokio::spawn(async move { dispatch_ipc(&host, "app:bootstrap", &[]).await.unwrap() });
    tokio::time::timeout(Duration::from_secs(3), seen.notified()).await.unwrap();
    dispatch_ipc(&state, "sessions:remove", &[json!("A")]).await.unwrap();
    dispatch_ipc(&state, "sessions:create", &[json!({"title":"B"})]).await.unwrap();
    state.set_cached_timeline(&pid, "B", json!({"session":{"id":"B"},"events":[]}));
    catalog.notify_one();
    let result = boot.await.unwrap();
    assert_eq!(result["sessions"], json!([{"id":"B"}]));
    assert_eq!(state.get_runtime_sessions(&pid), vec![json!({"id":"B"})]);
    assert!(state.get_cached_timeline(&pid, "B").is_some());
    let persisted = state.local_store.lock().list_sessions(&pid).unwrap();
    assert_eq!(persisted.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["B"]);
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn first_summary_connection_and_reconnect_persist_authoritative_membership_offline() {
    let connections = Arc::new(AtomicUsize::new(0));
    let generation = connections.clone();
    let reconnect = Arc::new(tokio::sync::Notify::new());
    let gate = reconnect.clone();
    let app = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok":true,"server_identity":"s"})) }))
        .route("/api/sessions", get(move || {
            let snapshot = match generation.load(Ordering::SeqCst) {
                0 => json!([{"id":"A"}]),
                1 => json!([{"id":"B","title":"first"}]),
                _ => json!([{"id":"B","title":"changed"},{"id":"C"}]),
            };
            async move { Json(json!({"sessions":snapshot})) }
        }))
        .route("/api/session-summaries/events", get(move |ws: axum::extract::ws::WebSocketUpgrade| {
            let first = connections.fetch_add(1, Ordering::SeqCst) == 0;
            let gate = gate.clone();
            async move {
                ws.protocols(["agentsdock-session-summaries-v4"]).on_upgrade(move |mut socket| async move {
                    if first { gate.notified().await; } else { let _ = socket.recv().await; }
                })
            }
        }));
    let (dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    let profile = state.active_profile().unwrap();
    let mut events = state.event_tx.subscribe();
    state.bootstrap_active().await.unwrap();
    for expected in [json!([{"id":"B","title":"first"}]), json!([{"id":"B","title":"changed"},{"id":"C"}])] {
        let received = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.name == "server:sessions" { break event.payload["sessions"].clone(); }
            }
        }).await.unwrap();
        assert_eq!(received, expected);
        reconnect.notify_one();
    }
    state.shutdown();
    server.abort();
    let _ = server.await;
    let offline = DesktopHostState::new(dir.path().into(), dir.path().into(), "test".into(),
        Some(profile.server_url), Some(profile.access_token)).unwrap();
    let boot = offline.bootstrap_active().await.unwrap();
    assert!(boot["health"].is_null());
    let rows = offline.get_runtime_sessions(&pid);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|s| s["id"] == "B" && s["title"] == "changed"));
    assert!(rows.iter().any(|s| s["id"] == "C"));
    offline.shutdown();
}

#[tokio::test]
async fn websocket_delete_burst_coalesces_and_clears_cached_timelines() {
    let app = Router::new().route("/api/session-summaries/events", get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
        ws.protocols(["agentsdock-session-summaries-v4"]).on_upgrade(move |mut socket| async move {
            for id in 0..64 {
                socket.send(axum::extract::ws::Message::Text(json!({
                    "type":"session_deleted","server_identity":"s","session_id":id.to_string()
                }).to_string())).await.unwrap();
            }
            let _ = socket.recv().await;
        })
    }));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    state.set_runtime_health(&pid, json!({"server_identity":"s"}));
    state.set_runtime_sessions(&pid, (0..65).map(|i| json!({"id":i.to_string()})).collect());
    for id in ["0","63","64"] {
        state.set_cached_timeline(&pid, id, json!({"session":{"id":id},"events":[]}));
    }
    let mut events = state.event_tx.subscribe();
    state.spawn_hub_event_stream();
    let count = tokio::time::timeout(Duration::from_secs(4), async {
        let mut count = 0;
        loop {
            let event = events.recv().await.unwrap();
            if event.name == "server:sessions" {
                count += 1;
                if event.payload["sessions"] == json!([{"id":"64"}]) { break count; }
            }
        }
    }).await.unwrap();
    assert!(count <= 3, "64 contiguous deletes emitted {count} full lists");
    for id in ["0","63","64"] {
        assert_eq!(state.get_cached_timeline(&pid, id).is_some(), id == "64");
    }
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn first_paint_does_not_wait_for_catalog_and_refresh_shares_the_original_response() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let gate = ready.clone();
    let gets = Arc::new(AtomicUsize::new(0));
    let calls = gets.clone();
    let app = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok":true,"server_identity":"test"})) }))
        .route("/api/sessions", get(|| async { Json(json!({"sessions":[{"id":"s"}]})) }))
        .route("/api/runtime/catalog", get(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                if n == 0 { gate.notified().await; }
                Json(json!({"backends":{},"version":n}))
            }
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let mut events = state.event_tx.subscribe();
    let (boot, other) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(dispatch_ipc(&state, "app:bootstrap", &[]), dispatch_ipc(&state, "app:bootstrap", &[]))
    }).await.expect("the chat list is ready before model discovery");
    let boot = boot.unwrap();
    assert_eq!(other.unwrap()["sessions"], boot["sessions"]);
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    assert_eq!(boot["sessions"][0]["id"], "s");
    assert!(boot["runtimeCatalog"].is_null());
    let refresh = dispatch_ipc(&state, "servers:refresh", &[]);
    let read = dispatch_ipc(&state, "runtime:catalog", &[]);
    tokio::pin!(refresh);
    tokio::pin!(read);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut refresh).await.is_err());
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut read).await.is_err());
    ready.notify_one();
    let updated = tokio::time::timeout(Duration::from_secs(2), refresh).await.unwrap().unwrap();
    assert_eq!(updated["runtimeCatalog"]["version"], 0);
    assert_eq!(read.await.unwrap(), updated["runtimeCatalog"]);
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    let runtime = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let packet = events.recv().await.unwrap();
            if packet.name == "server:runtime" { break packet.payload; }
        }
    }).await.unwrap();
    assert_eq!(runtime["profileGeneration"], boot["profileGeneration"]);
    assert_eq!(runtime["runtimeCatalog"], updated["runtimeCatalog"]);
    let (fast, second) = tokio::join!(
        dispatch_ipc(&state, "app:bootstrap", &[]),
        dispatch_ipc(&state, "app:bootstrap", &[]),
    );
    assert_eq!(fast.unwrap()["runtimeCatalog"]["version"], 1);
    assert_eq!(second.unwrap()["runtimeCatalog"]["version"], 1);
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn slow_cold_switch_does_not_block_a_different_profile() {
    let (_dir, state, server) = isolated_host(Router::new()).await;
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let (_b, b, b_server) = isolated_host(Router::new().route("/api/health", get(move || async move {
        signal.notify_one();
        gate.notified().await;
        Json(json!({"ok":true,"server_identity":"b"}))
    }))).await;
    let (_c, c, c_server) = isolated_host(Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok":true,"server_identity":"c"})) }))
        .route("/api/sessions", get(|| async { Json(json!({"sessions":[{"id":"c-chat"}]})) }))
    ).await;
    let add = |host: &DesktopHostState| state.upsert_profile(None, &json!({
        "serverUrl":host.active_profile().unwrap().server_url,"accessToken":"test-token"
    }), false).unwrap()["id"].clone();
    let args = [add(&b)];
    let slow = dispatch_ipc(&state, "servers:switch", &args);
    tokio::pin!(slow);
    tokio::select! {
        _ = started.notified() => {}
        _ = &mut slow => panic!("slow switch finished before its health response"),
    }
    let next = [add(&c)];
    let result = tokio::time::timeout(Duration::from_secs(1), dispatch_ipc(&state, "servers:switch", &next))
        .await.expect("a new profile must not wait for the previous connection").unwrap();
    assert_eq!(result["activeProfileId"], next[0]);
    assert_eq!(result["sessions"][0]["id"], "c-chat");
    release.notify_one();
    assert!(slow.await.is_err());
    assert_eq!(state.active_profile_id(), next[0]);
    for host in [&state, &b, &c] { host.shutdown(); }
    for handle in [server, b_server, c_server] { handle.abort(); }
}

#[tokio::test]
async fn changed_health_identity_releases_refresh_without_publishing_the_old_catalog() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let ready = gate.clone();
    let app = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok":true,"server_identity":"first"})) }))
        .route("/api/runtime/catalog", get(move || async move {
            gate.notified().await;
            Json(json!({"backends":{},"version":"old"}))
        }));
    let (_dir, state, server) = isolated_host(app).await;
    dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    let refresh = dispatch_ipc(&state, "servers:refresh", &[]);
    tokio::pin!(refresh);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut refresh).await.is_err());
    state.set_runtime_health(&state.active_profile_id(), json!({"ok":true,"server_identity":"new"}));
    ready.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(1), refresh).await.unwrap();
    assert!(response.is_err());
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn delayed_catalog_cannot_replace_a_manual_refresh_or_cross_a_profile_switch() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let ready = gate.clone();
    let app = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok":true,"server_identity":"test"})) }))
        .route("/api/runtime/catalog", get(move |req: Request| {
            let gate = gate.clone();
            async move {
                let manual = req.uri().query() == Some("refresh=true");
                if !manual { gate.notified().await; }
                Json(json!({"backends":{},"manual":manual}))
            }
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let mut events = state.event_tx.subscribe();
    let boot = tokio::time::timeout(Duration::from_secs(1), dispatch_ipc(&state, "app:bootstrap", &[]))
        .await.unwrap().unwrap();
    let checked = dispatch_ipc(&state, "runtime:catalog", &[json!(true)]).await.unwrap();
    assert_eq!(checked["manual"], true);
    ready.notify_one();
    let updated = dispatch_ipc(&state, "servers:refresh", &[]).await.unwrap();
    assert_eq!(updated["runtimeCatalog"], checked);
    dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    state.switch_profile(boot["activeProfileId"].as_str().unwrap()).unwrap();
    ready.notify_one();
    assert!(tokio::time::timeout(Duration::from_millis(100), async {
        loop {
            if events.recv().await.unwrap().name == "server:runtime" { break; }
        }
    }).await.is_err());
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn silent_quic_does_not_delay_http_sessions_or_repeat_requests_on_error() {
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = udp.local_addr().unwrap().port();
    let gets = Arc::new(AtomicUsize::new(0));
    let hits = gets.clone();
    let app = Router::new()
        .route("/api/health", get(move || async move {
            Json(json!({"ok":true,"server_identity":"hub","capabilities":{"adk2_quic_v1":{
                "available":true,"quic_port":port,"cert_fingerprint_sha256":"ab".repeat(32)
            }}}))
        }))
        .route("/api/sessions", get(move || {
            let attempt = hits.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Json(json!({"sessions":[{"id":"current"}]})).into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let pid = state.active_profile_id();
    state.local_store.lock().upsert_session(&pid, &agentsdock_proto::Session {
        id: "removed".into(), ..Default::default()
    }).unwrap();
    // A TCP-only tunnel can expose HTTP and advertise QUIC without forwarding any UDP.
    for _ in 0..2 {
        let boot = tokio::time::timeout(Duration::from_secs(1), dispatch_ipc(&state, "app:bootstrap", &[]))
            .await.expect("healthy HTTP must not wait for the 1.5s QUIC handshake timeout").unwrap();
        assert_eq!(boot["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(boot["sessions"][0]["id"], "current");
    }
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    state.shutdown();
    server.abort();
}

#[tokio::test]
async fn failed_http_fallback_does_not_discard_a_slow_authenticated_quic_snapshot() {
    use agentsdock_server_rs::{RunningServer, ServerOptions};
    let dir = tempfile::tempdir().unwrap();
    let hub = RunningServer::start(ServerOptions {
        bind_http: "127.0.0.1:0".parse().unwrap(),
        bind_quic: "127.0.0.1:0".parse().unwrap(),
        state_dir: dir.path().into(),
        server_name: "test".into(),
        auth_token: "test-token".into(),
    }).await.unwrap();
    let chat = hub.store.create_session(None, "current".into(), Backend::Codex, None, None, None, None).unwrap();
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    hub.store.set_quic_port(udp.local_addr().unwrap().port());
    let health = hub.store.health_json().unwrap();
    let resume = Arc::new(tokio::sync::Notify::new());
    let gate = resume.clone();
    let target = hub.quic_addr;
    // Gate the real QUIC handshake on the HTTP response so the order is deterministic.
    let relay = tokio::spawn(async move {
        gate.notified().await;
        let mut buf = vec![0u8; 65536];
        let (n, client) = udp.recv_from(&mut buf).await.unwrap();
        udp.send_to(&buf[..n], target).await.unwrap();
        loop {
            let (n, from) = udp.recv_from(&mut buf).await.unwrap();
            udp.send_to(&buf[..n], if from == target { client } else { target }).await.unwrap();
        }
    });
    let app = Router::new()
        .route("/api/health", get(move || async { Json(health) }))
        .route("/api/sessions", get(move || {
            resume.notify_one();
            async { StatusCode::UNAUTHORIZED }
        }));
    let (_dir, state, server) = isolated_host(app).await;
    let boot = dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    assert_eq!(boot["sessions"][0]["id"], chat.id);
    state.shutdown();
    server.abort();
    relay.abort();
    hub.shutdown();
}

#[tokio::test]
async fn cold_quic_snapshot_prunes_absent_sqlite_sessions_without_tombstones() {
    use agentsdock_server_rs::{RunningServer, ServerOptions};
    let hub_dir = tempfile::tempdir().unwrap();
    let hub = RunningServer::start(ServerOptions {
        bind_http: "127.0.0.1:0".parse().unwrap(),
        bind_quic: "127.0.0.1:0".parse().unwrap(),
        state_dir: hub_dir.path().into(),
        server_name: "test".into(),
        auth_token: "quic-test".into(),
    }).await.unwrap();
    let current = hub.store.create_session(None, "current".into(), Backend::Codex, None, None, None, None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = DesktopHostState::new(dir.path().into(), dir.path().into(), "test".into(),
        Some(format!("http://{}", hub.http_addr)), Some("quic-test".into())).unwrap();
    let pid = state.active_profile_id();
    state.local_store.lock().upsert_session(&pid, &agentsdock_proto::Session { id: "removed".into(), ..Default::default() }).unwrap();
    state.set_cached_timeline(&pid, "removed", json!({"session":{"id":"removed"},"events":[]}));
    let boot = state.bootstrap_active().await.unwrap();
    assert!(state.profile_quic_target(&pid).0.is_some());
    assert_eq!(boot["sessions"][0]["id"], current.id);
    let rows = state.local_store.lock().list_sessions(&pid).unwrap();
    assert_eq!(rows.iter().map(|s| &s.id).collect::<Vec<_>>(), [&current.id]);
    assert!(state.get_cached_timeline(&pid, "removed").is_none());
    state.shutdown();
    hub.shutdown();
}
