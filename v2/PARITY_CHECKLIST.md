# AgentsDock Hybrid Rust v2 (Option 3) Behavioral Parity & Verification Checklist

> Worktree: `/Users/jingwang/WORKSPACE/agentdock/AgentsDock-rust-native-v2` (branch `exp/rust-native-v2`, main worktree untouched)  
> Architecture: **Hybrid Option 3** — single-binary Rust Hub (`agentsdock-server-rs` on port `7851` HTTP / `7852` QUIC) + embedded shared Rust core (`agentsdock-core` via Node-API v8 `.node` in existing Electron desktop & JNI `.so` Expo module in existing React Native Android), preserving **100% pixel-identical existing UIs** and merging all latest `main` fixes.  
> Rule: `[x]` = implemented and verified by automated tests or live real-app execution in this worktree. `[ ]` = external boundary or non-blocking follow-up explicitly documented.

---

## 1. Security Hardening & Protocol Correctness (Review Agent Team Verified)

- [x] **Authenticated QUIC Control & Blob Envelopes** (`agentsdock-proto/src/codec.rs`, `agentsdock-server-rs/src/quic_api.rs`): `SyncReq`, `ControlCmd`, and `BlobChunk` all validate `store.authorize_token(...)` and return `401` on failure; `stop_session` calls `store.stop_active_run(&session_id)` to kill the live CLI subprocess.
- [x] **Real QUIC TLS 1.2/1.3 Signature Verification + Leaf SHA-256 Cert Pinning + 1.5s Connect Timeout** (`agentsdock-proto/src/quic.rs`, `store.rs`, `electron/src/main/server-client.ts`, `mobile-react/src/api/AgentServerClient.ts`): `PinnedFingerprintVerifier` delegates to `rustls::crypto::verify_tls12_signature` / `verify_tls13_signature`, `/api/health` advertises `capabilities.adk2_quic_v1.cert_fingerprint_sha256`, and both clients pin it on every QUIC sync.
- [x] **Non-Blocking Async N-API QUIC + Persistent Connection Pool + Tombstone Deletes** (`agentsdock-napi/src/lib.rs`, `agentsdock-core/src/sync.rs`, `store.rs`, `electron/src/main/server-client.ts`): `quicSyncDeltaJsonAsync` runs on libuv's worker thread (`napi_create_async_work`, zero Electron main-thread blocking); `DualTransportClient` reuses pooled `quinn::Connection` entries (dropping incremental sync to **0.57 ms p50**); `deleted_sessions_since_lsn` propagates `session_deletes` to both Electron and Android caches.
- [x] **Port Tunnel Security Parity (`agentsdock-port-tunnel-v1`)** (`http_compat.rs`, `store.rs`): Requires non-empty auth token (`403`), enforces `check_auth` (`401`), restricts non-loopback `?host=` strictly to verified `browser_*` surfaces (`403`), blocks link-local/metadata addresses, enforces global (64) and per-session (16) caps (`429`), and enforces 1 MiB max client frame size.
- [x] **Provider-Specific Permission Modes** (`providers.rs`, `store.rs`): Respects `claude_permission_mode`, `codex_sandbox_mode`, `cursor_permission_mode`, `gemini_permission_mode`, `opencode_permission_mode`, and `permission_mode` instead of unconditionally bypassing permissions; pinned by `providers::tests::respects_provider_specific_permission_modes`.
- [x] **Zero-Copy `Arc<SessionsCacheEntry>`, Post-Commit LSN Bump, Exact `has_more`, Route Auth Coverage** (`store.rs`, `http_compat.rs`): All 49 HTTP/WS route handlers check auth, `put_pin` binds path `session_id`/`pin_id`, `get_session` reports exact `events_omitted_before`/`events_omitted_after`/`has_more` (`get_session_reports_exact_omitted_counts_for_tail_and_delta_overflow`), and SQLite writes commit before `bump_lsn()`.

## 2. Shared Rust Core (`v2/`) & Protocol Benchmarks

