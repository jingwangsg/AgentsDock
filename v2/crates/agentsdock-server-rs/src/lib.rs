pub mod agent_authority;
pub mod auth_extractors;
pub mod auth_middleware;
pub mod canvas_api;
pub mod chat_shares;
pub mod claude_runner;
pub mod codex_app_server;
mod codex_provider;
pub mod codex_routes;
pub mod config;
pub mod cow_clone;
pub mod cross_server_mail;
pub mod cursor_runner;
pub mod emergency_api;
pub mod event_bus;
pub mod federation_quic;
pub mod files_api;
pub mod gemini_acp;
pub mod gemini_history;
pub mod gemini_skills;
pub mod group_chats_api;
pub mod helper_cli;
pub mod provider_mcp;
pub mod host_monitor;
pub mod http_compat;
pub mod hub_provider_auth;
pub mod interactive_shares;
pub mod jobs_daemon;
pub mod local_sessions;
pub mod mailbox_cross_chat;
pub mod opencode_runner;
pub mod pins_api;
pub mod port_tunnel;
pub mod process_guard;
pub mod provider_shared;
pub mod providers;
pub mod pty;
pub mod queue_ops;
pub mod quic_api;
pub mod range_stream;
pub mod remote_proxy;
pub mod remote_servers_api;
pub mod runtime_catalog;
mod runtime_update;
pub mod search_export;
pub mod secure_peer_api;
pub mod server_lifecycle;
pub mod session_titles;
pub mod shared_media;
pub mod side_chat;
pub mod store;
pub mod surfaces_folders;
pub mod team_hub_api;
pub mod team_hub_db;
pub mod team_mail_hints;
pub mod terminal_mux;
pub mod terminal_tmux;
pub mod unified_db;
pub mod workspace_api;
pub mod workspace_git_api;
pub mod ws_close;
#[cfg(test)]
mod wire_contract_tests;

use agentsdock_proto::{QuicServer, QuicServerConfig};
use anyhow::Result;
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub bind_http: SocketAddr,
    pub bind_quic: SocketAddr,
    pub state_dir: PathBuf,
    pub auth_token: String,
    pub server_name: String,
}

pub struct RunningServer {
    pub http_addr: SocketAddr,
    pub quic_addr: SocketAddr,
    pub quic_cert_fingerprint: String,
    pub server_identity: String,
    pub store: Arc<store::ServerStore>,
    pub services: Arc<http_compat::ServerServices>,
    pub http_router: axum::Router,
    shutdown_tx: broadcast::Sender<()>,
    shutdown_watch_tx: watch::Sender<bool>,
    task_handles: Mutex<Vec<JoinHandle<()>>>,
}

