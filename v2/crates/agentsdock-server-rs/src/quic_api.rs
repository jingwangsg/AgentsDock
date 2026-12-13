use crate::auth_middleware::constant_time_eq_str;
use crate::store::ServerStore;
use agentsdock_core::timeline::{client_safe_event_json, compact_event_for_bandwidth};
use agentsdock_proto::{
    codec::{
        wire_envelope, AdkFrame, BlobChunkFrame, ControlCommand, ControlReply, PushEvent,
        SubscribeEventsReq, SyncDeltaBatch, TerminalFrame, WireEnvelope, ADK2_MAGIC,
        FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD,
    },
    compress::{
        StreamZstdDecoder, DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES,
        PRE_AUTH_MAX_DECOMPRESSED_FRAME_BYTES,
    },
    quic::{AdkQuicStreamWriter, QuicServer},
    Backend, FrameFlags, Job, PinnedItem, Priority,
};
use anyhow::{anyhow, bail, Result};
use bytes::BytesMut;
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub const PRE_AUTH_MAX_FRAME_BYTES: usize = PRE_AUTH_MAX_DECOMPRESSED_FRAME_BYTES; // 64 KiB
pub const MAX_BLOB_UPLOAD_BYTES: usize = 64 * 1024 * 1024; // 64 MiB
const SYNC_EVENTS_PAGE_LIMIT: usize = 200;
const FOLDER_ORDER_LIMIT: usize = 1000;
const PROFILE_SERVER: &str = "server";

pub async fn serve_quic(server: Arc<QuicServer>, store: Arc<ServerStore>) {
    serve_quic_with_router(server, store, None, None).await;
}

pub async fn serve_quic_with_db(
    server: Arc<QuicServer>,
    store: Arc<ServerStore>,
    db_path: Option<PathBuf>,
) {
    serve_quic_with_router(server, store, db_path, None).await;
}

pub async fn serve_quic_with_router(
    server: Arc<QuicServer>,
    store: Arc<ServerStore>,
    db_path: Option<PathBuf>,
    http_router: Option<axum::Router>,
) {
    while let Some(incoming) = server.accept().await {
        let store_conn = store.clone();
        let db_conn = db_path.clone();
        let router_conn = http_router.clone();
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            while let Ok((send, recv)) = conn.accept_bi().await {
                let store_stream = store_conn.clone();
                let db_stream = db_conn.clone();
                let router_stream = router_conn.clone();
                tokio::spawn(async move {
                    let _ = handle_quic_stream(send, recv, store_stream, db_stream, router_stream).await;
                });
            }
        });
    }
}

/// ADK2 framed stream reader seeded with the 4 magic bytes already read during
/// stream-type dispatch (`b"ADKF"` federation vs `b"ADK2"` client streams).
struct PrefixedAdkStreamReader {
    recv: quinn::RecvStream,
    decoder: StreamZstdDecoder,
    buf: BytesMut,
    max_frame_bytes: usize,
}

impl PrefixedAdkStreamReader {
    fn with_prefix(
        recv: quinn::RecvStream,
        prefix: &[u8; 4],
        max_frame_bytes: usize,
    ) -> Result<Self> {
        if prefix != &ADK2_MAGIC {
            bail!("invalid ADK2 frame magic: {:?}", prefix);
        }
        let cap = max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
        let mut buf = BytesMut::with_capacity(cap.min(64 * 1024).max(FRAME_HEADER_LEN));
        buf.extend_from_slice(prefix);
        Ok(Self {
            recv,
            decoder: StreamZstdDecoder::with_max_frame_bytes(cap)?,
            buf,
            max_frame_bytes: cap,
        })
    }

    fn set_max_frame_bytes(&mut self, max_frame_bytes: usize) {
        let cap = max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
        self.max_frame_bytes = cap;
        self.decoder.set_max_frame_bytes(cap);
    }

    async fn read_frame(&mut self) -> Result<Option<(AdkFrame, Vec<u8>)>> {
        let mut chunk = [0u8; 16 * 1024];
        let wire_cap = self.max_frame_bytes.min(MAX_FRAME_PAYLOAD);
        loop {
            if let Some(frame) = AdkFrame::decode_from_buf_with_limit(&mut self.buf, wire_cap)? {
                let raw = if frame.header.flags.has(FrameFlags::ZSTD_STREAM) {
                    self.decoder
                        .decompress_frame_with_limit(&frame.payload, self.max_frame_bytes)?
                } else {
                    if frame.payload.len() > self.max_frame_bytes {
                        bail!(
                            "ADK2 uncompressed frame exceeds {} byte limit: {}",
                            self.max_frame_bytes,
                            frame.payload.len()
                        );
                    }
                    frame.payload.to_vec()
                };
                return Ok(Some((frame, raw)));
            }
            if self.buf.len() > FRAME_HEADER_LEN + wire_cap {
                bail!("ADK2 stream buffer exceeded frame limit");
            }
            match self.recv.read(&mut chunk).await? {
                Some(n) if n > 0 => self.buf.extend_from_slice(&chunk[..n]),
                Some(_) => continue,
                None => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    return Err(anyhow!("truncated ADK2 frame at QUIC stream EOF"));
                }
            }
        }
    }
}

async fn read_stream_magic(recv: &mut quinn::RecvStream) -> Result<Option<[u8; 4]>> {
    let mut magic = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match recv.read(&mut magic[filled..]).await? {
            Some(0) => continue,
            Some(n) => filled += n,
            None if filled == 0 => return Ok(None),
            None => bail!("truncated QUIC stream magic ({filled}/4 bytes)"),
        }
    }
    Ok(Some(magic))
}

fn is_valid_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_persisted_deleted_sessions(db_path: Option<&Path>, after_lsn: u64) -> Vec<String> {
    if after_lsn == 0 {
        return Vec::new();
    }
    let Some(path) = db_path else { return Vec::new() };
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT session_id FROM deleted_sessions WHERE profile_id = ?1 AND lsn > ?2 ORDER BY lsn ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![PROFILE_SERVER, after_lsn as i64], |r| {
        r.get::<_, String>(0)
    }) else {
        return Vec::new();
    };
    rows.filter_map(|r| r.ok()).collect()
}

fn persist_deleted_session_tombstone(db_path: Option<&Path>, session_id: &str, lsn: u64) {
    let Some(path) = db_path else { return };
    let Ok(conn) = rusqlite::Connection::open(path) else { return };
    let _ = conn.execute(
        "INSERT INTO deleted_sessions (profile_id, session_id, lsn, deleted_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(profile_id, session_id) DO UPDATE SET lsn = excluded.lsn, deleted_at = excluded.deleted_at",
        rusqlite::params![PROFILE_SERVER, session_id, lsn as i64, Utc::now().to_rfc3339()],
    );
}

fn delete_queued_turn_in_sqlite(db_path: Option<&Path>, session_id: &str, queued_id: &str) -> Result<usize> {
    let Some(path) = db_path else { return Ok(0) };
    let conn = rusqlite::Connection::open(path)?;
    let n = conn.execute(
        "DELETE FROM queued_turns WHERE profile_id = ?1 AND session_id = ?2 AND id = ?3",
        rusqlite::params![PROFILE_SERVER, session_id, queued_id],
    )?;
    Ok(n)
}

fn delete_job_in_sqlite(db_path: Option<&Path>, job_id: &str) -> Result<usize> {
    let Some(path) = db_path else { return Ok(0) };
    let conn = rusqlite::Connection::open(path)?;
    let n = conn.execute(
        "DELETE FROM jobs WHERE profile_id = ?1 AND id = ?2",
        rusqlite::params![PROFILE_SERVER, job_id],
    )?;
    Ok(n)
}

async fn send_control_reply(writer: &mut AdkQuicStreamWriter, reply: ControlReply) -> Result<()> {
    let out = WireEnvelope { body: Some(wire_envelope::Body::ControlReply(reply)) };
    writer.write_payload(&out.to_bytes(), FrameFlags::FINAL).await?;
    writer.finish().await
}