- [x] **Full Rust Release Test Suite (`cargo test --workspace --release`)**: **23 / 23 PASSED** (`agentsdock-proto` 7/7, `agentsdock-core` 10/10, `agentsdock-server-rs` 4/4, `agentsdock-bench` 2/2).
- [x] **ADK2 Binary Framing + Prost Protobuf + Stateful Zstd + 5-Tier QoS + Single-Pipe MuxTunnel** (`agentsdock-proto`): Verified 10.14× streaming token compression vs raw JSON, 0.134 ms P0 preemption vs 806.01 ms FIFO on 27 KiB/s ChaosLink, and 1,000 live agents across 10 Rust servers in 23.35 ms (`42.0 KiB` total wire).
- [x] **SQLite WAL + FTS5 + Content-Addressed Zstd Blobs + Incremental Legacy Importer** (`agentsdock-core/src/storage.rs`): Losslessly imported live `~/.agentsdock` (`352–360` sessions, `818,229` events, all 9 folders, `249` archived flags, `5` scheduled jobs, folder order) in **378.6 ms** incremental catch-up with `ev.seq <= have_seq` skipping and zero touching of live Python Hub 7850.

## 3. External CLI Providers, Browser & Terminal Parity (Hub 7851)

- [x] **5 External CLI Subprocess Runners + Live Process Cancellation (`providers.rs`)**: Real subprocess spawning, NDJSON streaming, native resume ID persistence, and `POST /api/sessions/:id/stop` process kill for `claude` (2.1.336), `codex` (0.174.0), `cursor-agent` (2026.12.02), `agy`/`gemini` (1.5.24), and `opencode` (truthful unavailable probe when absent on host).
- [x] **Browser Surfaces + Bidirectional TCP-over-WebSocket Tunnel (`agentsdock-port-tunnel-v1`)**: Full Surfaces CRUD (`/api/surfaces`), Electron `BrowserProxy` SOCKS5 -> WebSocket -> Rust `tokio::net::TcpStream` verified live in Electron `<webview>` (`200 OK`, `electron_hybrid_7851_browser.png`), **2.62× faster p50** than Python 7850 (`2.15 ms` vs `5.63 ms`).
- [x] **Persistent Multi-Attach PTY Terminal + Server-Side VT100 `screen_diff`**: Real `portable-pty` shell with 256 KiB scrollback replay (`replay_bytes`), resize, windows, tmux list/capture, full macOS `PATH` (`/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`), verified live in Electron xterm.js (`electron_hybrid_7851_terminal.png`, zero shell errors), and **3,115× wire reduction** (`13.77 MB` raw -> `4,419 B` VT100 diff across 3 frames) on a live 20,000-line flood.

## 4. Pixel-Identical Electron Desktop & Android Mobile Hybrid Clients

- [x] **Electron Desktop (`electron/`)**:
  - `tsc --noEmit` (0 errors) + Vitest (`rust-core-bridge.test.ts`, `server-client.test.ts`, `service.test.ts`): **754 / 754 PASSED**.
  - Embedded ABI-stable Node-API v8 `electron/native/agentsdock_core.darwin-arm64.node` (8.2 MB) wired asynchronously via `tryQuicSyncDeltaAsync` + `fleetRemove` + 40ms dirty-key coalescer (`service.ts`).
  - Packaged & codesign-verified **`electron/dist/AgentsDock-0.2.0-176-mac-arm64.pkg`** (`145 MB`, `codesign --verify --deep --strict` valid on disk).
  - Live visual QA on Hub 7851 (`electron_hybrid_7851_dark.png`, `electron_hybrid_7851_light.png`, `electron_hybrid_7851_terminal.png`, `electron_hybrid_7851_browser.png`): **4 / 4 PASS**.
- [x] **Android Mobile (`mobile-react/`)**:
  - `tsc --noEmit` (0 errors) + history regression suite + Android platform & updater contracts: **11 / 11 + history PASSED**.
  - Cross-compiled panic-free `arm64-v8a` `libagentsdock_core.so` (9.08 MB) bundled inside Expo module `mobile-react/modules/agentsdock-rust-core/`, wired into `AgentServerClient.ts` (incremental ADK2 QUIC + pinned fingerprint + HTTP fallback) and `storage/cache.ts` (`set_pref`/`get_pref` SQLite WAL persistence).
  - Packaged signed **`mobile-react/build/AgentsDock-0.1.1-116-sideload.apk`** (`153 MB`, `lib/arm64-v8a/libagentsdock_core.so` verified inside APK).
  - Live install & visual verification on real `arm64-v8a` Android 35 foldable emulator (`agentsdock_fold`) against Hub 7851 (`android_hybrid_7851_connected.png` populated Codex chat, `android_hybrid_7851_chat_open.png` populated Antigravity chat through 10:39 AM): `libagentsdock_core.so (2.0.0-rust-jni-adk2)` loaded, SQLite WAL/FTS5 engine opened (`handle=1`), green `● local` + green `● Live`, zero warning banners, zero crashes.

