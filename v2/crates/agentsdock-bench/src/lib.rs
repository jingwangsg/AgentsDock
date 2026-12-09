use agentsdock_core::markdown::IncrementalMarkdownCache;
use agentsdock_core::timeline::compact_event_for_bandwidth;
use agentsdock_core::VirtualTerminal;
use agentsdock_proto::compress::{gzip_stateless, StreamZstdDecoder, StreamZstdEncoder};
use agentsdock_proto::{
    Backend, ChaosConfig, ChaosLink, Event, FrameFlags, MuxTunnel, Priority, TunnelConfig,
};
use agentsdock_server_rs::{RunningServer, ServerOptions};
use anyhow::Result;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub cold_start_200_sessions_ms: f64,
    pub stream_raw_json_bytes: usize,
    pub stream_per_msg_gzip_bytes: usize,
    pub stream_adk2_stateful_zstd_bytes: usize,
    pub stream_compression_ratio_vs_raw: f64,
    pub stream_compression_ratio_vs_gzip: f64,
    pub skeleton_raw_bytes: usize,
    pub skeleton_wire_bytes: usize,
    pub skeleton_reduction_factor: f64,
    pub vt100_flood_raw_bytes: usize,
    pub vt100_flood_diff_bytes: usize,
    pub vt100_reduction_factor: f64,
    pub qos_27k_p0_preempt_ms: f64,
    pub qos_27k_fifo_blocked_ms: f64,
    pub markdown_stream_avg_us_per_token: f64,
    pub fleet_1000_agents_10_servers_sync_ms: f64,
    pub fleet_1000_agents_coalesced_wire_bytes: usize,
    pub fleet_1000_agents_snapshot_ms: f64,
}