async fn handle_quic_stream(
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    store: Arc<ServerStore>,
    db_path: Option<PathBuf>,
    http_router: Option<axum::Router>,
) -> Result<()> {
    let Some(magic) = read_stream_magic(&mut recv).await? else {
        return Ok(());
    };
    if magic == crate::federation_quic::FEDERATION_STREAM_MAGIC {
        return crate::federation_quic::handle_federation_stream(send, recv, store, http_router)
            .await;
    }

    // Enforce strict 64 KiB pre-auth frame ceiling BEFORE token verification (anti-OOM DoS).
    let mut reader = PrefixedAdkStreamReader::with_prefix(recv, &magic, PRE_AUTH_MAX_FRAME_BYTES)?;
    let Some((frame, raw)) = reader.read_frame().await? else {
        return Ok(());
    };
    let env = WireEnvelope::from_bytes(&raw)?;
    let mut writer =
        AdkQuicStreamWriter::new(send, frame.header.priority, frame.header.stream_id, true)?;

    match env.body {
        Some(wire_envelope::Body::SyncReq(req)) => {
            if !store.authorize_token(Some(&req.auth_token)) {
                return send_control_reply(
                    &mut writer,
                    ControlReply {
                        client_request_id: String::new(),
                        ok: false,
                        status_code: 401,
                        error: "unauthorized".into(),
                        body_json: Vec::new(),
                    },
                )
                .await;
            }
            let store_bg = store.clone();
            let db_path_bg = db_path.clone();
            let reply = tokio::task::spawn_blocking(move || -> Result<WireEnvelope> {
                // load-bearing: snapshot server_global_lsn BEFORE reading session_upserts_json
                // so concurrent writes at L2 > L1 are never missed in (L1, L2].
                let snapshot_lsn = store_bg.global_lsn();
                let session_upserts_json =
                    store_bg.list_sessions_summary_json_since_lsn(req.client_global_lsn)?;

                let mut events_json = Vec::new();
                let mut has_more = false;
                let threshold = req.skeleton_threshold_bytes as usize;
                for cursor in &req.open_sessions {
                    let mut evs = store_bg.load_events_page(
                        &cursor.session_id,
                        cursor.after_seq,
                        None,
                        SYNC_EVENTS_PAGE_LIMIT + 1,
                    )?;
                    if evs.len() > SYNC_EVENTS_PAGE_LIMIT {
                        has_more = true;
                        evs.truncate(SYNC_EVENTS_PAGE_LIMIT);
                    }
                    for mut ev in evs {
                        if threshold > 0 {
                            if let Some((_sha, raw_bytes)) =
                                compact_event_for_bandwidth(&mut ev, threshold)
                            {
                                let _ = store_bg.put_blob(&raw_bytes, Some("text/plain"));
                            }
                        }
                        let serialized = serde_json::to_string(&ev)?;
                        if let Some(safe) = client_safe_event_json(&serialized, &cursor.session_id) {
                            events_json.push(safe.into_bytes());
                        }
                    }
                    if req.include_reasoning_stream {
                        if let Some(snap) = store_bg.reasoning_stream_snapshot_if_active(&cursor.session_id) {
                            let serialized = serde_json::to_string(&snap)?;
                            if let Some(safe) = client_safe_event_json(&serialized, &cursor.session_id) {
                                events_json.push(safe.into_bytes());
                            }
                        }
                    }
                }

                let mut deleted_set: BTreeSet<String> = store_bg
                    .deleted_sessions_since_lsn(req.client_global_lsn)
                    .into_iter()
                    .collect();
                if db_path_bg.as_deref() != store_bg.db_path() {
                    for persisted in
                        read_persisted_deleted_sessions(db_path_bg.as_deref(), req.client_global_lsn)
                    {
                        deleted_set.insert(persisted);
                    }
                }
                let session_deletes: Vec<String> = deleted_set.into_iter().collect();

                let health_json = Some(store_bg.health_json_bytes()?.to_vec());
                Ok(WireEnvelope {
                    body: Some(wire_envelope::Body::SyncDelta(SyncDeltaBatch {
                        server_global_lsn: snapshot_lsn,
                        session_upserts_json,
                        session_deletes,
                        events_json,
                        health_json,
                        has_more,
                    })),
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("sync delta task panicked: {e}"))??;
            writer.write_payload(&reply.to_bytes(), FrameFlags::FINAL).await?;
            writer.finish().await?;
        }

        Some(wire_envelope::Body::ControlCmd(cmd)) => {
            let reply = if !store.authorize_token(Some(&cmd.auth_token)) {
                ControlReply {
                    client_request_id: cmd.client_request_id,
                    ok: false,
                    status_code: 401,
                    error: "unauthorized".into(),
                    body_json: Vec::new(),
                }
            } else {
                execute_control_cmd(&store, db_path.as_deref(), cmd).await
            };
            send_control_reply(&mut writer, reply).await?;
        }

        Some(wire_envelope::Body::BlobChunk(first_chunk)) => {
            let reply = handle_blob_upload(&store, &mut reader, first_chunk).await;
            send_control_reply(&mut writer, reply).await?;
        }

        Some(wire_envelope::Body::Terminal(first_frame)) => {
            handle_terminal_stream(&store, &mut reader, &mut writer, first_frame).await?;
        }

        Some(wire_envelope::Body::SubscribeEvents(req)) => {
            handle_subscribe_events_stream(&store, &mut reader, &mut writer, req).await?;
        }

        _ => {}
    }

    Ok(())
}

async fn handle_blob_upload(
    store: &Arc<ServerStore>,
    reader: &mut PrefixedAdkStreamReader,
    first_chunk: BlobChunkFrame,
) -> ControlReply {
    let req_sha = first_chunk.sha256.clone();
    if !store.authorize_token(Some(&first_chunk.auth_token)) {
        return ControlReply {
            client_request_id: req_sha,
            ok: false,
            status_code: 401,
            error: "unauthorized".into(),
            body_json: Vec::new(),
        };
    }
    reader.set_max_frame_bytes(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
    let err = |status_code: u32, msg: &str| ControlReply {
        client_request_id: req_sha.clone(),
        ok: false,
        status_code,
        error: msg.to_string(),
        body_json: Vec::new(),
    };

    if !req_sha.is_empty() && !is_valid_sha256_hex(&req_sha) {
        return err(400, "invalid blob sha256");
    }
    let expected_total = first_chunk.total_size;
    if expected_total as usize > MAX_BLOB_UPLOAD_BYTES {
        return err(413, "blob exceeds 64 MiB limit");
    }
    let mut buf = Vec::with_capacity((expected_total as usize).min(256 * 1024));
    let mut current = first_chunk;
    loop {
        if current.offset != buf.len() as u64 {
            return err(400, "non-contiguous blob chunk offset");
        }
        if current.total_size != expected_total {
            return err(400, "inconsistent blob total_size");
        }
        if !req_sha.is_empty() && !current.sha256.is_empty() && current.sha256 != req_sha {
            return err(400, "inconsistent blob sha256");
        }
        if buf.len().saturating_add(current.data.len()) > MAX_BLOB_UPLOAD_BYTES {
            return err(413, "blob exceeds 64 MiB limit");
        }
        buf.extend_from_slice(&current.data);
        if current.is_last {
            break;
        }
        match reader.read_frame().await {
            Ok(Some((_f, raw))) => match WireEnvelope::from_bytes(&raw) {
                Ok(WireEnvelope { body: Some(wire_envelope::Body::BlobChunk(next)) }) => {
                    if !next.auth_token.is_empty() && !store.authorize_token(Some(&next.auth_token)) {
                        return err(401, "unauthorized");
                    }
                    current = next;
                }
                _ => return err(400, "expected continuation BlobChunk frame"),
            },
            Ok(None) => return err(400, "truncated chunked blob stream before is_last"),
            Err(e) => return err(400, &format!("blob chunk read failed: {e}")),
        }
    }
    if expected_total > 0 && buf.len() as u64 != expected_total {
        return err(400, "blob byte length does not match total_size");
    }
    let actual_sha = hex::encode(Sha256::digest(&buf));
    if !req_sha.is_empty() && !constant_time_eq_str(&actual_sha, &req_sha.to_ascii_lowercase()) {
        return err(400, "blob sha256 mismatch");
    }
    match store.put_blob(&buf, None) {
        Ok(stored_sha) => ControlReply {
            client_request_id: req_sha,
            ok: true,
            status_code: 200,
            error: String::new(),
            body_json: serde_json::json!({ "sha256": stored_sha, "size": buf.len() })
                .to_string()
                .into_bytes(),
        },
        Err(e) => err(500, &e.to_string()),
    }
}

async fn handle_terminal_stream(
    store: &Arc<ServerStore>,
    reader: &mut PrefixedAdkStreamReader,
    writer: &mut AdkQuicStreamWriter,
    first: TerminalFrame,
) -> Result<()> {
    if !store.authorize_token(Some(&first.auth_token)) {
        return send_control_reply(
            writer,
            ControlReply {
                client_request_id: String::new(),
                ok: false,
                status_code: 401,
                error: "unauthorized".into(),
                body_json: Vec::new(),
            },
        )
        .await;
    }
    if first.session_id.trim().is_empty() {
        return send_control_reply(
            writer,
            ControlReply {
                client_request_id: String::new(),
                ok: false,
                status_code: 400,
                error: "session_id is required".into(),
                body_json: Vec::new(),
            },
        )
        .await;
    }
    reader.set_max_frame_bytes(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
    let session_id = first.session_id.clone();
    let cwd = store
        .get_session(&session_id)
        .ok()
        .flatten()
        .and_then(|s| s.cwd);
    let cols = if first.cols > 0 { first.cols as u16 } else { 100 };
    let rows = if first.rows > 0 { first.rows as u16 } else { 30 };
    let pty = store.get_or_spawn_pty(&session_id, cols, rows, cwd.as_deref())?;
    let mut raw_rx = pty.subscribe_raw();

    apply_terminal_frame(&pty, &first);
    send_terminal_diff(writer, &session_id, &pty, true).await?;

    loop {
        tokio::select! {
            incoming = reader.read_frame() => {
                match incoming {
                    Ok(Some((_frame, raw))) => {
                        if let Ok(WireEnvelope { body: Some(wire_envelope::Body::Terminal(tf)) }) = WireEnvelope::from_bytes(&raw) {
                            if !tf.auth_token.is_empty() && !store.authorize_token(Some(&tf.auth_token)) {
                                break;
                            }
                            apply_terminal_frame(&pty, &tf);
                            if tf.kind == 2 || tf.kind == 3 {
                                if send_terminal_diff(writer, &session_id, &pty, tf.kind == 2).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            out = raw_rx.recv() => {
                match out {
                    Ok(_) => {
                        if send_terminal_diff(writer, &session_id, &pty, false).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if send_terminal_diff(writer, &session_id, &pty, true).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    let _ = writer.finish().await;
    Ok(())
}

async fn write_push_event(writer: &mut AdkQuicStreamWriter, ev: PushEvent) -> Result<()> {
    let env = WireEnvelope {
        body: Some(wire_envelope::Body::PushEvent(ev)),
    };
    writer
        .write_payload(&env.to_bytes(), FrameFlags::NONE)
        .await
        .map(|_| ())
}

async fn handle_subscribe_events_stream(
    store: &Arc<ServerStore>,
    reader: &mut PrefixedAdkStreamReader,
    writer: &mut AdkQuicStreamWriter,
    first: SubscribeEventsReq,
) -> Result<()> {
    if !store.authorize_token(Some(&first.auth_token)) {
        return send_control_reply(
            writer,
            ControlReply {
                client_request_id: String::new(),
                ok: false,
                status_code: 401,
                error: "unauthorized".into(),
                body_json: Vec::new(),
            },
        )
        .await;
    }
    reader.set_max_frame_bytes(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);

    // Subscribe BEFORE snapshotting global_lsn so no concurrent publish is missed.
    let mut sum_rx = store.subscribe_session_changes();
    let mut wire_rx = store.subscribe_wire_events();
    let mut session_filter: BTreeSet<String> = first
        .session_ids
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect();
    let mut include_summaries = first.include_summaries;
    let mut threshold = first.skeleton_threshold_bytes as usize;

    write_push_event(
        writer,
        PushEvent {
            kind: "global_lsn".into(),
            server_global_lsn: store.global_lsn(),
            session_id: String::new(),
            payload_json: Vec::new(),
        },
    )
    .await?;

    // Immediately deliver any active ephemeral reasoning streams for subscribed sessions.
    for sid in &session_filter {
        if let Some(snap) = store.reasoning_stream_snapshot_if_active(sid) {
            if let Ok(serialized) = serde_json::to_string(&snap) {
                if let Some(safe) = client_safe_event_json(&serialized, sid) {
                    if write_push_event(
                        writer,
                        PushEvent {
                            kind: "timeline_event".into(),
                            server_global_lsn: store.global_lsn(),
                            session_id: sid.clone(),
                            payload_json: safe.into_bytes(),
                        },
                    )
                    .await
                    .is_err()
                    {
                        return Ok(());
                    }
                }
            }
        }
    }

    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(25));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // consume immediate first tick

    loop {
        tokio::select! {
            incoming = reader.read_frame() => {
                match incoming {
                    Ok(Some((_frame, raw))) => {
                        if let Ok(WireEnvelope { body: Some(wire_envelope::Body::SubscribeEvents(upd)) }) = WireEnvelope::from_bytes(&raw) {
                            if !upd.auth_token.is_empty() && !store.authorize_token(Some(&upd.auth_token)) {
                                break;
                            }
                            session_filter = upd.session_ids.into_iter().filter(|s| !s.trim().is_empty()).collect();
                            include_summaries = upd.include_summaries;
                            threshold = upd.skeleton_threshold_bytes as usize;
                            for sid in &session_filter {
                                if let Some(snap) = store.reasoning_stream_snapshot_if_active(sid) {
                                    if let Ok(serialized) = serde_json::to_string(&snap) {
                                        if let Some(safe) = client_safe_event_json(&serialized, sid) {
                                            if write_push_event(
                                                writer,
                                                PushEvent {
                                                    kind: "event".into(),
                                                    server_global_lsn: store.global_lsn(),
                                                    session_id: sid.clone(),
                                                    payload_json: safe.into_bytes(),
                                                },
                                            )
                                            .await
                                            .is_err()
                                            {
                                                return Ok(());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            sum = sum_rx.recv() => {
                match sum {
                    Ok(crate::store::SessionChangeEvent::Summary(sess)) => {
                        if include_summaries {
                            if let Ok(payload_json) = serde_json::to_vec(&sess) {
                                if write_push_event(writer, PushEvent {
                                    kind: "session_summary".into(),
                                    server_global_lsn: store.global_lsn(),
                                    session_id: sess.id,
                                    payload_json,
                                }).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(crate::store::SessionChangeEvent::Reordered(_) | crate::store::SessionChangeEvent::Deleted(_))
                    | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if write_push_event(writer, PushEvent {
                            kind: "global_lsn".into(),
                            server_global_lsn: store.global_lsn(),
                            session_id: String::new(),
                            payload_json: Vec::new(),
                        }).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            ev = wire_rx.recv() => {
                match ev {
                    Ok(wire) => {
                        if wire.hidden_from_client {
                            continue;
                        }
                        if !session_filter.is_empty() && !session_filter.contains(&wire.session_id) {
                            continue;
                        }
                        let payload_json = if threshold > 0 && wire.safe_json.len() > threshold {
                            if let Ok(mut parsed) = serde_json::from_slice::<agentsdock_proto::Event>(&wire.safe_json) {
                                if let Some((_sha, raw_bytes)) = compact_event_for_bandwidth(&mut parsed, threshold) {
                                    let _ = store.put_blob(&raw_bytes, Some("text/plain"));
                                }
                                let serialized = serde_json::to_string(&parsed).unwrap_or_default();
                                match client_safe_event_json(&serialized, &wire.session_id) {
                                    Some(s) => s.into_bytes(),
                                    None => continue,
                                }
                            } else {
                                wire.safe_json.to_vec()
                            }
                        } else {
                            wire.safe_json.to_vec()
                        };
                        if write_push_event(writer, PushEvent {
                            kind: "timeline_event".into(),
                            server_global_lsn: store.global_lsn(),
                            session_id: wire.session_id.clone(),
                            payload_json,
                        }).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if write_push_event(writer, PushEvent {
                            kind: "global_lsn".into(),
                            server_global_lsn: store.global_lsn(),
                            session_id: String::new(),
                            payload_json: Vec::new(),
                        }).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = heartbeat.tick() => {
                if write_push_event(writer, PushEvent {
                    kind: "heartbeat".into(),
                    server_global_lsn: store.global_lsn(),
                    session_id: String::new(),
                    payload_json: Vec::new(),
                }).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = writer.finish().await;
    Ok(())
}

fn apply_terminal_frame(pty: &crate::pty::PtySession, tf: &TerminalFrame) {
    match tf.kind {
        0 if !tf.data.is_empty() => {
            let _ = pty.write_input(&tf.data);
        }
        2 if tf.cols > 0 && tf.rows > 0 => {
            let _ = pty.resize(tf.cols as u16, tf.rows as u16);
        }
        _ => {}
    }
}

async fn send_terminal_diff(
    writer: &mut AdkQuicStreamWriter,
    session_id: &str,
    pty: &crate::pty::PtySession,
    force_full: bool,
) -> Result<()> {
    let diff = pty.take_screen_diff(force_full);
    if !force_full && diff.changed_rows.is_empty() {
        return Ok(());
    }
    let data = serde_json::to_vec(&diff)?;
    let env = WireEnvelope {
        body: Some(wire_envelope::Body::Terminal(TerminalFrame {
            session_id: session_id.to_string(),
            kind: 3, // vt_screen_diff_json
            cols: diff.cols as u32,
            rows: diff.rows as u32,
            generation: diff.generation,
            data,
            auth_token: String::new(),
        })),
    };
    writer
        .write_payload(&env.to_bytes(), FrameFlags::NONE)
        .await
        .map(|_| ())?;
    Ok(())
}

async fn execute_control_cmd(
    store: &Arc<ServerStore>,
    db_path: Option<&Path>,
    cmd: ControlCommand,
) -> ControlReply {
    let parsed: serde_json::Value =
        serde_json::from_slice(&cmd.body_json).unwrap_or(serde_json::Value::Null);

    let res: std::result::Result<Vec<u8>, (u32, String)> = async {
        match cmd.action.as_str() {
        "create_session" => {
            let requested_id = parsed
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    let s = cmd.session_id.trim();
                    (!s.is_empty()).then(|| s.to_string())
                });
            if let Some(ref req_id) = requested_id {
                if !is_valid_session_id(req_id) {
                    return Err((400, "invalid session id".into()));
                }
            }
            let title = parsed
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("New chat")
                .to_string();
            let backend: Backend = parsed
                .get("backend")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(Backend::Claude);
            let folder = parsed.get("folder").and_then(|v| v.as_str()).map(ToString::to_string);
            let cwd = parsed.get("cwd").and_then(|v| v.as_str()).map(ToString::to_string);
            let model = parsed.get("model").and_then(|v| v.as_str()).map(ToString::to_string);
            let effort = parsed.get("effort").and_then(|v| v.as_str()).map(ToString::to_string);
            let mut sess = store
                .create_session(requested_id, title, backend, folder, cwd, model, effort)
                .map_err(|e| {
                    let status = if e.is::<agentsdock_core::storage::SessionIdConflict>() { 409 } else { 400 };
                    (status, e.to_string())
                })?;
            if let Some(enabled) = parsed.get("auto_title_enabled").and_then(|v| v.as_bool()) {
                if !enabled {
                    if let Ok(updated) = store.patch_session(
                        &sess.id,
                        &serde_json::json!({ "auto_title_enabled": false }),
                    ) {
                        sess = updated;
                    }
                }
            }
            serde_json::to_vec(&sess).map_err(|e| (500, e.to_string()))
        }
        "send_turn" => {
            let queue = store.queue_owner.read().upgrade();
            if let Some(queue) = queue {
                let mut req: crate::queue_ops::TurnRequest =
                    serde_json::from_value(parsed.clone()).unwrap_or_default();
                if req.client_request_id.as_deref().map(str::trim).unwrap_or("").is_empty()
                    && !cmd.client_request_id.trim().is_empty()
                {
                    req.client_request_id = Some(cmd.client_request_id.clone());
                }
                let rcpt = queue
                    .admit_turn(&cmd.session_id, req)
                    .await
                    .map_err(|(st, val)| {
                        let msg = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
                        (st.as_u16() as u32, msg)
                    })?;
                let mut body = rcpt.body;
                if let Some(obj) = body.as_object_mut() {
                    if let Some(rid) = obj.get("event").and_then(|e| e.get("run_id")).and_then(|v| v.as_str()).map(ToString::to_string) {
                        obj.entry("run_id".to_string()).or_insert_with(|| serde_json::Value::String(rid));
                    }
                }
                serde_json::to_vec(&body).map_err(|e| (500, e.to_string()))
            } else {
                let prompt = parsed.get("prompt").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let (run_id, deduped) = store
                    .admit_turn(&cmd.session_id, prompt, Some(&cmd.client_request_id))
                    .map_err(|e| (400, e.to_string()))?;
                serde_json::to_vec(&serde_json::json!({ "run_id": run_id, "deduplicated": deduped }))
                    .map_err(|e| (500, e.to_string()))
            }
        }
        "patch_session" => {
            let sess = store
                .patch_session(&cmd.session_id, &parsed)
                .map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&sess).map_err(|e| (500, e.to_string()))
        }
        "delete_session" => {
            if store
                .get_session(&cmd.session_id)
                .map_err(|e| (500, e.to_string()))?
                .is_none()
            {
                return Err((404, format!("session not found: {}", cmd.session_id)));
            }
            store
                .delete_session(&cmd.session_id)
                .map_err(|e| (400, e.to_string()))?;
            if db_path != store.db_path() {
                persist_deleted_session_tombstone(db_path, &cmd.session_id, store.global_lsn());
            }
            serde_json::to_vec(&serde_json::json!({ "deleted": cmd.session_id }))
                .map_err(|e| (500, e.to_string()))
        }
        "mark_read" => {
            let Some(sess) = store
                .get_session(&cmd.session_id)
                .map_err(|e| (500, e.to_string()))?
            else {
                return Err((404, format!("session not found: {}", cmd.session_id)));
            };
            let seq = parsed
                .get("last_read_agent_event_seq")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|| sess.latest_agent_event_seq.max(sess.latest_event_seq));
            let updated = store
                .patch_session(
                    &cmd.session_id,
                    &serde_json::json!({ "last_read_agent_event_seq": seq, "manual_unread": false }),
                )
                .map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&updated).map_err(|e| (500, e.to_string()))
        }
        "rewind_session" => {
            let mut body: crate::http_compat::RewindBody =
                serde_json::from_value(parsed).unwrap_or_default();
            if body.to_run_id.is_none() && body.to_seq.is_none() && body.through_seq.is_none() {
                body.through_seq = Some(0);
            }
            match crate::http_compat::execute_session_rewind(store, &cmd.session_id, body).await {
                Ok(payload) => serde_json::to_vec(&payload).map_err(|e| (500, e.to_string())),
                Err(api_err) => {
                    let msg = api_err
                        .body
                        .get("detail")
                        .and_then(|d| {
                            d.as_str()
                                .map(ToString::to_string)
                                .or_else(|| d.get("code").and_then(|c| c.as_str()).map(ToString::to_string))
                                .or_else(|| d.get("message").and_then(|m| m.as_str()).map(ToString::to_string))
                        })
                        .unwrap_or_else(|| api_err.body.to_string());
                    Err((api_err.status.as_u16() as u32, msg))
                }
            }
        }
        "fork_session" => {
            if store
                .get_session(&cmd.session_id)
                .map_err(|e| (500, e.to_string()))?
                .is_none()
            {
                return Err((404, format!("session not found: {}", cmd.session_id)));
            }
            let through = parsed.get("through_seq").and_then(|v| v.as_i64());
            let title = parsed.get("title").and_then(|v| v.as_str()).map(ToString::to_string);
            let forked = store
                .fork_session(&cmd.session_id, through, title)
                .map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&forked).map_err(|e| (500, e.to_string()))
        }
        "delete_queued_turn" => {
            let qid = parsed
                .get("queued_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "queued_id is required".into()))?;
            let queue_opt = { store.queue_owner.read().upgrade() };
            if let Some(queue) = queue_opt {
                let remaining = queue
                    .delete_queued_turn(&cmd.session_id, qid)
                    .await
                    .map_err(|(st, val)| {
                        let msg = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
                        (st.as_u16() as u32, msg)
                    })?;
                return serde_json::to_vec(&serde_json::json!({ "deleted": true, "queued_id": qid, "queue": remaining }))
                    .map_err(|e| (500, e.to_string()));
            }
            let deleted = delete_queued_turn_in_sqlite(db_path, &cmd.session_id, qid)
                .map_err(|e| (500, e.to_string()))?;
            serde_json::to_vec(&serde_json::json!({ "deleted": deleted > 0, "queued_id": qid }))
                .map_err(|e| (500, e.to_string()))
        }
        "edit_queued_turn" => {
            let qid = parsed
                .get("queued_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "queued_id is required".into()))?;
            let queue = { store.queue_owner.read().upgrade() }
                .ok_or_else(|| (503, "queue coordinator unavailable".into()))?;
            let body: crate::queue_ops::UpdateQueuedTurnBody =
                serde_json::from_value(parsed.clone()).map_err(|e| (422, format!("invalid queued turn patch: {e}")))?;
            let (updated, queue_list) = queue
                .patch_queued_turn(&cmd.session_id, qid, body)
                .await
                .map_err(|(st, val)| {
                    let msg = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
                    (st.as_u16() as u32, msg)
                })?;
            serde_json::to_vec(&serde_json::json!({ "ok": true, "queued_turn": updated, "queue": queue_list }))
                .map_err(|e| (500, e.to_string()))
        }
        "reorder_queue" => {
            let qid = parsed
                .get("queued_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "queued_id is required".into()))?;
            let queue = { store.queue_owner.read().upgrade() }
                .ok_or_else(|| (503, "queue coordinator unavailable".into()))?;
            let mut body: crate::queue_ops::MoveQueuedTurnBody =
                serde_json::from_value(parsed.clone()).unwrap_or_default();
            if body.position.is_none() {
                body.position = parsed.get("new_index").and_then(|v| v.as_u64()).map(|n| n as usize);
            }
            let queue_list = queue
                .move_queued_turn(&cmd.session_id, qid, body)
                .await
                .map_err(|(st, val)| {
                    let msg = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
                    (st.as_u16() as u32, msg)
                })?;
            serde_json::to_vec(&serde_json::json!({ "ok": true, "queue": queue_list }))
                .map_err(|e| (500, e.to_string()))
        }
        "steer_queued_turn" => {
            let qid = parsed
                .get("queued_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "queued_id is required".into()))?;
            let queue = { store.queue_owner.read().upgrade() }
                .ok_or_else(|| (503, "queue coordinator unavailable".into()))?;
            let receipt = queue
                .run_queued_turn_now(&cmd.session_id, qid)
                .await
                .map_err(|(st, val)| {
                    let msg = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
                    (st.as_u16() as u32, msg)
                })?;
            serde_json::to_vec(&receipt.body).map_err(|e| (500, e.to_string()))
        }
        "handover_session" => {
            let source_sid = parsed
                .get("source_session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&cmd.session_id);
            let target_sid = parsed
                .get("target_session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "target_session_id is required".into()))?;
            let archive_source = parsed.get("archive_source").and_then(|v| v.as_bool()).unwrap_or(false);
            let queue = { store.queue_owner.read().upgrade() }
                .ok_or_else(|| (503, "queue coordinator unavailable".into()))?;
            let mb = queue
                .mailbox()
                .ok_or_else(|| (503, "mailbox unavailable".into()))?;
            let route = mb
                .ensure_chat_reference_route_with_handover(
                    target_sid,
                    source_sid,
                    "",
                    true,
                    archive_source,
                    None,
                )
                .map_err(|e| (e.status.as_u16() as u32, e.body.to_string()))?;
            serde_json::to_vec(&serde_json::json!({ "ok": true, "route": route }))
                .map_err(|e| (500, e.to_string()))
        }
        "add_pin" => {
            let mut pin: PinnedItem = serde_json::from_value(parsed.clone())
                .map_err(|e| (422, format!("invalid pin payload: {e}")))?;
            if pin.session_id.is_empty() {
                pin.session_id = cmd.session_id.clone();
            }
            if pin.id.is_empty() {
                pin.id = format!("pin_{}", &Uuid::new_v4().simple().to_string()[..12]);
            }
            store.upsert_pin(&pin).map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&pin).map_err(|e| (500, e.to_string()))
        }
        "remove_pin" => {
            let pin_id = parsed
                .get("pin_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "pin_id is required".into()))?;
            store
                .delete_pin(&cmd.session_id, pin_id)
                .map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&serde_json::json!({ "deleted": true, "pin_id": pin_id }))
                .map_err(|e| (500, e.to_string()))
        }
        "create_job" => {
            if let Some(jobs) = store.jobs_owner() {
                let body: crate::jobs_daemon::CreateJobBody = serde_json::from_value(parsed.clone())
                    .map_err(|e| (422, format!("invalid job payload: {e}")))?;
                let forced_sid = if body.session_id.as_deref().map(str::trim).unwrap_or("").is_empty()
                    && !cmd.session_id.trim().is_empty()
                {
                    Some(cmd.session_id.as_str())
                } else {
                    None
                };
                let created = jobs
                    .create_job(body, forced_sid)
                    .map_err(|(code, msg)| (code.as_u16() as u32, msg))?;
                return serde_json::to_vec(&created).map_err(|e| (500, e.to_string()));
            }
            let mut job: Job = serde_json::from_value(parsed.clone())
                .map_err(|e| (422, format!("invalid job payload: {e}")))?;
            if job.session_id.is_empty() {
                job.session_id = cmd.session_id.clone();
            }
            if job.id.is_empty() {
                job.id = format!("job_{}", &Uuid::new_v4().simple().to_string()[..12]);
            }
            store.upsert_job(&job).map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&job).map_err(|e| (500, e.to_string()))
        }
        "delete_job" => {
            let job_id = parsed
                .get("job_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| (400, "job_id is required".into()))?;
            if let Some(jobs) = store.jobs_owner() {
                let deleted = match jobs.delete_job(job_id, None) {
                    Ok(d) => d,
                    Err((axum::http::StatusCode::NOT_FOUND, _)) => false,
                    Err((code, msg)) => return Err((code.as_u16() as u32, msg)),
                };
                return serde_json::to_vec(&serde_json::json!({ "deleted": deleted, "job_id": job_id }))
                    .map_err(|e| (500, e.to_string()));
            }
            let deleted = delete_job_in_sqlite(db_path, job_id).map_err(|e| (500, e.to_string()))?;
            if deleted > 0 {
                store.refresh_jobs_count();
            }
            serde_json::to_vec(&serde_json::json!({ "deleted": deleted > 0, "job_id": job_id }))
                .map_err(|e| (500, e.to_string()))
        }
        "set_folder_order" => {
            let raw: Vec<String> = parsed
                .get("order")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .ok_or_else(|| (422, "order array is required".into()))?;
            let mut clean = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for item in raw {
                let t = item.trim().to_string();
                if !t.is_empty() && seen.insert(t.clone()) {
                    clean.push(t);
                }
            }
            if clean.len() > FOLDER_ORDER_LIMIT {
                return Err((422, format!("folder order exceeds {FOLDER_ORDER_LIMIT} entries")));
            }
            store.set_folder_order(&clean).map_err(|e| (400, e.to_string()))?;
            serde_json::to_vec(&serde_json::json!({ "order": clean }))
                .map_err(|e| (500, e.to_string()))
        }
        "fetch_blob" => {
            let sha = parsed.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
            if !is_valid_sha256_hex(sha) {
                return Err((400, "invalid sha256".into()));
            }
            match store.get_blob(sha).map_err(|e| (500, e.to_string()))? {
                Some(bytes) => Ok(bytes),
                None => Err((404, format!("blob not found: {sha}"))),
            }
        }
        "stop_session" => {
            let queue = store.queue_owner.read().upgrade();
            if let Some(queue) = queue {
                let mut res = queue
                    .stop_session_fenced(&cmd.session_id)
                    .await
                    .map_err(|(st, val)| {
                        let msg = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
                        (st.as_u16() as u32, msg)
                    })?;
                if let Some(obj) = res.as_object_mut() {
                    let killed = obj
                        .get("was_running")
                        .or_else(|| obj.get("stopped"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    obj.entry("killed_process".to_string()).or_insert(serde_json::Value::Bool(killed));
                }
                serde_json::to_vec(&res).map_err(|e| (500, e.to_string()))
            } else {
                let was_running = store
                    .get_session(&cmd.session_id)
                    .ok()
                    .flatten()
                    .map(|s| s.running)
                    .unwrap_or(false);
                let outcome = store
                    .stop_active_run_and_wait(&cmd.session_id, std::time::Duration::from_secs(crate::queue_ops::DEFAULT_STOP_TIMEOUT_SECS), true)
                    .await;
                let killed = outcome.stopped;
                // load-bearing: when an active runner was cancelled, the runner itself emits
                // `turn_stopped`; only append a fallback marker for stale orphaned running flags.
                let ev = if !killed && was_running && !outcome.timed_out {
                    Some(
                        store
                            .append_event(
                                &cmd.session_id,
                                agentsdock_proto::Event {
                                    event_type: "turn_stopped".into(),
                                    message: Some("Stopped by P0 control".into()),
                                    ..Default::default()
                                },
                                4096,
                            )
                            .map_err(|e| (400, e.to_string()))?,
                    )
                } else {
                    None
                };
                serde_json::to_vec(&serde_json::json!({
                    "ok": !outcome.timed_out,
                    "killed_process": killed,
                    "event": ev,
                }))
                .map_err(|e| (500, e.to_string()))
            }
        }
        other => Err((400, format!("unknown control action: {other}"))),
        }
    }
    .await;

    match res {
        Ok(body_json) => ControlReply {
            client_request_id: cmd.client_request_id,
            ok: true,
            status_code: 200,
            error: String::new(),
            body_json,
        },
        Err((status_code, error)) => ControlReply {
            client_request_id: cmd.client_request_id,
            ok: false,
            status_code,
            error,
            body_json: Vec::new(),
        },
    }
}

#[allow(dead_code)]
fn _priority_marker(_p: Priority) {}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::{
        codec::{SessionCursor, SyncRequest},
        quic::AdkQuicStreamReader,
        QuicClient, QuicServerConfig,
    };

    async fn spawn_quic_fixture(token: &str) -> (Arc<ServerStore>, PathBuf, std::net::SocketAddr, String, tokio::task::JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.keep().join("quic_test.sqlite3");
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "quic-hub".into(), token.into()).unwrap(),
        );
        let server = Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap(),
        );
        let addr = server.local_addr().unwrap();
        let fp = server.cert_fingerprint_sha256().to_string();
        let handle = tokio::spawn(serve_quic_with_db(server, store.clone(), Some(db_path.clone())));
        (store, db_path, addr, fp, handle)
    }

    async fn send_envelope(
        conn: &quinn::Connection,
        env: &WireEnvelope,
    ) -> Result<WireEnvelope> {
        let (send, recv) = conn.open_bi().await?;
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P0Control, 1, true)?;
        let mut reader = AdkQuicStreamReader::new(recv)?;
        writer.write_payload(&env.to_bytes(), FrameFlags::FINAL).await?;
        writer.finish().await?;
        let (_f, raw) = reader.read_frame().await?.ok_or_else(|| anyhow::anyhow!("eof"))?;
        WireEnvelope::from_bytes(&raw)
    }

    #[tokio::test]
    async fn pre_auth_frame_cap_rejects_oversized_unauthenticated_frame() {
        let (_store, _db, addr, fp, srv) = spawn_quic_fixture("secret").await;
        let client = QuicClient::new_pinned(&fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();

        let oversized = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "r1".into(),
                action: "create_session".into(),
                session_id: String::new(),
                body_json: vec![b'A'; 128 * 1024], // 128 KiB > 64 KiB pre-auth limit
                auth_token: "wrong".into(),
            })),
        };
        let res = send_envelope(&conn, &oversized).await;
        assert!(res.is_err(), "oversized pre-auth frame must be rejected");
        srv.abort();
    }

    #[tokio::test]
    async fn sync_paginates_sanitizes_egress_and_reads_sqlite_tombstones() {
        let (store, db_path, addr, fp, srv) = spawn_quic_fixture("tok1").await;
        let sess = store
            .create_session(None, "S1".into(), Backend::Claude, None, None, None, None)
            .unwrap();
        // Append 205 events + 1 server_internal checkpoint event that must be stripped.
        for i in 1..=205 {
            let mut ev = agentsdock_proto::Event {
                event_type: "assistant_text".into(),
                text: Some(format!("msg {i}")),
                ..Default::default()
            };
            ev.extra.insert("provider_cross_chat_route_snapshot".into(), serde_json::json!({"secret": true}));
            store.append_event(&sess.id, ev, 0).unwrap();
        }
        let mut hidden = agentsdock_proto::Event {
            event_type: "_event_sequence_checkpoint".into(),
            ..Default::default()
        };
        hidden.extra.insert("server_internal".into(), serde_json::json!(true));
        store.append_event(&sess.id, hidden, 0).unwrap();

        // Persist a tombstone directly to SQLite (simulating post-restart tombstone read).
        persist_deleted_session_tombstone(Some(&db_path), "sess_deleted_prev", 5);

        let client = QuicClient::new_pinned(&fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();
        let req = WireEnvelope {
            body: Some(wire_envelope::Body::SyncReq(SyncRequest {
                auth_token: "tok1".into(),
                client_global_lsn: 1,
                open_sessions: vec![SessionCursor { session_id: sess.id.clone(), after_seq: 0 }],
                max_bytes_per_sec: 0,
                skeleton_threshold_bytes: 0,
                include_reasoning_stream: false,
            })),
        };
        let reply = send_envelope(&conn, &req).await.unwrap();
        let Some(wire_envelope::Body::SyncDelta(delta)) = reply.body else {
            panic!("expected SyncDelta");
        };
        assert!(delta.has_more, "205 events must paginate with has_more=true");
        assert_eq!(delta.events_json.len(), 200);
        let first_ev: serde_json::Value = serde_json::from_slice(&delta.events_json[0]).unwrap();
        assert!(first_ev.get("provider_cross_chat_route_snapshot").is_none());
        assert!(delta.session_deletes.contains(&"sess_deleted_prev".to_string()));
        let reuse = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "reuse".into(),
                action: "create_session".into(),
                session_id: "sess_deleted_prev".into(),
                body_json: b"{}".to_vec(),
                auth_token: "tok1".into(),
            })),
        };
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(conflict)) } =
            send_envelope(&conn, &reuse).await.unwrap() else { panic!("expected control reply") };
        assert_eq!(conflict.status_code, 409);
        assert!(store.get_session("sess_deleted_prev").unwrap().is_none());
        srv.abort();
    }

    #[tokio::test]
    async fn chunked_blob_reassembly_sha256_verify_and_extended_control_cmds() {
        let (store, db_path, addr, fp, srv) = spawn_quic_fixture("tok2").await;
        let client = QuicClient::new_pinned(&fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();

        // 1. Chunked blob upload across 2 frames with SHA-256 verification.
        let full_data = b"hello world chunked adk2 payload!".to_vec();
        let sha = hex::encode(Sha256::digest(&full_data));
        let (send, recv) = conn.open_bi().await.unwrap();
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P3InteractiveBulk, 7, true).unwrap();
        let mut reader = AdkQuicStreamReader::new(recv).unwrap();
        let c1 = WireEnvelope {
            body: Some(wire_envelope::Body::BlobChunk(BlobChunkFrame {
                sha256: sha.clone(),
                offset: 0,
                total_size: full_data.len() as u64,
                is_last: false,
                data: full_data[..12].to_vec(),
                auth_token: "tok2".into(),
            })),
        };
        let c2 = WireEnvelope {
            body: Some(wire_envelope::Body::BlobChunk(BlobChunkFrame {
                sha256: sha.clone(),
                offset: 12,
                total_size: full_data.len() as u64,
                is_last: true,
                data: full_data[12..].to_vec(),
                auth_token: "tok2".into(),
            })),
        };
        writer.write_payload(&c1.to_bytes(), FrameFlags::NONE).await.unwrap();
        writer.write_payload(&c2.to_bytes(), FrameFlags::FINAL).await.unwrap();
        writer.finish().await.unwrap();
        let (_, raw) = reader.read_frame().await.unwrap().unwrap();
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(rep)) } = WireEnvelope::from_bytes(&raw).unwrap() else {
            panic!("expected ControlReply");
        };
        assert!(rep.ok && rep.status_code == 200);
        assert_eq!(store.get_blob(&sha).unwrap().unwrap(), full_data);

        // 2. create_session collision returns 409 instead of overwriting.
        let create1 = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "c1".into(),
                action: "create_session".into(),
                session_id: "fixed_id_1".into(),
                body_json: br#"{"title":"First"}"#.to_vec(),
                auth_token: "tok2".into(),
            })),
        };
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(r1)) } = send_envelope(&conn, &create1).await.unwrap() else { panic!() };
        assert_eq!(r1.status_code, 200);
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(r2)) } = send_envelope(&conn, &create1).await.unwrap() else { panic!() };
        assert_eq!(r2.status_code, 409);

        // 3. stop_session when active run is killed does NOT append duplicate turn_stopped.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        store.register_active_run("fixed_id_1", "run_1", tx);
        let before_seq = store.get_session("fixed_id_1").unwrap().unwrap().latest_event_seq;
        let stop_cmd = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "c_stop".into(),
                action: "stop_session".into(),
                session_id: "fixed_id_1".into(),
                body_json: b"{}".to_vec(),
                auth_token: "tok2".into(),
            })),
        };
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(sr)) } = send_envelope(&conn, &stop_cmd).await.unwrap() else { panic!() };
        assert_eq!(sr.status_code, 200);
        assert_eq!(store.get_session("fixed_id_1").unwrap().unwrap().latest_event_seq, before_seq);

        // 4. Extended actions: add_pin, remove_pin, create_job, delete_job, set_folder_order, mark_read.
        for (action, sid, body) in [
            ("add_pin", "fixed_id_1", r#"{"id":"pin_1","event_seq":1}"#),
            ("remove_pin", "fixed_id_1", r#"{"pin_id":"pin_1"}"#),
            ("create_job", "fixed_id_1", r#"{"id":"job_1","title":"t","prompt":"p"}"#),
            ("delete_job", "fixed_id_1", r#"{"job_id":"job_1"}"#),
            ("set_folder_order", "", r#"{"order":["Work","General","Work"]}"#),
            ("mark_read", "fixed_id_1", r#"{}"#),
        ] {
            let cmd = WireEnvelope {
                body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                    client_request_id: format!("req_{action}"),
                    action: action.into(),
                    session_id: sid.into(),
                    body_json: body.as_bytes().to_vec(),
                    auth_token: "tok2".into(),
                })),
            };
            let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(cr)) } = send_envelope(&conn, &cmd).await.unwrap() else { panic!() };
            assert_eq!(cr.status_code, 200, "action {action} failed: {}", cr.error);
        }
        assert_eq!(store.get_folder_order().unwrap(), vec!["Work", "General"]);
        assert!(store.list_jobs().unwrap().is_empty());

        // 5. TerminalFrame auth rejects bad token and streams screen diff on valid token.
        let bad_term = WireEnvelope {
            body: Some(wire_envelope::Body::Terminal(TerminalFrame {
                session_id: "fixed_id_1".into(),
                kind: 3,
                cols: 80,
                rows: 24,
                generation: 0,
                data: Vec::new(),
                auth_token: "wrong".into(),
            })),
        };
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(tr)) } = send_envelope(&conn, &bad_term).await.unwrap() else { panic!() };
        assert_eq!(tr.status_code, 401);

        let (ts, tr_recv) = conn.open_bi().await.unwrap();
        let mut tw = AdkQuicStreamWriter::new(ts, Priority::P1ActiveStream, 9, true).unwrap();
        let mut tr_reader = AdkQuicStreamReader::new(tr_recv).unwrap();
        let ok_term = WireEnvelope {
            body: Some(wire_envelope::Body::Terminal(TerminalFrame {
                session_id: "fixed_id_1".into(),
                kind: 0,
                cols: 80,
                rows: 24,
                generation: 0,
                data: b"echo hi\n".to_vec(),
                auth_token: "tok2".into(),
            })),
        };
        tw.write_payload(&ok_term.to_bytes(), FrameFlags::NONE).await.unwrap();
        let (_f, raw_diff) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tr_reader.read_frame(),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let WireEnvelope { body: Some(wire_envelope::Body::Terminal(diff_tf)) } = WireEnvelope::from_bytes(&raw_diff).unwrap() else {
            panic!("expected Terminal screen diff");
        };
        assert_eq!(diff_tf.kind, 3);
        let snap: agentsdock_proto::TerminalScreenSnapshot = serde_json::from_slice(&diff_tf.data).unwrap();
        assert_eq!(snap.session_id, "fixed_id_1");
        let _ = tw.finish().await;
        let _ = db_path;
        srv.abort();
    }

    #[tokio::test]
    async fn quic_rewind_session_deletes_range_and_emits_history_rewound_tombstone() {
        let (store, _db, addr, fp, srv) = spawn_quic_fixture("tok_rw").await;
        let sess = store
            .create_session(None, "QUIC Rewind".into(), Backend::OpenCode, None, None, None, None)
            .unwrap();
        let e1 = store
            .append_event(&sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("r1".into()), prompt: Some("keep".into()), ..Default::default() }, 4096)
            .unwrap();
        let e2 = store
            .append_event(&sess.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("r1".into()), result_text: Some("ok".into()), ..Default::default() }, 4096)
            .unwrap();
        let e3 = store
            .append_event(&sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("r2".into()), prompt: Some("revert".into()), ..Default::default() }, 4096)
            .unwrap();
        let e4 = store
            .append_event(&sess.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("r2".into()), result_text: Some("bad".into()), ..Default::default() }, 4096)
            .unwrap();

        let client = QuicClient::new_pinned(&fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();
        let rw_cmd = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "req_rw_1".into(),
                action: "rewind_session".into(),
                session_id: sess.id.clone(),
                body_json: serde_json::to_vec(&serde_json::json!({
                    "through_seq": e2.seq,
                    "confirmed": true,
                }))
                .unwrap(),
                auth_token: "tok_rw".into(),
            })),
        };
        let WireEnvelope { body: Some(wire_envelope::Body::ControlReply(rep)) } = send_envelope(&conn, &rw_cmd).await.unwrap() else {
            panic!("expected ControlReply");
        };
        assert!(rep.ok && rep.status_code == 200, "quic rewind failed: {}", rep.error);
        let payload: serde_json::Value = serde_json::from_slice(&rep.body_json).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["from_seq"], e3.seq);
        assert_eq!(payload["through_seq"], e4.seq);
        assert_eq!(payload["removed_events"], 2);

        let kept = store.load_all_events_asc(&sess.id).unwrap();
        let types: Vec<&str> = kept.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(types, vec!["turn_started", "turn_finished", "history_rewound"]);
        assert_eq!(kept[0].seq, e1.seq);
        assert_eq!(kept[2].extra["from_seq"], e3.seq);
        assert_eq!(kept[2].extra["through_seq"], e4.seq);
        srv.abort();
    }

    #[tokio::test]
    async fn adk2_quic_push_stream_delivers_live_summaries_and_events_and_rejects_bad_token() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("push.sqlite3");
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "push-srv".into(), "push-tok".into())
                .unwrap(),
        );
        let qsrv = Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap(),
        );
        let addr = qsrv.local_addr().unwrap();
        let fp = qsrv.cert_fingerprint_sha256().to_string();
        let srv = tokio::spawn(serve_quic_with_db(qsrv.clone(), store.clone(), Some(db_path)));

        let client = agentsdock_core::sync::DualTransportClient::new().unwrap();
        let bad_profile = agentsdock_proto::ServerProfile {
            id: "p_bad".into(),
            name: "p".into(),
            server_url: "http://127.0.0.1:1".into(),
            quic_addr: Some(addr.to_string()),
            cert_fingerprint_sha256: Some(fp.clone()),
            access_token: "wrong-tok".into(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: agentsdock_proto::TransportKind::Adk2Quic,
            bandwidth_mode: agentsdock_proto::BandwidthMode::Auto,
        };
        let bad_err = client
            .open_quic_push_stream(&bad_profile, addr, vec![], true, 0)
            .await
            .err()
            .expect("bad token must be rejected");
        assert!(bad_err.to_string().contains("401"), "unexpected error: {bad_err}");

        let ok_profile = agentsdock_proto::ServerProfile {
            access_token: "push-tok".into(),
            ..bad_profile
        };
        let mut sub = client
            .open_quic_push_stream(&ok_profile, addr, vec![], true, 0)
            .await
            .unwrap();

        // Mutate server state -> expect live session_summary AND timeline_event push frames!
        let sess = store
            .create_session(None, "Live Push Chat".into(), Backend::Claude, None, None, None, None)
            .unwrap();
        let _ = store
            .append_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "assistant_text".into(),
                    text: Some("pushed over single QUIC mux!".into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();

        let mut saw_summary = false;
        let mut saw_event = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !(saw_summary && saw_event) && tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
                .await
                .unwrap()
                .unwrap()
                .expect("push stream closed early");
            if ev.kind == "session_summary" && ev.session_id == sess.id {
                saw_summary = true;
            } else if ev.kind == "timeline_event" && ev.session_id == sess.id {
                let parsed: serde_json::Value = serde_json::from_slice(&ev.payload_json).unwrap();
                if parsed["text"] == "pushed over single QUIC mux!" {
                    saw_event = true;
                }
            }
        }
        assert!(saw_summary, "expected live session_summary over ADK2 QUIC push");
        assert!(saw_event, "expected live timeline_event over ADK2 QUIC push");
        srv.abort();
    }

    #[tokio::test]
    async fn quic_sync_and_push_deliver_live_reasoning_summary_stream_without_persisting() {
        let (store, _db_path, addr, fp, srv) = spawn_quic_fixture("rs-tok").await;
        let sess = store
            .create_session(None, "ReasoningChat".into(), Backend::Gemini, None, None, None, None)
            .unwrap();
        store
            .append_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "turn_started".into(),
                    run_id: Some("run_live".into()),
                    backend: Some(Backend::Gemini),
                    prompt: Some("go on".into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        let after_seq = store.max_event_seq(&sess.id).unwrap();
        // Emit ephemeral reasoning_delta -> must NOT persist to SQLite, MUST appear in QUIC SyncReq & push.
        let persisted = store
            .emit_runner_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "reasoning_delta".into(),
                    run_id: Some("run_live".into()),
                    item_id: Some("gemini-thought-1".into()),
                    backend: Some(Backend::Gemini),
                    text: Some("**Writing jobs_daemon.rs**\n\nDrafting RRULE.".into()),
                    reasoning_after_seq: Some(after_seq),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        assert!(persisted.is_none());

        let client = QuicClient::new_pinned(&fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();

        // 1. SyncReq with include_reasoning_stream=false omits ephemeral stream.
        let req_off = WireEnvelope {
            body: Some(wire_envelope::Body::SyncReq(SyncRequest {
                auth_token: "rs-tok".into(),
                client_global_lsn: 0,
                open_sessions: vec![SessionCursor { session_id: sess.id.clone(), after_seq }],
                max_bytes_per_sec: 0,
                skeleton_threshold_bytes: 0,
                include_reasoning_stream: false,
            })),
        };
        let Some(wire_envelope::Body::SyncDelta(delta_off)) = send_envelope(&conn, &req_off).await.unwrap().body else {
            panic!("expected SyncDelta");
        };
        assert!(delta_off.events_json.is_empty());

        // 2. SyncReq with include_reasoning_stream=true returns active reasoning_summary_stream snapshot.
        let req_on = WireEnvelope {
            body: Some(wire_envelope::Body::SyncReq(SyncRequest {
                auth_token: "rs-tok".into(),
                client_global_lsn: 0,
                open_sessions: vec![SessionCursor { session_id: sess.id.clone(), after_seq }],
                max_bytes_per_sec: 0,
                skeleton_threshold_bytes: 0,
                include_reasoning_stream: true,
            })),
        };
        let Some(wire_envelope::Body::SyncDelta(delta_on)) = send_envelope(&conn, &req_on).await.unwrap().body else {
            panic!("expected SyncDelta");
        };
        assert_eq!(delta_on.events_json.len(), 1);
        let snap: serde_json::Value = serde_json::from_slice(&delta_on.events_json[0]).unwrap();
        assert_eq!(snap["type"], "reasoning_summary_stream");
        assert_eq!(snap["seq"], 0);
        assert_eq!(snap["items"][0]["run_id"], "run_live");
        assert_eq!(snap["items"][0]["item_id"], "gemini-thought-1");
        assert!(snap["items"][0]["text"].as_str().unwrap().contains("Writing jobs_daemon.rs"));

        // 3. QUIC push stream delivers the active snapshot immediately upon subscribing.
        let sync_client = agentsdock_core::sync::DualTransportClient::new().unwrap();
        let profile = agentsdock_proto::ServerProfile {
            id: "p_rs".into(),
            name: "Local".into(),
            server_url: "http://127.0.0.1:1".into(),
            quic_addr: Some(addr.to_string()),
            cert_fingerprint_sha256: Some(fp),
            access_token: "rs-tok".into(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: agentsdock_proto::TransportKind::Adk2Quic,
            bandwidth_mode: agentsdock_proto::BandwidthMode::Auto,
        };
        let mut sub = sync_client
            .open_quic_push_stream(&profile, addr, vec![sess.id.clone()], false, 0)
            .await
            .unwrap();
        let push_ev = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
            .await
            .unwrap()
            .unwrap()
            .expect("expected initial reasoning_summary_stream push frame");
        assert_eq!(push_ev.kind, "timeline_event");
        let push_json: serde_json::Value = serde_json::from_slice(&push_ev.payload_json).unwrap();
        assert_eq!(push_json["type"], "reasoning_summary_stream");
        assert_eq!(push_json["items"][0]["item_id"], "gemini-thought-1");

        // 4. Persisting durable reasoning_summary clears the active stream from SyncReq.
        store
            .emit_runner_event(
                &sess.id,
                agentsdock_proto::Event {
                    event_type: "reasoning_summary".into(),
                    run_id: Some("run_live".into()),
                    item_id: Some("gemini-thought-1".into()),
                    backend: Some(Backend::Gemini),
                    text: Some("**Writing jobs_daemon.rs**\n\nFinal.".into()),
                    reasoning_after_seq: Some(after_seq),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        let new_after = store.max_event_seq(&sess.id).unwrap();
        let req_cleared = WireEnvelope {
            body: Some(wire_envelope::Body::SyncReq(SyncRequest {
                auth_token: "rs-tok".into(),
                client_global_lsn: 0,
                open_sessions: vec![SessionCursor { session_id: sess.id.clone(), after_seq: new_after }],
                max_bytes_per_sec: 0,
                skeleton_threshold_bytes: 0,
                include_reasoning_stream: true,
            })),
        };
        let Some(wire_envelope::Body::SyncDelta(delta_cleared)) = send_envelope(&conn, &req_cleared).await.unwrap().body else {
            panic!("expected SyncDelta");
        };
        assert!(delta_cleared.events_json.is_empty(), "cleared reasoning stream must not be resent");
        srv.abort();
    }
}
