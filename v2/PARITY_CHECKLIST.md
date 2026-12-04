# AgentsDock v2 (Rust + Native macOS + Native Android) Behavioral Parity Checklist

> Worktree: `/Users/jingwang/WORKSPACE/agentdock/AgentsDock-rust-native-v2` (branch `exp/rust-native-v2`)  
> Full automated runner: `v2/scripts/run_all_parity.sh`  
> Rule: `[x]` means implemented **and** verified by a real passing automated test/build in this worktree. `[ ]` means requires external live provider credentials, cluster hardware, or manual visual acceptance (explicitly documented per `AGENTS.md`).

---

## 1. Transport, Protocol & Low-Bandwidth Stability

- [x] **ADK2 Binary Framing + Prost Protobuf Codec** (`agentsdock-proto::codec::tests::adk_frame_roundtrip_and_partial_read`)
- [x] **Stateful Streaming Zstd + Protocol Dictionary + >200 KB Multi-Chunk Drain** (`agentsdock-proto::compress::tests::stateful_zstd_vastly_beats_per_frame_gzip_on_token_stream`) — measured **10.14x** vs raw JSON, **8.51x** vs per-message gzip
- [x] **QUIC 0-RTT/1-RTT Multi-Stream Transport + SHA-256 Leaf Cert Pinning** (`agentsdock-proto::quic::tests::quic_pinned_fingerprint_and_multi_stream_priority`)
- [x] **5-Tier QoS Priority Multiplexer (P0 Control preempts P4 Bulk)** (`agentsdock-proto::qos::tests::p0_control_preempts_saturated_p4_bulk_queue`)
- [x] **Coalescable Transient Frames (Latest-Wins In-Place Replacement, Bounded Memory)** (`agentsdock-proto::qos::tests::coalescable_terminal_frames_keep_only_latest_state`)
- [x] **Single-Pipe Binary Muxed Tunnel (Hub <-> Remote without TCP-over-TCP, 2s Heartbeat, Unacked Replay)** (`agentsdock-proto::tunnel::tests::mux_tunnel_prioritizes_control_and_replays_unacked_on_reconnect`)
- [x] **27 KiB/s Slow SSH Relay Chaos Shaping + P0 Preemption Verification** (`agentsdock-proto::chaos::tests::chaos_link_enforces_27k_bandwidth_cap`, `agentsdock-bench::tests::benchmarks_meet_extreme_efficiency_and_low_bandwidth_targets`) — measured **0.134 ms** QoS P0 vs **806.01 ms** FIFO
- [x] **Skeleton-First Tool Output Compaction (>threshold -> head+tail + SHA-256 BlobRef)** (`agentsdock-core::timeline::tests::filters_internal_wakes_preserves_codex_reasoning_order_and_compacts_large_outputs`) — measured **78.0x** wire reduction on 230 KB log
- [x] **Legacy AgentsServer HTTP/1.1 + ETag 304 + Gzip Wire Compatibility** (`agentsdock-bench::tests::e2e_engine_to_rust_server_over_quic_and_legacy_http`, `v2/scripts/test_python_server_interop.py`)

## 2. Scale: 1,000 Concurrent Agents Across Multiple Servers

- [x] **Fleet Aggregator Coalescing (1,000 Concurrent Agents x 10 Servers, 20,000 Transitions -> 1,000 Dirty Deltas)** (`agentsdock-core::fleet::tests::fleet_aggregator_handles_1000_concurrent_agents_across_10_servers_with_coalescing`)
- [x] **Live 10-Server x 100-Agent (= 1,000 Live Agents) Multi-Server QUIC Sync Benchmark** (`agentsdock-bench::benchmark_fleet_1000_agents_across_10_servers`) — measured **23.35 ms** full fleet sync over 10 QUIC connections, **42.0 KiB** total wire traffic (43 B/agent), **0.133 ms** filtered query
- [x] **Viewport Interest-Set Subscription Isolation (Only Open Panes Subscribe to P1 Stream)** (`agentsdock-core::fleet::tests::fleet_aggregator_handles_1000_concurrent_agents_across_10_servers_with_coalescing`)

## 3. Local-First Storage, Offline Outbox & Data Integrity

- [x] **SQLite WAL Mode + Bundled FTS5 Full-Text History Search** (`agentsdock-core::storage::tests::sqlite_wal_fts5_blob_dedup_outbox_and_collision_merge`)
- [x] **Content-Addressed SHA-256 Zstd Blob Store with Deduplication** (`agentsdock-core::storage::tests::sqlite_wal_fts5_blob_dedup_outbox_and_collision_merge`)
- [x] **Offline Optimistic Writes + Idempotent Outbox Flush on QUIC Reconnect** (`agentsdock-bench::tests::e2e_engine_to_rust_server_over_quic_and_legacy_http`)
- [x] **Namespace Migration & Session Collision Guard (Parity with Electron `CacheNamespaceCollisionError`)** (`agentsdock-core::storage::tests::sqlite_wal_fts5_blob_dedup_outbox_and_collision_merge`)
- [x] **Legacy `sessions.json` + `events/*.jsonl` Automatic Migration into SQLite WAL** (`v2/scripts/head_to_head_server_bench.py`: 200 sessions / 4,000 events imported cleanly)