pub async fn run_all_benchmarks() -> Result<BenchmarkReport> {
    // 1. Cold start with 200 sessions & 10,000 events pre-populated in SQLite WAL
    let tmp = tempfile::tempdir()?;
    {
        let boot = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse()?,
            bind_quic: "127.0.0.1:0".parse()?,
            state_dir: tmp.path().to_path_buf(),
            auth_token: "bench-tok".into(),
            server_name: "Bench".into(),
        })
        .await?;
        for s in 0..200 {
            let sess = boot.store.create_session(
                None,
                format!("Session {}", s),
                Backend::Claude,
                Some("General".into()),
                None,
                None,
                None,
            )?;
            for e in 0..50 {
                boot.store.append_event(
                    &sess.id,
                    Event {
                        event_type: if e % 2 == 0 {
                            "user_message".into()
                        } else {
                            "assistant_message".into()
                        },
                        prompt: if e % 2 == 0 {
                            Some(format!("Bench prompt {} in session {}", e, s))
                        } else {
                            None
                        },
                        text: if e % 2 == 1 {
                            Some(format!("Bench reply {} in session {}", e, s))
                        } else {
                            None
                        },
                        ..Default::default()
                    },
                    4096,
                )?;
            }
        }
        boot.shutdown();
    }
    let start_boot = Instant::now();
    let restarted = RunningServer::start(ServerOptions {
        bind_http: "127.0.0.1:0".parse()?,
        bind_quic: "127.0.0.1:0".parse()?,
        state_dir: tmp.path().to_path_buf(),
        auth_token: "bench-tok".into(),
        server_name: "Bench".into(),
    })
    .await?;
    assert_eq!(restarted.store.session_count()?, 200);
    let cold_start_200_sessions_ms = start_boot.elapsed().as_secs_f64() * 1000.0;
    restarted.shutdown();

    // 2. Streaming compression benchmark (500 realistic token delta frames)
    let mut enc = StreamZstdEncoder::new(3)?;
    let mut dec = StreamZstdDecoder::new()?;
    let mut stream_raw_json_bytes = 0usize;
    let mut stream_per_msg_gzip_bytes = 0usize;
    let mut stream_adk2_stateful_zstd_bytes = 0usize;
    for i in 0..500 {
        let msg = format!(
            r#"{{"seq":{},"id":"evt_{:06}","session_id":"sess_26b42e03d91f4471","type":"assistant_delta","ts":"2026-12-04T15:00:{:02}Z","run_id":"run_84f2a","backend":"claude","text":"step {} analyzing QUIC stream priority and zstd sliding window "}}"#,
            i + 1,
            i + 1,
            i % 60,
            i
        );
        let raw = msg.as_bytes();
        let gz = gzip_stateless(raw)?;
        let z = enc.compress_frame(raw)?;
        assert_eq!(dec.decompress_frame(&z)?, raw);
        stream_raw_json_bytes += raw.len();
        stream_per_msg_gzip_bytes += gz.len();
        stream_adk2_stateful_zstd_bytes += z.len();
    }

    // 3. Skeleton-first tool output compaction (200 KB Bash build output)
    let mut big_ev = Event {
        seq: 1,
        id: "evt_big".into(),
        session_id: "sess_1".into(),
        event_type: "tool_result".into(),
        ts: "2026-12-04T15:00:00Z".into(),
        tool_name: Some("Bash".into()),
        output: Some("compiling crate agentsdock_core module_xyz ... ok\n".repeat(4500)),
        ..Default::default()
    };
    let skeleton_raw_bytes = serde_json::to_vec(&big_ev)?.len();
    let _blob = compact_event_for_bandwidth(&mut big_ev, 2048);
    let skeleton_wire_bytes = serde_json::to_vec(&big_ev)?.len();

    // 4. Mosh-style VT100 terminal flood reduction (20,000 ANSI lines)
    let mut vt = VirtualTerminal::new("bench_term", 120, 36);
    let mut vt100_flood_raw_bytes = 0usize;
    for i in 0..20_000 {
        let line = format!("\x1b[36m[step {:05}]\x1b[0m loss=0.{:04} throughput=128.4 tok/s\r\n", i, 9999 - (i % 9000));
        vt100_flood_raw_bytes += line.len();
        vt.process_bytes(line.as_bytes());
    }
    let diff = vt.take_diff(false);
    let vt100_flood_diff_bytes = serde_json::to_vec(&diff)?.len();

    // 5. Real 27 KiB/s ChaosLink QoS P0 preemption vs FIFO bulk saturation
    let qos_27k_p0_preempt_ms = measure_27k_p0_latency(true).await?;
    let qos_27k_fifo_blocked_ms = measure_27k_p0_latency(false).await?;

    // 6. Incremental Markdown streaming parse latency (500 tokens appended)
    let mut md_cache = IncrementalMarkdownCache::default();
    let mut doc = "# Performance Report\n\n```rust\nfn main() { println!(\"hello\"); }\n```\n\n| Metric | Value |\n|---|---|\n| Startup | 12ms |\n\n".to_string();
    let md_start = Instant::now();
    for i in 0..500 {
        doc.push_str(&format!("token_{} ", i));
        if i % 40 == 39 {
            doc.push_str("\n\n");
        }
        let _ = md_cache.update(&doc);
    }
    let markdown_stream_avg_us_per_token = md_start.elapsed().as_secs_f64() * 1_000_000.0 / 500.0;

    // 7. 1,000 Concurrent Agents across 10 Independent Live Rust Servers (100 agents/server)
    let (fleet_1000_agents_10_servers_sync_ms, fleet_1000_agents_coalesced_wire_bytes, fleet_1000_agents_snapshot_ms) =
        benchmark_fleet_1000_agents_across_10_servers().await?;

    Ok(BenchmarkReport {
        cold_start_200_sessions_ms,
        stream_raw_json_bytes,
        stream_per_msg_gzip_bytes,
        stream_adk2_stateful_zstd_bytes,
        stream_compression_ratio_vs_raw: stream_raw_json_bytes as f64
            / stream_adk2_stateful_zstd_bytes as f64,
        stream_compression_ratio_vs_gzip: stream_per_msg_gzip_bytes as f64
            / stream_adk2_stateful_zstd_bytes as f64,
        skeleton_raw_bytes,
        skeleton_wire_bytes,
        skeleton_reduction_factor: skeleton_raw_bytes as f64 / skeleton_wire_bytes as f64,
        vt100_flood_raw_bytes,
        vt100_flood_diff_bytes,
        vt100_reduction_factor: vt100_flood_raw_bytes as f64 / vt100_flood_diff_bytes as f64,
        qos_27k_p0_preempt_ms,
        qos_27k_fifo_blocked_ms,
        markdown_stream_avg_us_per_token,
        fleet_1000_agents_10_servers_sync_ms,
        fleet_1000_agents_coalesced_wire_bytes,
        fleet_1000_agents_snapshot_ms,
    })
}

