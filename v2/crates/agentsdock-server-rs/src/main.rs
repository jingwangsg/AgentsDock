use agentsdock_server_rs::config::{
    agentsdock_setting, canonical_server_display_name, load_config_env, raise_nofile_limit,
    resolve_state_dir, GracefulShutdownCoordinator, StateDirLock, DEFAULT_NOFILE_LIMIT,
    RELEASE_VERSION,
};
use agentsdock_server_rs::{RunningServer, ServerOptions};
use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;

fn main() -> Result<()> {
    // Fast synchronous path for built-in Rust helper CLI (`agentsdock-server-rs helper ...`):
    // skips Tokio runtime & logging startup for sub-5ms execution over `$STATE_DIR/helper.sock`.
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).map(String::as_str) == Some("helper") {
        let code = agentsdock_server_rs::helper_cli::run_helper_cli(&raw_args[2..]);
        std::process::exit(code);
    }
    if raw_args.get(1).map(String::as_str) == Some("provider-mcp") {
        let code = agentsdock_server_rs::provider_mcp::run_provider_mcp_stdio();
        std::process::exit(code);
    }
    if raw_args.get(1).map(String::as_str) == Some("canvas") {
        let code = agentsdock_server_rs::canvas_api::run_canvas_check_cli(&raw_args[2..]);
        std::process::exit(code);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> Result<()> {
    // 1. Load ~/.config/agents-server/env BEFORE resolving any CLI/env settings.
    let loaded_env_keys = load_config_env();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    if !loaded_env_keys.is_empty() {
        tracing::info!(count = loaded_env_keys.len(), "Loaded config env defaults");
    }

    // 2. Raise RLIMIT_NOFILE to 16384 for high-concurrency WS/QUIC/SQLite workloads.
    match raise_nofile_limit(DEFAULT_NOFILE_LIMIT) {
        Ok((prev, cur)) if cur > prev => {
            tracing::info!(previous = prev, current = cur, "Raised RLIMIT_NOFILE");
        }
        Err(e) => {
            tracing::warn!("Could not raise RLIMIT_NOFILE to {}: {}", DEFAULT_NOFILE_LIMIT, e);
        }
        _ => {}
    }

    let default_bind_host =
        agentsdock_setting("AGENT_BIND").unwrap_or_else(|| "127.0.0.1".to_string());
    let default_bind_port =
        agentsdock_setting("AGENT_PORT").unwrap_or_else(|| "7850".to_string());
    let mut bind_host = default_bind_host;
    let mut bind_port = default_bind_port;
    let mut bind_http_explicit: Option<String> = None;
    let mut extra_http: Vec<String> = Vec::new();
    let mut bind_quic =
        agentsdock_setting("QUIC_BIND").unwrap_or_else(|| "127.0.0.1:7851".to_string());
    let mut state_dir = resolve_state_dir();
    let mut import_legacy_dir: Option<PathBuf> = None;
    let mut auth_token =
        agentsdock_setting("AGENTSDOCK_AGENT_TOKEN").unwrap_or_default();
    let mut server_name = canonical_server_display_name(
        agentsdock_setting("SERVER_NAME").as_deref(),
        Some("AgentsServer Rust v2"),
    )?;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "serve" => {}
            "--http" => {
                if let Some(v) = args.next() {
                    bind_http_explicit = Some(v);
                }
            }
            "--bind" => {
                if let Some(v) = args.next() {
                    bind_host = v;
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    bind_port = v;
                }
            }
            "--extra-http" => {
                if let Some(v) = args.next() {
                    extra_http.push(v);
                }
            }
            "--quic" => {
                if let Some(v) = args.next() {
                    bind_quic = v;
                }
            }
            "--state-dir" => {
                if let Some(v) = args.next() {
                    state_dir = PathBuf::from(v);
                }
            }
            "--token" => {
                if let Some(v) = args.next() {
                    auth_token = v;
                }
            }
            "--name" => {
                if let Some(v) = args.next() {
                    server_name = canonical_server_display_name(Some(&v), Some("AgentsServer Rust v2"))?;
                }
            }
            "--import-legacy-dir" => {
                if let Some(v) = args.next() {
                    import_legacy_dir = Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
    }

    let bind_http = bind_http_explicit.unwrap_or_else(|| format!("{bind_host}:{bind_port}"));

    // 3. Acquire exclusive 0700/0600 flock ownership of $STATE_DIR before opening SQLite or binding ports.
    let _state_lock = StateDirLock::acquire(&state_dir)?;

    let start = std::time::Instant::now();
    // 4. Start server, running --import-legacy-dir synchronously and fail-closed BEFORE binding listeners.
    let running = Arc::new(
        RunningServer::start_with_legacy_import(
            ServerOptions {
                bind_http: bind_http.parse()?,
                bind_quic: bind_quic.parse()?,
                state_dir,
                auth_token,
                server_name,
            },
            import_legacy_dir.as_deref(),
        )
        .await?,
    );

    let (extra_shutdown_tx, _) = broadcast::channel::<()>(4);
    let mut extra_handles = Vec::new();
    let mut bound_extras = Vec::new();
    for raw_addr in &extra_http {
        match raw_addr.parse::<std::net::SocketAddr>() {
            Ok(addr) => match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => {
                    let local = listener.local_addr()?;
                    let app = running.http_router.clone();
                    let mut rx = extra_shutdown_tx.subscribe();
                    extra_handles.push(tokio::spawn(async move {
                        let _ = axum::serve(
                            listener,
                            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                        )
                        .with_graceful_shutdown(async move {
                            let _ = rx.recv().await;
                        })
                        .await;
                    }));
                    bound_extras.push(local.to_string());
                }
                Err(e) => eprintln!("Warning: failed to bind --extra-http {}: {}", addr, e),
            },
            Err(e) => eprintln!("Warning: invalid --extra-http {}: {}", raw_addr, e),
        }
    }

    println!(
        "AgentsServer Rust v2 ({}) ready in {:.2}ms | http={} | extra_http=[{}] | quic={} | cert_fp={}",
        RELEASE_VERSION,
        start.elapsed().as_secs_f64() * 1000.0,
        running.http_addr,
        bound_extras.join(", "),
        running.quic_addr,
        running.quic_cert_fingerprint
    );

    // 5. Wait for SIGTERM or SIGINT and run bounded graceful shutdown phases.
    let shutdown = GracefulShutdownCoordinator::from_env();
    let signal_name = shutdown.wait_for_os_signal().await;
    tracing::info!(signal = signal_name, "Initiating graceful shutdown");

    let running_drain = running.clone();
    let extra_tx = extra_shutdown_tx.clone();
    let budget = shutdown.total_budget();
    let outcomes = shutdown
        .execute_phases(vec![
            (
                "retire_port_tunnels",
                Box::pin(async {
                    let _ = agentsdock_server_rs::port_tunnel::retire_all_tunnels().await;
                }),
            ),
            (
                "drain_extra_http",
                Box::pin(async move {
                    let _ = extra_tx.send(());
                    for h in extra_handles {
                        let _ = h.await;
                    }
                }),
            ),
            (
                "drain_primary_http_quic_and_daemons",
                Box::pin(async move {
                    running_drain.shutdown_and_wait(budget).await;
                }),
            ),
        ])
        .await;
    tracing::info!(?outcomes, "Graceful shutdown complete");
    Ok(())
}
