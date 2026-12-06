pub mod agent_authority;
pub mod auth_extractors;
pub mod auth_middleware;
pub mod canvas_api;
pub mod chat_shares;
pub mod claude_runner;
pub mod codex_app_server;
pub mod codex_routes;
pub mod config;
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
    pub http_router: axum::Router,
    shutdown_tx: broadcast::Sender<()>,
    shutdown_watch_tx: watch::Sender<bool>,
    task_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl RunningServer {
    pub async fn start(opts: ServerOptions) -> Result<Self> {
        Self::start_with_legacy_import(opts, None).await
    }

    pub async fn start_with_legacy_import(
        opts: ServerOptions,
        import_legacy_dir: Option<&Path>,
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
        let emergency_hub = emergency_api::EmergencyAlertHub::from_store_deferred(store.clone());
        let listener = tokio::net::TcpListener::bind(opts.bind_http).await?;
        let http_addr = listener.local_addr()?;
        store.set_http_port(http_addr.port());
        let app = http_compat::build_router_with_emergency_hub(store.clone(), emergency_hub.clone());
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

        // Reconcile persisted emergency alerts and pending group chat dispatches off the critical
        // startup path so cold boot with 200+ sessions stays sub-50ms.
        let em_store = store.clone();
        handles.push(tokio::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let active_emergencies = emergency_api::reconcile_emergency_alerts_on_startup(&em_store);
                em_store.set_unacknowledged_emergency_counts(&active_emergencies);
                if !active_emergencies.is_empty() {
                    let total: usize = active_emergencies.values().map(Vec::len).sum();
                    tracing::info!(
                        "Reconciled {} active emergency alert(s) across {} session(s) on startup",
                        total,
                        active_emergencies.len()
                    );
                }
                emergency_hub.apply_reconciled(active_emergencies);
                match group_chats_api::GroupChatManager::from_store(em_store.clone()) {
                    Ok(group_mgr) => {
                        em_store.set_group_chats_revision(group_mgr.revision());
                        let recovered = group_mgr.recover_on_startup();
                        if recovered > 0 {
                            tracing::info!(
                                "Recovered {} pending group chat dispatch(es) on startup",
                                recovered
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to open GroupChatManager on startup: {}", e);
                    }
                }
            })
            .await;
        }));

        // Spawn background host pressure monitor & scheduled jobs daemon.
        handles.push(host_monitor::spawn_host_monitor_loop(
            opts.state_dir.clone(),
            shutdown_watch_rx,
        ));
        let jobs_store = Arc::new(jobs_daemon::JobsStore::new(
            store.clone(),
            opts.state_dir.clone(),
        ));
        handles.push(jobs_daemon::spawn_jobs_daemon(
            jobs_store,
            shutdown_tx.subscribe(),
        ));

        // Recover queued turns asynchronously so startup stays sub-50ms.
        let q_store = store.clone();
        let q_state_dir = opts.state_dir.clone();
        handles.push(tokio::spawn(async move {
            let coord = queue_ops::QueueCoordinator::new(q_store, q_state_dir);
            let recovered = coord.recover_queued_turns_on_startup().await;
            if recovered > 0 {
                tracing::info!("Recovered {} queued turn(s) on startup", recovered);
            }
        }));

        let resumed_count = store.resume_interrupted_turns();
        if resumed_count > 0 {
            tracing::info!(
                "Resumed {} interrupted interactive turn(s) in original native sessions",
                resumed_count
            );
        }

        Ok(Self {
            http_addr,
            quic_addr,
            quic_cert_fingerprint,
            server_identity: store.server_identity().to_string(),
            store,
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
}