/// Real multi-server load benchmark: spawns 10 independent Rust AgentsServer instances,
/// launches 100 concurrent agents on each (= 1,000 live agents simultaneously), syncs all
/// 10 servers concurrently via ADK2 QUIC + Stateful Zstd into FleetAggregator, and measures
/// wall-clock sync latency, compressed wire footprint, and snapshot speed.
pub async fn benchmark_fleet_1000_agents_across_10_servers() -> Result<(f64, usize, f64)> {
    use agentsdock_core::{FleetAggregator, LocalStore};
    use agentsdock_proto::{BandwidthMode, ServerProfile, TransportKind};

    let mut dirs = Vec::new();
    let mut servers = Vec::new();
    for s in 0..10 {
        let dir = tempfile::tempdir()?;
        let srv = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse()?,
            bind_quic: "127.0.0.1:0".parse()?,
            state_dir: dir.path().to_path_buf(),
            auth_token: format!("fleet-tok-{}", s),
            server_name: format!("Cluster-{}", s),
        })
        .await?;
        for a in 0..100 {
            let sess = srv.store.create_session(
                None,
                format!("Cluster {} Agent {:03}", s, a),
                if a % 2 == 0 { Backend::Claude } else { Backend::Codex },
                Some(format!("Pool-{}", a % 5)),
                None,
                Some("Opus 4.8".into()),
                Some("high".into()),
            )?;
            srv.store.append_event(
                &sess.id,
                Event {
                    event_type: "turn_started".into(),
                    run_id: Some(format!("run_{}_{}", s, a)),
                    prompt: Some(format!("Running training worker {}-{}", s, a)),
                    ..Default::default()
                },
                4096,
            )?;
        }
        dirs.push(dir);
        servers.push(srv);
    }

    let fleet = Arc::new(FleetAggregator::new());
    let local = Arc::new(LocalStore::open(":memory:")?);
    let sync_start = Instant::now();

    // Sync all 10 servers concurrently over 10 independent QUIC connections (NOT 1,000 sockets!)
    let mut handles = Vec::new();
    for (idx, srv) in servers.iter().enumerate() {
        let profile = ServerProfile {
            id: format!("srv_{}", idx),
            name: format!("Cluster-{}", idx),
            server_url: format!("http://{}", srv.http_addr),
            quic_addr: Some(srv.quic_addr.to_string()),
            cert_fingerprint_sha256: Some(srv.quic_cert_fingerprint.clone()),
            access_token: format!("fleet-tok-{}", idx),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::Adk2Quic,
            bandwidth_mode: BandwidthMode::Constrained,
        };
        let qaddr = srv.quic_addr;
        let fleet_c = fleet.clone();
        let local_c = local.clone();
        handles.push(tokio::spawn(async move {
            let transport = agentsdock_core::DualTransportClient::new()?;
            let delta = transport.sync_quic_delta(&profile, qaddr, 0, Vec::new()).await?;
            let wire_in = transport.metrics.lock().bytes_wire_in as usize;
            for raw_s in &delta.session_upserts_json {
                if let Ok(sess) = serde_json::from_slice::<agentsdock_proto::Session>(raw_s) {
                    fleet_c.ingest_session(&profile.id, &sess);
                    local_c.upsert_session(&profile.id, &sess)?;
                }
            }
            Ok::<usize, anyhow::Error>(wire_in)
        }));
    }

    let mut total_wire = 0usize;
    for h in handles {
        total_wire += h.await??;
    }
    let sync_ms = sync_start.elapsed().as_secs_f64() * 1000.0;

    let snap_start = Instant::now();
    let stats = fleet.stats();
    let running_top = fleet.query_filtered("running", 50);
    let snap_ms = snap_start.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(stats.total_servers, 10);
    assert_eq!(stats.total_agents, 1000);
    assert_eq!(stats.running_agents, 1000);
    assert_eq!(running_top.len(), 50);

    for srv in servers {
        srv.shutdown();
    }
    drop(dirs);

    Ok((sync_ms, total_wire, snap_ms))
}