## 5. Verified Head-to-Head A/B Summary (Live Python 7850 vs Rust 7851, `ab_v2_final_verified.json`)

| Metric | Python Hub 7850 | Rust Hub 7851 | Delta / Ratio |
|---|---:|---:|---:|
| Paired live server RSS (352–353 real sessions) | `528.25 MiB` | `65.55 MiB` | **8.06× lower RAM** (2.5–2.6× on earlier mid-load runs) |
| `GET /api/health` (30× mean / p50) | `14.81 ms` / `13.42 ms` (`18.7 KB` raw) | `0.57 ms` / `0.52 ms` (`2.2 KB` raw; 304: `0.35 ms`) | **25.98× faster** (includes 8.4× smaller payload) |
| `GET /api/sessions?summary=true` HTTP (30× mean / p50) | `6.78 ms` / `6.34 ms` (`37.3 KB` gzip) | `4.18 ms` / `4.14 ms` (`55.2 KB` gzip; 304: `0.24 ms`) | **1.62× faster HTTP** |
| ADK2 QUIC pooled incremental sync (`client_lsn=185`, 30×) | `6.78 ms` (`37.3 KB` gzip HTTP) | `0.57 ms` / `0.57 ms` (`914 B` wire) | **11.9× faster, 40.8× less wire** vs HTTP 200 |
| ADK2 QUIC pooled full sync (`client_lsn=0`, 352 chats, 15×) | `6.78 ms` (`37.3 KB` gzip HTTP) | `21.69 ms` mean / `12.65 ms` p50 (`57.9 KB` wire, `11.91×` vs raw) | Slower/wider on localhost cold sync (disclosed) |
| `GET /api/sessions/:id?limit=120` (30× mean / p50) | `5.98 ms` / `5.97 ms` | `3.69 ms` / `3.58 ms` | **1.62× faster mean, 1.67× faster p50** |
| Browser tunnel `agentsdock-port-tunnel-v1` (15× p50 / p95) | `5.63 ms` / `14.60 ms` | `2.15 ms` / `4.18 ms` | **2.62× faster p50, 3.49× faster p95** |
| Live 20,000-line Terminal flood (Rust raw vs VT100 diff) | — | `13.77 MB` raw -> `4.42 KB` diff (3 frames) | **3,115× wire reduction** (opt-in `screen_diff=true`) |

## 6. Explicitly Disclosed Boundaries & Non-Blocking Follow-Ups

- [ ] **External CLI Live Accounts on Host**: `codex` (`ok: true, finished: true`), `claude` & `cursor` emitted real `"PONG"` replies + persisted native resume IDs; `agy` (`1.5.25`, Antigravity) verified live end-to-end (Turn 1 `session/new` + Turn 2 `session/resume`) through the native Rust NVIDIA Inference Hub loopback gateway (`gemini_acp.rs`) using `~/.config/agents-server/gemini-inference-key` (`authenticate: gemini-api-key`, zero Google login prompt); `opencode` is not installed on this Mac (`available: false`).
- [ ] **Client-Side VT100 `screen_diff` Adoption & Multi-Arch Native Libs**: `screen_diff=true` is live on Rust Hub 7851, while Electron xterm.js and Android xterm WebView continue using raw binary terminal frames for 100% compatibility; native binaries currently ship `darwin-arm64` (`.node`) and `arm64-v8a` (`.so`), with non-arm64 hosts falling back cleanly to HTTP/JS.
- [ ] **Android QUIC Over `adb reverse` & Cache Housekeeping**: Emulator testing routed TCP via `adb reverse` (UDP 7852 is not forwarded by `adb reverse`, so Android exercised `libagentsdock_core.so` JNI load + SQLite WAL `set_pref`/`get_pref` + HTTP fallback); `cache.ts` LRU eviction / namespace purge mirroring into Rust SQLite and RAII `Drop` guards for port-tunnel slot release remain clean non-blocking follow-ups.
- [ ] **Multi-Cloud OCI/AWS/OSMO SSH/SSM Deploy Orchestration**: Remains on Python Hub 7850; Rust Hub 7851 runs alongside 7850 on `[::]:7851` + UDP `7852` without touching 7850 or its RTX6000 SSH tunnel (`127.0.0.1:7851`).
- [ ] **Native Side-Chat Carriers on Rust Hub**: `bd35d4c1` (Codex Side chat live model & reasoning effort sync on warm threads) is merged and verified in `server/`; Rust Hub 7851 intentionally does not yet advertise `capabilities.side_questions` until native side-chat carriers are ported to Rust.

