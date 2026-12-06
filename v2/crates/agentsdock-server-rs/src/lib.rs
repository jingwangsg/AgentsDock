pub mod agent_authority;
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
pub mod files_api;
pub mod gemini_acp;
pub mod gemini_history;
pub mod gemini_skills;
pub mod group_chats_api;
pub mod host_monitor;
pub mod http_compat;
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
pub mod terminal_tmux;
pub mod workspace_api;
pub mod workspace_git_api;
pub mod ws_close;

use agentsdock_proto::{QuicServer, QuicServerConfig};
use anyhow::Result;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;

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
    shutdown_tx: broadcast::Sender<()>,
}

impl RunningServer {
    pub async fn start(opts: ServerOptions) -> Result<Self> {
        std::fs::create_dir_all(&opts.state_dir)?;
        let db_path = opts.state_dir.join("agentsdock_v2.sqlite3");
        let store = Arc::new(store::ServerStore::open(
            db_path.to_str().unwrap(),
            opts.server_name.clone(),
            opts.auth_token.clone(),
        )?);

        // Auto-import legacy sessions.json / events/*.jsonl on first boot if present
        if opts.state_dir.join("sessions.json").exists() && store.session_count()? == 0 {
            let _ = store.import_legacy_state_dir(&opts.state_dir);
        }

        let quic_server = Arc::new(QuicServer::bind(QuicServerConfig {
            bind_addr: opts.bind_quic,
            server_name: "agentsdock.local".into(),
        })?);
        let quic_addr = quic_server.local_addr()?;
        let quic_cert_fingerprint = quic_server.cert_fingerprint_sha256().to_string();
        store.set_quic_port(quic_addr.port());
        store.set_quic_cert_fingerprint(quic_cert_fingerprint.clone());

        let (shutdown_tx, _) = broadcast::channel::<()>(4);

        // Spawn QUIC ADK2 server loop
        let quic_store = store.clone();
        let mut quic_rx = shutdown_tx.subscribe();
        let quic_srv_clone = quic_server.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = quic_api::serve_quic(quic_srv_clone.clone(), quic_store) => {}
                _ = quic_rx.recv() => {
                    quic_srv_clone.close();
                }
            }
        });

        // Spawn Axum HTTP/1.1 + WS Legacy Compatibility server
        let listener = tokio::net::TcpListener::bind(opts.bind_http).await?;
        let http_addr = listener.local_addr()?;
        let app = http_compat::build_router(store.clone());
        let mut http_rx = shutdown_tx.subscribe();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = http_rx.recv().await;
                })
                .await;
        });

        let resumed_count = store.resume_interrupted_turns();
        if resumed_count > 0 {
            tracing::info!("Resumed {} interrupted interactive turn(s) in original native sessions", resumed_count);
        }

        Ok(Self {
            http_addr,
            quic_addr,
            quic_cert_fingerprint,
            server_identity: store.server_identity().to_string(),
            store,
            shutdown_tx,
        })
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(());
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
