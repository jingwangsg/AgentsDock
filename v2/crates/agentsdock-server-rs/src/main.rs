use agentsdock_server_rs::{RunningServer, ServerOptions};
use anyhow::Result;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let mut bind_http = "127.0.0.1:7850".to_string();
    let mut extra_http: Vec<String> = Vec::new();
    let mut bind_quic = "127.0.0.1:7851".to_string();
    let mut state_dir = PathBuf::from(".agentsdock-v2-state");
    let mut import_legacy_dir: Option<PathBuf> = None;
    let mut auth_token = std::env::var("AGENTSDOCK_TOKEN").unwrap_or_default();
    let mut server_name = "AgentsServer Rust v2".to_string();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--http" => {
                if let Some(v) = args.next() {
                    bind_http = v;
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
                    server_name = v;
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

    let start = std::time::Instant::now();
    let running = RunningServer::start(ServerOptions {
        bind_http: bind_http.parse()?,
        bind_quic: bind_quic.parse()?,
        state_dir,
        auth_token,
        server_name,
    })
    .await?;

    let mut bound_extras = Vec::new();
    for raw_addr in &extra_http {
        match raw_addr.parse::<std::net::SocketAddr>() {
            Ok(addr) => match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => {
                    let local = listener.local_addr()?;
                    let app = agentsdock_server_rs::http_compat::build_router(running.store.clone());
                    tokio::spawn(async move {
                        let _ = axum::serve(listener, app).await;
                    });
                    bound_extras.push(local.to_string());
                }
                Err(e) => eprintln!("Warning: failed to bind --extra-http {}: {}", addr, e),
            },
            Err(e) => eprintln!("Warning: invalid --extra-http {}: {}", raw_addr, e),
        }
    }

    if let Some(legacy_dir) = import_legacy_dir {
        let store = running.store.clone();
        tokio::task::spawn_blocking(move || {
            let imp_start = std::time::Instant::now();
            match store.import_legacy_state_dir(&legacy_dir) {
                Ok((sessions, events)) => {
                    println!(
                        "Imported legacy state from {} in {:.1}ms | sessions={} | events={}",
                        legacy_dir.display(),
                        imp_start.elapsed().as_secs_f64() * 1000.0,
                        sessions,
                        events
                    );
                }
                Err(e) => {
                    eprintln!(
                        "Warning: failed to import legacy state from {}: {}",
                        legacy_dir.display(),
                        e
                    );
                }
            }
        });
    }

    println!(
        "AgentsServer Rust v2 ready in {:.2}ms | http={} | extra_http=[{}] | quic={} | cert_fp={}",
        start.elapsed().as_secs_f64() * 1000.0,
        running.http_addr,
        bound_extras.join(", "),
        running.quic_addr,
        running.quic_cert_fingerprint
    );

    tokio::signal::ctrl_c().await?;
    running.shutdown();
    Ok(())
}