## 7. Latest `main` Follow-Up Sync (`bd35d4c1`, 2026-12-05)

- [x] **Merged `main` (`bd35d4c1`) + working-tree sync**: `CodexSideChat` warm-thread model/effort/serviceTier tracking + `server/` cursor/rewind parity (`test_side_chat_carriers`, `test_gemini_self_recovery`, `test_gemini_gateway`, `test_original_turn_recovery`, `test_cursor_local_import`, `test_session_rewind` verified).
- [x] **Rust Hub v2 `/api/health` `runtimes` diagnostics (`6424d699`)**: Added `Health.runtimes` populated from `discover_installed_providers()` (`claude`, `codex`, `cursor`, `gemini`, `opencode`), matching Desktop/Mobile `runtime-catalog.ts` readiness checks.
- [x] **Rust Hub v2 Antigravity self-recovery (`6424d699`, `c1caba81`, `41450d92`)**: Added `strip_gemini_warning_banner_line`, `gemini_transient_error_label`, bounded backoff (`15/30/60/120/180/300 s`, reset on tool/clean-text progress), `--resume` + `"go on"` continuation, `GEMINI_TURN_TIMEOUT_SECONDS` (default `0` = unbounded), and immediate cancel during backoff.
- [x] **Rust Hub v2 interrupted-turn startup recovery (`5ae6c870`)**: Added `AGENTSDOCK_RESUME_INTERRUPTED_TURNS` opt-in (`capabilities.local_interrupted_turn_resume_v1`), durable crash-stop markers (`recovered_after_restart: true`, `local_resume_enrolled: true`), explicit manual-Stop fence (`_stop_recovery_through_seq`), and idle-only original-session continuation (`purpose: "restart_resume"`, `provider_generated: true`, `prompt: ""`, `resumed_from_run_id`, `resumed_from_seq`).
- [x] **Rust Hub v2 NVIDIA Inference Hub gateway + `agy acp` JSON-RPC 2.0 driver (`gemini_acp.rs`)**: Replaced raw `agy -p` with the original loopback gateway (`~/.config/agents-server/gemini-inference-key` / `AGENTSDOCK_GEMINI_INFERENCE_KEY` -> `https://inference-api.nvidia.com`, constant-time per-run token auth, `Origin` block, `gcp/google/` + `-preview` model rewrite, streaming SSE, transient 5xx/network retries) and `agy acp --disable-telemetry` (`initialize` -> `authenticate: gemini-api-key` -> `session/new|resume` -> `session/set_config_option` -> `session/set_mode` -> `session/prompt`, isolated `.agentsdock-sessions/<id>` app-data dir + WAL-checkpointed sync-back). Verified `10/10` `agentsdock-server-rs` unit/integration tests and live 2-turn `agy 1.5.25` E2E (`PONG` + `session/resume`).
- [x] **Verification**: Rust workspace release tests **27/27 PASS** (`cargo test --workspace --release`) + `agentsdock-server-rs` **10/10 PASS** (incl. gateway + ACP tests); Electron `tsc --noEmit` + 10 targeted Vitest suites **409/409 PASS**; Mobile React `tsc --noEmit` + history + 11/11 Android contracts + 36/36 `src/lib` tests **PASS**.