async fn measure_27k_p0_latency(use_qos_priority: bool) -> Result<f64> {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let (a_r, a_w) = tokio::io::split(a);
    let (b_r, b_w) = tokio::io::split(b);
    let shaped_w = ChaosLink::new(a_w, ChaosConfig::slow_ssh_relay_27k());

    let client = Arc::new(MuxTunnel::new(TunnelConfig {
        heartbeat_interval: Duration::from_secs(30),
        dead_timeout: Duration::from_secs(60),
        ..Default::default()
    }));
    let server = Arc::new(MuxTunnel::new(TunnelConfig {
        heartbeat_interval: Duration::from_secs(30),
        dead_timeout: Duration::from_secs(60),
        ..Default::default()
    }));

    let (srv_tx, mut srv_rx) = mpsc::channel(256);
    let (cli_tx, _cli_rx) = mpsc::channel(64);

    let c = client.clone();
    let c_task = tokio::spawn(async move { c.run_pipe(a_r, shaped_w, cli_tx).await });
    let s = server.clone();
    let s_task = tokio::spawn(async move { s.run_pipe(b_r, b_w, srv_tx).await });

    // Saturate with 20 KiB of bulk chunks (~740ms at 27 KiB/s)
    for i in 0..10 {
        client.send_frame(
            Priority::P4BackgroundBulk,
            FrameFlags::NONE,
            4,
            Bytes::from(vec![b'B'; 2048]),
            None,
        );
        let _ = i;
    }

    // Immediately inject a terminal keystroke / cancel command
    let sent_at = Instant::now();
    let prio = if use_qos_priority {
        Priority::P0Control
    } else {
        Priority::P4BackgroundBulk
    };
    client.send_frame(prio, FrameFlags::NONE, 1, Bytes::from_static(b"CTRL_C"), None);

    let latency_ms = loop {
        let frame = srv_rx.recv().await.unwrap();
        if frame.payload.as_ref() == b"CTRL_C" {
            break sent_at.elapsed().as_secs_f64() * 1000.0;
        }
    };

    c_task.abort();
    s_task.abort();
    Ok(latency_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_core::{AgentsDockEngine, EngineCommand};
    use agentsdock_proto::{BandwidthMode, ServerProfile, TransportKind};

    #[tokio::test]
    async fn e2e_engine_to_rust_server_over_quic_and_legacy_http() {
        std::env::set_var("AGENTSDOCK_MOCK_PROVIDER", "1");
        let dir = tempfile::tempdir().unwrap();
        let srv = RunningServer::start(ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: dir.path().to_path_buf(),
            auth_token: "secret-v2-token".into(),
            server_name: "E2E Rust Hub".into(),
        })
        .await
        .unwrap();

        let http_url = format!("http://{}", srv.http_addr);
        let quic_addr = srv.quic_addr.to_string();
        let fp = srv.quic_cert_fingerprint.clone();

        // Run client engine on a blocking thread (Engine uses its own internal Tokio runtime, just like Swift/Android callers)
        let res = tokio::task::spawn_blocking(move || {
            let engine = AgentsDockEngine::new(":memory:").unwrap();

            // 1. Configure ADK2 QUIC profile with pinned TLS cert fingerprint
            let prof_res = engine.dispatch(EngineCommand::UpsertProfile {
                profile: ServerProfile {
                    id: "rust_hub".into(),
                    name: "E2E Rust Hub".into(),
                    server_url: http_url.clone(),
                    quic_addr: Some(quic_addr),
                    cert_fingerprint_sha256: Some(fp),
                    access_token: "secret-v2-token".into(),
                    server_identity: None,
                    ssh_host: None,
                    hidden: false,
                    preferred_transport: TransportKind::Adk2Quic,
                    bandwidth_mode: BandwidthMode::Constrained,
                },
            });
            assert!(prof_res.ok);
            assert!(engine
                .dispatch(EngineCommand::SelectProfile {
                    profile_id: "rust_hub".into(),
                })
                .ok);

            // 2. Create session & send turn OFFLINE -> queued in outbox
            let created = engine.dispatch(EngineCommand::CreateSession {
                title: "QUIC Parity Session".into(),
                backend: Backend::Claude,
                folder: Some("Research".into()),
                cwd: Some("/tmp".into()),
                model: Some("Opus 4.8".into()),
                effort: Some("high".into()),
            });
            assert!(created.ok);
            let sid = created.data["id"].as_str().unwrap().to_string();

            assert!(engine
                .dispatch(EngineCommand::SendTurn {
                    session_id: sid.clone(),
                    prompt: "Test idempotent QUIC sync".into(),
                    mode: "start".into(),
                    client_request_id: Some("idem_quic_1".into()),
                    chat_references: Vec::new(),
                })
                .ok);

            // 3. SyncNow over QUIC -> flushes outbox + pulls server events in 1 RTT!
            let sync1 = engine.dispatch(EngineCommand::SyncNow);
            assert!(sync1.ok, "sync1 failed: {:?}", sync1.error);
            assert_eq!(sync1.data["transport"], "adk2_quic");
            assert!(sync1.data["outbox_flushed"].as_u64().unwrap() >= 2);

            let snap = engine.snapshot().unwrap();
            assert_eq!(snap.outbox_count, 0);
            assert!(snap.timeline.rows.len() >= 2);
            assert!(snap.rendered_markdown_by_seq.values().any(|blocks| !blocks.is_empty()));

            // 4. Test Legacy HTTP/1.1 + ETag 304 compatibility profile against same server
            assert!(engine
                .dispatch(EngineCommand::UpsertProfile {
                    profile: ServerProfile {
                        id: "legacy_http".into(),
                        name: "Legacy Compat".into(),
                        server_url: http_url,
                        quic_addr: None,
                        cert_fingerprint_sha256: None,
                        access_token: "secret-v2-token".into(),
                        server_identity: None,
                        ssh_host: None,
                        hidden: false,
                        preferred_transport: TransportKind::LegacyHttpWs,
                        bandwidth_mode: BandwidthMode::Auto,
                    },
                })
                .ok);
            assert!(engine
                .dispatch(EngineCommand::SelectProfile {
                    profile_id: "legacy_http".into(),
                })
                .ok);
            let sync2 = engine.dispatch(EngineCommand::SyncNow);
            assert!(sync2.ok, "legacy sync failed: {:?}", sync2.error);
            assert!(engine.snapshot().unwrap().sessions.iter().any(|s| s.id == sid));
        })
        .await;
        res.unwrap();
        srv.shutdown();
    }

    #[tokio::test]
    async fn benchmarks_meet_extreme_efficiency_and_low_bandwidth_targets() {
        let rep = run_all_benchmarks().await.unwrap();
        assert!(
            rep.cold_start_200_sessions_ms < 500.0,
            "cold start too slow: {:.1}ms",
            rep.cold_start_200_sessions_ms
        );
        assert!(
            rep.stream_compression_ratio_vs_raw > 6.0,
            "expected >6x streaming compression, got {:.2}x",
            rep.stream_compression_ratio_vs_raw
        );
        assert!(
            rep.skeleton_reduction_factor > 50.0,
            "expected >50x skeleton reduction, got {:.1}x",
            rep.skeleton_reduction_factor
        );
        assert!(
            rep.vt100_reduction_factor > 100.0,
            "expected >100x VT100 reduction, got {:.1}x",
            rep.vt100_reduction_factor
        );
        assert!(
            rep.qos_27k_p0_preempt_ms < rep.qos_27k_fifo_blocked_ms * 0.5,
            "P0 QoS ({:.1}ms) must be <50% of FIFO ({:.1}ms) on 27 KiB/s link",
            rep.qos_27k_p0_preempt_ms,
            rep.qos_27k_fifo_blocked_ms
        );
        assert!(
            rep.markdown_stream_avg_us_per_token < 500.0,
            "incremental markdown too slow: {:.1}us/token",
            rep.markdown_stream_avg_us_per_token
        );
    }
}