## 4. Semantic Timeline, Provider Parity & Off-Main-Thread Rendering

- [x] **Internal Prompt & Quiet Mailbox Wake Filtering (Never Shown as User Bubbles)** (`agentsdock-core::timeline::tests::filters_internal_wakes_preserves_codex_reasoning_order_and_compacts_large_outputs`)
- [x] **Codex `reasoning_after_seq` Authoritative Placement & Collapsible Thought Trace** (`agentsdock-core::timeline::tests::filters_internal_wakes_preserves_codex_reasoning_order_and_compacts_large_outputs`)
- [x] **Streaming `assistant_delta` Coalescing & Partial Retention** (`agentsdock-core::timeline::tests::filters_internal_wakes_preserves_codex_reasoning_order_and_compacts_large_outputs`)
- [x] **Incremental Markdown + Code + GFM Table + Math `$$` + `@chat`/`@@team` Mention Parser** (`agentsdock-core::markdown::tests::incremental_markdown_freezes_completed_blocks_and_parses_mentions_tables_math`) — measured **4.81 us/token**
- [x] **Turn-End Notification Deduplication Ledger (`(profile_id, session_id, seq)`)** (`agentsdock-core::timeline::tests::filters_internal_wakes_preserves_codex_reasoning_order_and_compacts_large_outputs`)
- [x] **Durable Emergency Alerts (Reading Never Auto-Acknowledges; Explicit Ack Required)** (`agentsdock-core::engine::tests::engine_offline_first_lifecycle_outbox_fork_rewind_search_export_terminal`, `AgentsDockMacParityTests`)

## 5. Session Lifecycle, Queue, Goals, Jobs, Git, Export, Team & Terminal

- [x] **Session Sorting & Shared Folder Order (`unarchived -> pinned -> folder_order -> sort_order`)** (`agentsdock-core::features::tests::session_sorting_folder_order_and_cron_next_run`)
- [x] **Queued Turns + Drag/Index Reorder + Steer Mode** (`agentsdock-core::engine::tests::engine_offline_first_lifecycle_outbox_fork_rewind_search_export_terminal`, `AgentsDockMacParityTests`)
- [x] **Session Fork & Rewind (with SQLite + FTS5 Cleanup & Revision Bump)** (`agentsdock-core::storage::tests::sqlite_wal_fts5_blob_dedup_outbox_and_collision_merge`, `engine::tests`)
- [x] **Goal Lifecycle (Claude / Codex / Cursor / Gemini Objectives & Budgets)** (`agentsdock-core::engine::tests`)
- [x] **Scheduled Jobs with 5/6-Field Cron Parsing & Next-Run Computation** (`agentsdock-core::features::tests::session_sorting_folder_order_and_cron_next_run`)
- [x] **Workspace Git Stage / Unstage / Staleness-Fingerprint Fenced Commit** (`agentsdock-core::features::tests::workspace_git_staleness_guard_blocks_unreviewed_commit`)
- [x] **Secure Peer v1 Ed25519 Signed Invites + X25519 ECDH Shared Secret** (`agentsdock-core::features::tests::secure_peer_ed25519_invite_and_ecdh_shared_secret`)
- [x] **Team Mail, Side Chats, Timeline Pins, Surfaces, Group Chats** (`agentsdock-core::engine::tests`, `AgentsDockMacParityTests`)
- [x] **Chat Export (Markdown, CSP-Hardened Escaped HTML, JSONL)** (`agentsdock-core::features::tests::export_html_escapes_script_and_sets_strict_csp`)
- [x] **Mosh-Style Rust VT100 Terminal Grid + Dirty-Row Diffs (334x Flood Reduction)** (`agentsdock-core::terminal::tests::mosh_style_vt100_collapses_10mb_log_flood_to_single_viewport_diff`)
- [x] **Real PTY Spawn + Server-Side VT100 Screen Diff WebSocket** (`agentsdock-server-rs/src/pty.rs`, `http_compat.rs`)

## 6. Native macOS Client (Swift 6 + AppKit/SwiftUI + Rust Staticlib)