fn canary_mode_from_env() -> bool {
    std::env::var("AGENTSDOCK_CANARY_MODE")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

impl RunningServer {
    pub async fn start(opts: ServerOptions) -> Result<Self> {
        Self::start_with_legacy_import(opts, None).await
    }

    pub async fn start_with_legacy_import(
        opts: ServerOptions,
        import_legacy_dir: Option<&Path>,
    ) -> Result<Self> {
        Self::start_inner(opts, import_legacy_dir, canary_mode_from_env()).await
    }

    async fn start_inner(
        opts: ServerOptions,
        import_legacy_dir: Option<&Path>,
        canary_mode: bool,
    ) -> Result<Self> {
        std::fs::create_dir_all(&opts.state_dir)?;

        // Reap orphaned provider child processes left behind by a prior crash before starting.
        let reaped = process_guard::ProviderChildrenLedger::new(&opts.state_dir).reap_orphans();
        if reaped > 0 {
            tracing::warn!("Reaped {} orphaned provider child process(es) on startup", reaped);
        }

        runtime_catalog::configure_native_model_store(&opts.state_dir);
        #[cfg(not(test))]
        runtime_catalog::spawn_background_prewarm();

        let db_path = opts.state_dir.join("agentsdock_v2.sqlite3");
        let store = Arc::new(store::ServerStore::open(
            db_path.to_str().unwrap(),
            opts.server_name.clone(),
            opts.auth_token.clone(),
        )?);

        // Run explicit --import-legacy-dir synchronously and fail-closed BEFORE binding listeners.
        if let Some(legacy_dir) = import_legacy_dir {
            let imp_start = std::time::Instant::now();
            let (sessions, events) = store.import_legacy_state_dir(legacy_dir)?;
            tracing::info!(
                "Imported legacy state from {} in {:.1}ms | sessions={} | events={}",
                legacy_dir.display(),
                imp_start.elapsed().as_secs_f64() * 1000.0,
                sessions,
                events
            );
        }

        // Auto-import legacy sessions.json / events/*.jsonl on first boot if present (fail-closed).
        if opts.state_dir.join("sessions.json").exists() && store.session_count()? == 0 {
            store.import_legacy_state_dir(&opts.state_dir)?;
        }

        let quic_server = Arc::new(QuicServer::bind(QuicServerConfig {
            bind_addr: opts.bind_quic,
            server_name: "agentsdock.local".into(),
        })?);
        let quic_addr = quic_server.local_addr()?;
        let quic_cert_fingerprint = quic_server.cert_fingerprint_sha256().to_string();
        store.set_quic_port(quic_addr.port());
        store.set_quic_cert_fingerprint(quic_cert_fingerprint.clone());

        let (shutdown_tx, _) = broadcast::channel::<()>(8);
        let (shutdown_watch_tx, shutdown_watch_rx) = watch::channel(false);
        let mut handles: Vec<JoinHandle<()>> = Vec::new();

        // Build the Axum HTTP/1.1 + WS router FIRST so QUIC federation streams (`FedHttpProxy`),
        // the mode-0600 helper UDS listener (`helper.sock`), and `--extra-http` listeners all share
        // one router instance with zero loopback TCP overhead.
        // Build the unified service graph ONCE and share it identically across HTTP, QUIC,
        // UDS helper, and all background daemons (no split-brain in-memory stores).
        let emergency_hub = emergency_api::EmergencyAlertHub::from_store_deferred(store.clone());
        let listener = tokio::net::TcpListener::bind(opts.bind_http).await?;
        let http_addr = listener.local_addr()?;
        store.set_http_port(http_addr.port());
        let services = http_compat::ServerServices::new(store.clone(), emergency_hub.clone());
        if !canary_mode {
            services
                .jobs_store
                .enable_live_execution(services.queue_coord.clone());
            services.mailbox.enable_default_wake_launcher();
        }
        let app = http_compat::build_router_with_services(store.clone(), &services);
        let shared_router = app.clone();

        // Spawn QUIC ADK2 + Federation MuxTunnel server loop wired with SQLite DB path and in-process router.
        let quic_store = store.clone();
        let mut quic_rx = shutdown_tx.subscribe();
        let quic_srv_clone = quic_server.clone();
        let quic_db_path = db_path.clone();
        let quic_router = shared_router.clone();
        handles.push(tokio::spawn(async move {
            tokio::select! {
                _ = quic_api::serve_quic_with_router(
                    quic_srv_clone.clone(),
                    quic_store,
                    Some(quic_db_path),
                    Some(quic_router),
                ) => {}
                _ = quic_rx.recv() => {
                    quic_srv_clone.close();
                }
            }
        }));

        // Spawn mode-0600 Unix Domain Socket server (`$STATE_DIR/helper.sock`) for the built-in Rust
        // `helper` subcommand with UID `peer_cred` verification.
        match helper_cli::start_helper_uds_server(
            opts.state_dir.clone(),
            shared_router.clone(),
            shutdown_watch_tx.subscribe(),
        )
        .await
        {
            Ok(uds_handle) => handles.push(uds_handle),
            Err(e) => {
                tracing::warn!("Could not bind helper UDS socket in {}: {}", opts.state_dir.display(), e);
            }
        }

        let mut http_rx = shutdown_tx.subscribe();
        handles.push(tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = http_rx.recv().await;
            })
            .await;
        }));

        if canary_mode {
            tracing::info!("Canary mode enabled (AGENTSDOCK_CANARY_MODE=1); background execution daemons disabled");
        } else {
            // Reconcile persisted emergency alerts, group dispatches, queued turns, and in-flight
            // secure-peer deliveries off the critical startup path using the shared `services` graph.
            let em_store = store.clone();
            let em_services = services.clone();
            handles.push(tokio::spawn(async move {
                let em_store_bg = em_store.clone();
                let em_services_bg = em_services.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let active_emergencies = emergency_api::reconcile_emergency_alerts_on_startup(&em_store_bg);
                    em_store_bg.set_unacknowledged_emergency_counts(&active_emergencies);
                    if !active_emergencies.is_empty() {
                        let total: usize = active_emergencies.values().map(Vec::len).sum();
                        tracing::info!(
                            "Reconciled {} active emergency alert(s) across {} session(s) on startup",
                            total,
                            active_emergencies.len()
                        );
                    }
                    em_services_bg.emergency_hub.apply_reconciled(active_emergencies);
                    em_store_bg.set_group_chats_revision(em_services_bg.group_mgr.revision());
                    let recovered_groups = em_services_bg.group_mgr.recover_on_startup();
                    if recovered_groups > 0 {
                        tracing::info!(
                            "Recovered {} pending group chat dispatch(es) on startup",
                            recovered_groups
                        );
                    }
                    let recovered_deliveries = em_services_bg.secure_peer_mgr.recover_on_startup();
                    if recovered_deliveries > 0 {
                        tracing::info!(
                            "Recovered {} in-flight secure-peer delivery(s) on startup",
                            recovered_deliveries
                        );
                    }
                    let cleaned_side_copies = em_services_bg.side_chat.cleanup_leftover_copies();
                    if cleaned_side_copies > 0 {
                        tracing::info!(
                            "Cleaned up {} leftover side-chat provider copy(ies) on startup",
                            cleaned_side_copies
                        );
                    }
                    let imported_routes = em_services_bg.mailbox.import_legacy_routes_from_store();
                    if imported_routes > 0 {
                        tracing::info!(
                            "Migrated {} legacy provider_cross_chat_routes grant(s) on startup",
                            imported_routes
                        );
                    }
                    let recovered_wakes = em_services_bg.mailbox.recover_wakes_on_startup();
                    if recovered_wakes > 0 {
                        tracing::info!(
                            "Recovered {} stale admitted mailbox wake(s) on startup",
                            recovered_wakes
                        );
                    }
                })
                .await;

                let recovered_q = em_services.queue_coord.recover_queued_turns_on_startup().await;
                if recovered_q > 0 {
                    tracing::info!("Recovered {} queued turn(s) on startup", recovered_q);
                }
            }));

            // Spawn all background daemons against the single shared `ServerServices` instances:
            // 1. Host memory/health monitor
            handles.push(host_monitor::spawn_host_monitor_loop(
                opts.state_dir.clone(),
                shutdown_watch_rx,
            ));
            // 2. Scheduled jobs daemon (shared `JobsStore` with HTTP router)
            handles.push(jobs_daemon::spawn_jobs_daemon(
                services.jobs_store.clone(),
                shutdown_tx.subscribe(),
            ));
            // 3. Same-server peer DM coalesced wake dispatcher (EventBus + Notify driven)
            handles.push(
                services
                    .mailbox
                    .clone()
                    .spawn_wake_dispatcher(shutdown_tx.subscribe()),
            );
            // 4. Cross-server mail QUIC-first push relay supervisor
            handles.push(cross_server_mail::RelaySupervisorHandle::spawn_task(
                services.cross_server_mail.clone(),
                Duration::from_secs(5),
                shutdown_tx.subscribe(),
            ));
            // 5. Concurrent multi-agent group chat dispatch pump
            handles.push(
                services
                    .group_mgr
                    .clone()
                    .spawn_dispatch_pump(shutdown_tx.subscribe()),
            );

            let resumed_count = store.resume_interrupted_turns();
            if resumed_count > 0 {
                tracing::info!(
                    "Resumed {} interrupted interactive turn(s) in original native sessions",
                    resumed_count
                );
            }
        }

        Ok(Self {
            http_addr,
            quic_addr,
            quic_cert_fingerprint,
            server_identity: store.server_identity().to_string(),
            store,
            services,
            http_router: shared_router,
            shutdown_tx,
            shutdown_watch_tx,
            task_handles: Mutex::new(handles),
        })
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_watch_tx.send(true);
        let _ = self.shutdown_tx.send(());
    }

    pub async fn shutdown_and_wait(&self, timeout: Duration) {
        self.shutdown();
        let _ = port_tunnel::retire_all_tunnels().await;
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.task_handles.lock());
        let wait_all = async move {
            for h in handles {
                let _ = h.await;
            }
        };
        let _ = tokio::time::timeout(timeout, wait_all).await;
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn running_server_persists_identity_fails_closed_on_bad_legacy_and_shuts_down_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let srv1 = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir.path().to_path_buf(),
            auth_token: "boot-tok".into(),
            server_name: "Boot Hub".into(),
        })
        .await
        .unwrap();
        let id1 = srv1.server_identity.clone();
        assert!(dir.path().join("server-identity").exists());

        let resp = reqwest::Client::new()
            .get(format!("http://{}/api/health", srv1.http_addr))
            .header("Authorization", "Bearer boot-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert!(resp.headers().get("server").is_none());
        assert_eq!(resp.headers().get("keep-alive").and_then(|v| v.to_str().ok()), Some("timeout=75"));
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["version"], config::RELEASE_VERSION);
        assert_eq!(body["capabilities"]["adk2_quic_v1"]["available"], true);

        srv1.shutdown_and_wait(Duration::from_secs(5)).await;

        // Restart preserves identical server-identity
        let srv2 = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir.path().to_path_buf(),
            auth_token: "boot-tok".into(),
            server_name: "Boot Hub".into(),
        })
        .await
        .unwrap();
        assert_eq!(srv2.server_identity, id1);
        srv2.shutdown_and_wait(Duration::from_secs(5)).await;

        // Corrupt legacy sessions.json fails startup closed before binding listeners
        let bad_dir = tempfile::tempdir().unwrap();
        std::fs::write(bad_dir.path().join("sessions.json"), "{corrupt json").unwrap();
        let failed = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: bad_dir.path().to_path_buf(),
            auth_token: "".into(),
            server_name: "Bad Hub".into(),
        })
        .await;
        assert!(failed.is_err(), "corrupt legacy sessions.json must fail startup closed");
    }

    #[tokio::test]
    async fn stage6_unified_services_live_jobs_dm_wake_quic_mail_relay_concurrent_groups_and_disk_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let tok_a = "stage6-hub-a-token-0123456789abcdef";
        let tok_b = "stage6-hub-b-token-0123456789abcdef";

        let hub_a = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir_a.path().to_path_buf(),
            auth_token: tok_a.into(),
            server_name: "Hub A".into(),
        })
        .await
        .unwrap();
        let hub_b = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir_b.path().to_path_buf(),
            auth_token: tok_b.into(),
            server_name: "Hub B".into(),
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let sess_a1 = hub_a
            .store
            .create_session(None, "Alpha".into(), agentsdock_proto::Backend::Claude, None, None, None, None)
            .unwrap();
        let sess_a2 = hub_a
            .store
            .create_session(None, "Beta".into(), agentsdock_proto::Backend::Codex, None, None, None, None)
            .unwrap();
        let sess_b1 = hub_b
            .store
            .create_session(None, "Remote Gamma".into(), agentsdock_proto::Backend::Claude, None, None, None, None)
            .unwrap();

        // 1. Unified JobsStore (NO split-brain!) + real async turn execution watcher.
        let job_runs_fired = Arc::new(AtomicUsize::new(0));
        let fired_cl = job_runs_fired.clone();
        hub_a.services.jobs_store.set_guards(Some(4096));
        hub_a.services.jobs_store.set_turn_launcher(Arc::new(move |store, sess, run_id, _prompt, _job| {
            fired_cl.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = store.append_event(
                    &sess.id,
                    agentsdock_proto::Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id),
                        result_text: Some("job done".into()),
                        ..Default::default()
                    },
                    4096,
                );
            });
        }));

        let job_created: serde_json::Value = client
            .post(format!("http://{}/api/jobs", hub_a.http_addr))
            .header("X-AgentsDock-Token", tok_a)
            .json(&serde_json::json!({
                "session_id": sess_a1.id,
                "title": "Unified Job",
                "prompt": "Ping status",
                "interval_seconds": 3600,
                "context_mode": "standalone",
                "archive_successful_runs": true,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let jid = job_created["job"]["id"].as_str().unwrap().to_string();
        assert!(hub_a.services.jobs_store.get_job(&jid).is_some(), "router and daemon must share one JobsStore");

        let run_resp: serde_json::Value = client
            .post(format!("http://{}/api/jobs/{jid}/run", hub_a.http_addr))
            .header("X-AgentsDock-Token", tok_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(run_resp["ok"], true);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(job_runs_fired.load(Ordering::SeqCst), 1);
        let events_a1 = hub_a.store.load_events_page(&sess_a1.id, 0, None, 100).unwrap();
        assert!(events_a1.iter().any(|e| e.event_type == "job_started"));
        assert!(events_a1.iter().any(|e| e.event_type == "job_ran"));

        // 2. Same-server Agent DM auto-wake dispatcher + zero `live_waiters` leak.
        let dm_wakes = Arc::new(AtomicUsize::new(0));
        let dm_cl = dm_wakes.clone();
        hub_a.services.mailbox.set_wake_launcher(Arc::new(move |store, target_sid, run_id, _prompt| {
            dm_cl.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _ = store.append_event(
                    &target_sid,
                    agentsdock_proto::Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id),
                        ..Default::default()
                    },
                    4096,
                );
            });
            Ok(())
        }));
        let route = hub_a
            .services
            .mailbox
            .create_route(&sess_a1.id, &sess_a2.id, "beta", vec!["instruction".into()], false)
            .unwrap();
        let rid = route["route_id"].as_str().unwrap().to_string();
        let resolved = hub_a.services.mailbox.resolve_route_by_id(&sess_a1.id, &rid).unwrap().unwrap();
        assert_eq!(resolved.0, sess_a2.id);

        let _ = hub_a
            .services
            .mailbox
            .store_mailbox_envelope(&sess_a1.id, &sess_a2.id, route["pair_id"].as_str().unwrap(), "run_src", "hello beta", None)
            .unwrap();
        for _ in 0..30 {
            if dm_wakes.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(dm_wakes.load(Ordering::SeqCst), 1, "background wake dispatcher should auto-wake idle DM target");

        let ex = hub_a.services.mailbox.create_exchange(&sess_a1.id, &sess_a2.id, true).unwrap();
        assert_eq!(hub_a.services.mailbox.live_waiter_count(), 1);
        let _ = hub_a.services.mailbox.respond_exchange(ex["exchange_id"].as_str().unwrap(), "ack").unwrap();
        assert_eq!(hub_a.services.mailbox.live_waiter_count(), 0, "live_waiters must not leak after response");

        // 3. Cross-server mail QUIC push relay + multi-server chat aggregation!
        // Deliberately omit `peer_server_identity` to match real SSH remote-servers.json entries.
        let _reg_b = client
            .post(format!("http://{}{}", hub_a.http_addr, remote_servers_api::ADMIN_PATH))
            .header("X-AgentsDock-Token", tok_a)
            .json(&serde_json::json!({
                "name": "Hub B Peer",
                "ssh_host": format!("http://{}", hub_b.http_addr),
                "install_dir": "~/.agentsdock-server",
                "remote_port": hub_b.http_addr.port(),
                "token": tok_b,
                "quic_host": "127.0.0.1",
                "quic_port": hub_b.quic_addr.port(),
                "quic_cert_fingerprint": hub_b.quic_cert_fingerprint,
            }))
            .send()
            .await
            .unwrap();
        assert!(_reg_b.status().is_success(), "unexpected remote reg status: {}", _reg_b.status());

        let chats_agg: serde_json::Value = client
            .get(format!("http://{}/api/cross-server/chats", hub_a.http_addr))
            .header("X-AgentsDock-Token", tok_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let servers_arr = chats_agg["servers"].as_array().unwrap();
        assert_eq!(servers_arr.len(), 2, "expected local + remote server in aggregated chats: {chats_agg}");
        let hub_b_entry = servers_arr
            .iter()
            .find(|s| s["server_identity"] == hub_b.server_identity)
            .expect("Hub B must be reported under its real /api/health server_identity");
        assert!(
            hub_b_entry["chats"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["id"] == sess_b1.id && c["cross_chat_handoff_supported"] == true),
            "Hub B chats must expose cross_chat_handoff_supported=true: {hub_b_entry}"
        );

        // Pair sess_a1 <-> sess_b1 via Hub A and verify bidirectional route installation.
        let pair_resp: serde_json::Value = client
            .post(format!("http://{}/api/cross-server/pairs", hub_a.http_addr))
            .header("X-AgentsDock-Token", tok_a)
            .json(&serde_json::json!({
                "source_server_identity": hub_a.server_identity,
                "source_session_id": sess_a1.id,
                "target_server_identity": hub_b.server_identity,
                "target_session_id": sess_b1.id,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pair_id = pair_resp["pair"]["pair_id"].as_str().unwrap().to_string();
        let route_a = hub_a
            .services
            .cross_server_mail
            .find_route_by_peer(&sess_a1.id, Some(&hub_b.server_identity), &sess_b1.id)
            .expect("Hub A must install local half of cross-server pair");
        let route_b = hub_b
            .services
            .cross_server_mail
            .find_route_by_peer(&sess_b1.id, Some(&hub_a.server_identity), &sess_a1.id)
            .expect("Hub B must receive remote half of cross-server pair");

        // Enqueue cross-server mail on Hub A -> live relay task pushes over QUIC into Hub B's inbox!
        let enq = hub_a
            .services
            .cross_server_mail
            .enqueue_outbox("mail", &pair_id, &route_a.route_id, &sess_a1.id, &hub_b.server_identity, &sess_b1.id, "cross-hub quic hello", None, None)
            .unwrap();
        let msg_id = enq["message_id"].as_str().unwrap().to_string();
        let mut delivered = false;
        for _ in 0..40 {
            let insp = hub_b.services.cross_server_mail.inspect_inbox(&[msg_id.clone()]);
            if insp[&msg_id]["present"] == true {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(delivered, "Hub A relay supervisor must automatically push mail over QUIC to Hub B inbox");

        // Reverse direction: Hub B -> Hub A pulled by Hub A's relay supervisor and recorded in mailbox + timeline!
        let rev = hub_b
            .services
            .cross_server_mail
            .enqueue_outbox("mail", &pair_id, &route_b.route_id, &sess_b1.id, &hub_a.server_identity, &sess_a1.id, "reply from hub b", None, None)
            .unwrap();
        let rev_id = rev["message_id"].as_str().unwrap().to_string();
        let _ = hub_a.services.cross_server_mail.deliver_due_outbox_once().await;
        let insp_a = hub_a.services.cross_server_mail.inspect_inbox(&[rev_id.clone()]);
        assert_eq!(insp_a[&rev_id]["present"], true, "Hub A relay must pull Hub B outbox into Hub A inbox");
        let a_evs = hub_a.store.load_all_events_asc(&sess_a1.id).unwrap();
        assert!(
            a_evs.iter().any(|e| e.event_type == "chat_conversation_message_received" && e.handoff_id.as_deref() == Some(rev_id.as_str())),
            "Hub A timeline must record inbound cross-server DM card"
        );

        // 4. Concurrent Group Chat wave dispatch (2 members x 120ms run in parallel < 550ms total incl 250ms coalesce).
        let g = hub_a
            .services
            .group_mgr
            .create_group(
                Some("Parallel Squad".into()),
                None,
                None,
                vec![
                    group_chats_api::MemberSpec { server_identity: None, session_id: sess_a1.id.clone(), title: None, backend: None },
                    group_chats_api::MemberSpec { server_identity: None, session_id: sess_a2.id.clone(), title: None, backend: None },
                ],
                Some(2),
            )
            .unwrap();
        let gid = g["id"].as_str().unwrap().to_string();
        // Use a dedicated isolated GroupChatManager to benchmark concurrent wave timing cleanly without racing the live pump.
        let iso_dir = tempfile::tempdir().unwrap();
        let iso_store = Arc::new(store::ServerStore::open(iso_dir.path().join("iso.sqlite3").to_str().unwrap(), "iso".into(), "tok".into()).unwrap());
        let is1 = iso_store.create_session(None, "M1".into(), agentsdock_proto::Backend::Claude, None, None, None, None).unwrap();
        let is2 = iso_store.create_session(None, "M2".into(), agentsdock_proto::Backend::Codex, None, None, None, None).unwrap();
        let iso_grp = group_chats_api::GroupChatManager::open(iso_store, iso_dir.path().to_path_buf()).unwrap();
        let ig = iso_grp
            .create_group(
                Some("Conc".into()),
                None,
                None,
                vec![
                    group_chats_api::MemberSpec { server_identity: None, session_id: is1.id.clone(), title: None, backend: None },
                    group_chats_api::MemberSpec { server_identity: None, session_id: is2.id.clone(), title: None, backend: None },
                ],
                Some(2),
            )
            .unwrap();
        let _ = iso_grp.send_user_message(ig["id"].as_str().unwrap(), "parallel ping", vec![], None).unwrap();
        let t0 = std::time::Instant::now();
        let done_n = iso_grp
            .run_dispatch_pump_concurrent_once(|_did, _gid, _mid, _srv, sid, _prompt, _rr| async move {
                tokio::time::sleep(Duration::from_millis(120)).await;
                Ok(format!("reply from {sid}"))
            })
            .await;
        let elapsed = t0.elapsed();
        assert_eq!(done_n, 2);
        // 250ms coalesce + ~120ms parallel (<< 250 + 240 = 490ms serial)
        assert!(elapsed < Duration::from_millis(460), "expected parallel group wave, took {:?}", elapsed);
        let _ = gid;

        // 5. SecurePeer disk-backed LRU cache writes to disk + recovers in_flight ledger entries.
        hub_a.services.secure_peer_mgr.cache.put("att-disk-key".into(), b"disk-backed-bytes".to_vec());
        assert_eq!(
            hub_a.services.secure_peer_mgr.cache.get("att-disk-key").as_deref(),
            Some(&b"disk-backed-bytes"[..])
        );
        let cache_dir = dir_a.path().join("secure-peers").join("cache");
        assert!(std::fs::read_dir(&cache_dir).unwrap().next().is_some(), "attachment cache must persist to disk");
        let _ = hub_a.services.secure_peer_mgr.ledger.record_idempotent("del-rec-1", "c1", &serde_json::json!({"k": 1})).unwrap();
        let _ = hub_a.services.secure_peer_mgr.ledger.transition("del-rec-1", "in_flight", None).unwrap();
        assert_eq!(hub_a.services.secure_peer_mgr.recover_on_startup(), 1);
        assert_eq!(hub_a.services.secure_peer_mgr.ledger.get("del-rec-1").unwrap().unwrap().state, "pending");

        hub_a.shutdown_and_wait(Duration::from_secs(5)).await;
        hub_b.shutdown_and_wait(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn canary_mode_imports_overdue_job_without_executing_or_appending_events() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(state_dir.join("sessions/sess_canary")).unwrap();
        std::fs::write(
            state_dir.join("sessions.json"),
            serde_json::json!({
                "sess_canary": {
                    "id": "sess_canary",
                    "title": "Canary Session",
                    "cwd": "/tmp",
                    "backend": "codex",
                    "created_at": "2026-12-07T00:00:00Z",
                    "updated_at": "2026-12-07T00:00:00Z",
                    "latest_event_seq": 1
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            state_dir.join("sessions/sess_canary/events.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"seq": 1, "type": "user_message", "ts": "2026-12-07T00:00:00Z", "text": "hello"})
            ),
        )
        .unwrap();
        std::fs::write(
            state_dir.join("jobs.json"),
            serde_json::json!({
                "jobs": [{
                    "id": "job_overdue",
                    "session_id": "sess_canary",
                    "title": "Overdue Loop",
                    "prompt": "must not run during canary",
                    "enabled": true,
                    "interval_seconds": 60,
                    "context_mode": "chat",
                    "loop": true,
                    "next_run_at": 1.0
                }]
            })
            .to_string(),
        )
        .unwrap();

        let srv = RunningServer::start_inner(
            ServerOptions {
                bind_http: "127.0.0.1:0".parse().unwrap(),
                bind_quic: "127.0.0.1:0".parse().unwrap(),
                state_dir,
                auth_token: "canary-tok".into(),
                server_name: "Canary".into(),
            },
            None,
            true,
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let jobs = srv.store.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "job_overdue");
        let events = srv.store.load_events_page("sess_canary", 0, None, 50).unwrap();
        assert_eq!(events.len(), 1, "canary mode must not append job_started/turn_started events");
        srv.shutdown_and_wait(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn end_to_end_engine_quic_reasoning_stream_and_session_archive_pauses_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let tok = "e2e-tok-0123456789";
        let srv = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir.path().join("srv"),
            auth_token: tok.into(),
            server_name: "E2EHub".into(),
        })
        .await
        .unwrap();
        srv.services.jobs_store.set_guards(Some(4096));

        let client = reqwest::Client::new();
        let sess = srv
            .store
            .create_session(None, "LiveReasoning".into(), agentsdock_proto::Backend::Gemini, None, Some("/tmp".into()), None, None)
            .unwrap();

        // 1. Real AgentsDockEngine syncing over QUIC receives ephemeral reasoning_summary_stream
        //    and projects it into timeline without persisting seq=0 into client SQLite.
        let engine_db = dir.path().join("client.sqlite3");
        let engine = Arc::new(agentsdock_core::engine::AgentsDockEngine::new(engine_db.to_str().unwrap()).unwrap());
        let profile = agentsdock_proto::ServerProfile {
            id: "p_e2e".into(),
            name: "E2E".into(),
            server_url: format!("http://{}", srv.http_addr),
            quic_addr: Some(srv.quic_addr.to_string()),
            cert_fingerprint_sha256: Some(srv.quic_cert_fingerprint.clone()),
            access_token: tok.into(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: agentsdock_proto::TransportKind::Adk2Quic,
            bandwidth_mode: agentsdock_proto::BandwidthMode::Auto,
        };
        use agentsdock_core::engine::EngineCommand;
        use agentsdock_core::timeline::TimelineRow;
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile }).ok);
        assert!(engine.dispatch(EngineCommand::SelectProfile { profile_id: "p_e2e".into() }).ok);
        assert!(engine
            .dispatch(EngineCommand::SelectSession {
                session_id: Some(sess.id.clone()),
                secondary_pane: false,
            })
            .ok);

        let (_cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel::<()>();
        srv.store.register_active_run(&sess.id, "run_q1", _cancel_tx);
        srv.store
            .append_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "turn_started".into(),
                    run_id: Some("run_q1".into()),
                    backend: Some(agentsdock_proto::Backend::Gemini),
                    prompt: Some("go on".into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        let after_seq = srv.store.max_event_seq(&sess.id).unwrap();
        srv.store
            .emit_runner_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "reasoning_delta".into(),
                    run_id: Some("run_q1".into()),
                    item_id: Some("gemini-thought-1".into()),
                    backend: Some(agentsdock_proto::Backend::Gemini),
                    text: Some("**Drafting jobs daemon**\n\nWiring wakeup notify.".into()),
                    reasoning_after_seq: Some(after_seq),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();

        let eng_bg = engine.clone();
        let sync1 = tokio::task::spawn_blocking(move || eng_bg.dispatch(EngineCommand::SyncNow))
            .await
            .unwrap();
        assert!(sync1.ok, "sync1 failed: {:?}", sync1.error);
        assert_eq!(sync1.data["transport"], "adk2_quic");

        let snap1 = engine.snapshot().unwrap();
        assert!(
            snap1.timeline.rows.iter().any(|r| matches!(
                r,
                TimelineRow::ReasoningTrace { summary, partial, .. }
                if summary == "Drafting jobs daemon" && *partial
            )),
            "expected live ephemeral reasoning_trace in engine snapshot: {:?}",
            snap1.timeline.rows
        );
        assert_eq!(
            snap1.timeline.latest_seq, after_seq,
            "ephemeral stream must not advance latest_seq"
        );

        // Complete the turn -> next SyncNow replaces live stream with durable reasoning_summary cleanly.
        srv.store
            .emit_runner_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "reasoning_summary".into(),
                    run_id: Some("run_q1".into()),
                    item_id: Some("gemini-thought-1".into()),
                    backend: Some(agentsdock_proto::Backend::Gemini),
                    text: Some("**Drafting jobs daemon**\n\nCompleted cleanly.".into()),
                    reasoning_after_seq: Some(after_seq),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        srv.store
            .append_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "turn_finished".into(),
                    run_id: Some("run_q1".into()),
                    backend: Some(agentsdock_proto::Backend::Gemini),
                    result_text: Some("All done.".into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        srv.store.finish_active_run(&sess.id, "run_q1");

        let eng_bg2 = engine.clone();
        let sync2 = tokio::task::spawn_blocking(move || eng_bg2.dispatch(EngineCommand::SyncNow))
            .await
            .unwrap();
        assert!(sync2.ok, "sync2 failed: {:?}", sync2.error);
        let snap2 = engine.snapshot().unwrap();
        let trace_rows2: Vec<&TimelineRow> = snap2
            .timeline
            .rows
            .iter()
            .filter(|r| matches!(r, TimelineRow::ReasoningTrace { .. }))
            .collect();
        assert_eq!(trace_rows2.len(), 1, "trace rows: {trace_rows2:?}");
        assert!(matches!(
            trace_rows2[0],
            TimelineRow::ReasoningTrace { partial: false, .. }
        ));
        tokio::task::spawn_blocking(move || drop(engine))
            .await
            .unwrap();

        // 2. Real HTTP PATCH /api/sessions/:id {archived: true} pauses active jobs;
        //    DELETE /api/sessions/:id deletes them cleanly.
        let created: serde_json::Value = client
            .post(format!("http://{}/api/sessions/{}/jobs", srv.http_addr, sess.id))
            .header("X-AgentsDock-Token", tok)
            .json(&serde_json::json!({
                "title": "Hourly Check",
                "prompt": "check health",
                "interval_seconds": 3600
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let jid = created["job"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["job"]["enabled"], true);

        let arch_resp = client
            .patch(format!("http://{}/api/sessions/{}", srv.http_addr, sess.id))
            .header("X-AgentsDock-Token", tok)
            .json(&serde_json::json!({ "archived": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(arch_resp.status(), reqwest::StatusCode::OK);
        let paused = srv.services.jobs_store.get_job(&jid).unwrap();
        assert!(!paused.enabled, "archiving chat over HTTP must pause its scheduled jobs");
        assert!(paused.next_run_at.is_none());

        let del_resp = client
            .delete(format!("http://{}/api/sessions/{}", srv.http_addr, sess.id))
            .header("X-AgentsDock-Token", tok)
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
        assert!(srv.services.jobs_store.get_job(&jid).is_none(), "deleting chat over HTTP must delete its jobs");
        assert!(srv.store.list_jobs().unwrap().is_empty());

        srv.shutdown_and_wait(Duration::from_secs(5)).await;
    }
}