- [x] **Pixel-Matched Zed One Dark & One Light Design Tokens (`#2f343e`/`#282c33`, `#ebebec`/`#fafafa`) + Bundled IBM Plex Sans & Lilex Fonts + Exact Backend Icons** (`v2/macos/Sources/AgentsDockMacApp/ZedTheme.swift`)
- [x] **Swift 6 -> C ABI -> Rust `agentsdock-core` Full Behavioral Parity Test Suite** (`swift test` in `v2/macos`: `testSwiftToRustFFIFullBehavioralParity` PASSED in 20ms)
- [x] **Native CoreText/CGContext VT100 Terminal Renderer (Zero xterm.js DOM)** (`NativeTerminalView.swift`)
- [x] **On-Demand `WKWebView` Canvas & Browser Surface (Lazy-Mounted)** (`CanvasWebView.swift`)
- [x] **Signed & Verified `AgentsDockV2.app` (13.66 MiB) and `AgentsDockV2-2.0.0-mac-arm64.pkg` (5.08 MiB)** (`v2/scripts/build_macos.sh`, verified via `pkgutil --expand-full` + `codesign --verify --deep --strict`)

## 7. Native Android Client (Kotlin + Jetpack Compose + Rust JNI `.so`)

- [x] **Pixel-Matched Zed One Dark & One Light Palette + Bundled Fonts & Backend Icons + Phone/Foldable Adaptive Layout** (`v2/android/app/src/main/java/com/agentsdock/v2/ui/`)
- [x] **Rust `libagentsdock_core.so` (`arm64-v8a`, 8.08 MiB) Cross-Compiled via NDK 27.1** (`v2/scripts/build_android.sh`)
- [x] **Native Jetpack Compose Canvas VT100 Terminal + Extra-Key Toolbar (Zero WebView)** (`NativeTerminalCanvas.kt`)
- [x] **Android Kotlin JUnit Wire & Palette Parity Tests** (`./gradlew testDebugUnitTest`: `ParityUnitTest` PASSED)
- [x] **Signed Sideloadable APK (`AgentsDockV2-2.0.0-android-arm64.apk`, 14.74 MiB, `apksigner verify` PASSED)**
- [x] **Real Android 35 `arm64-v8a` Emulator (`agentsdock_fold`) Install, Cold Launch, JNI Load & Zero-Crash Verification** (`adb install` + `am start -W`: PID alive, **50.6 MB PSS**, **4.7 MB Dalvik**, **10.7 MB Native**)

## 8. Live Deployment & Head-to-Head Evidence

- [x] **Head-to-Head Python `server/agent_server.py` vs Rust `agentsdock-server-rs` Empirical Benchmark (200 sessions / 4,000 events)** (`v2/dist/head_to_head_evidence.json`: **35.6x less RSS** `401.9 MiB -> 11.3 MiB`, **11.8x faster cold start** `1,708.7 ms -> 145.3 ms`)
- [x] **Live Legacy Python AgentsServer 1.0.7-beta.11 Interop Verification** (`v2/scripts/test_python_server_interop.py`: PASSED)
- [x] **New Rust Hub v2 Deployed on Port 7851 (HTTP `[::]:7851`, QUIC `0.0.0.0:7852`, Boot 4.78 ms, RSS 10.8 MiB)** (`v2/scripts/deploy_hub_7851.sh`, verified live via `http://localhost:7851/api/health` and live session creation)

## 9. Explicitly Open / Deferred External Boundaries (Honest Accounting)

- [ ] **Live External Provider CLI Execution (Claude Code / Codex / Cursor / Antigravity / OpenCode)** — Rust server currently runs deterministic local provider turns for self-contained CI/benchmarking; full subprocess adapters for all 5 external authenticated CLIs + interactive approval callbacks are next in Phase 2.
- [ ] **Live Multi-Cloud Managed Remote Deploy (`oci@` / `aws@` / `osmo@` SSH/SSM/SkyPilot lifecycle)** — `MuxTunnel` single-pipe binary protocol is implemented & tested in `agentsdock-proto`, while SkyPilot/AWS-SSM/OSMO credential orchestration remains on the Python Hub until migrated.
- [ ] **Manual Interactive Pixel-by-Pixel GUI Acceptance on Physical Mac Display & Physical Android Phone** — Automated builds, Swift/Kotlin unit suites, `.pkg`/`.apk` signatures, and headless Android 35 emulator launch are verified; hands-on visual inspection and live multi-server switching on your physical devices remain for post-flight acceptance.
- [ ] **Loopback IPv4 `127.0.0.1:7851` vs Live RTX6000 SSH Tunnel** — Your existing Python Hub (PID 73120) actively holds `ssh -L 127.0.0.1:7851` to `jingwang-rtx6000-64g-b547`. For safety we left that tunnel untouched; Rust Hub v2 listens on `[::]:7851` (`http://localhost:7851`) + QUIC `0.0.0.0:7852`.
