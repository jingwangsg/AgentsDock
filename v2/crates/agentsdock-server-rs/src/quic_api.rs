use crate::store::ServerStore;
use agentsdock_core::timeline::compact_event_for_bandwidth;
use agentsdock_proto::{
    codec::{wire_envelope, ControlCommand, ControlReply, SyncDeltaBatch, WireEnvelope},
    quic::{AdkQuicStreamReader, AdkQuicStreamWriter, QuicServer},
    Backend, FrameFlags, Priority,
};
use anyhow::Result;
use std::sync::Arc;

pub async fn serve_quic(server: Arc<QuicServer>, store: Arc<ServerStore>) {
    while let Some(incoming) = server.accept().await {
        let store_conn = store.clone();
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else {
                return;
            };
            while let Ok((send, recv)) = conn.accept_bi().await {
                let store_stream = store_conn.clone();
                tokio::spawn(async move {
                    let _ = handle_quic_stream(send, recv, store_stream).await;
                });
            }
        });
    }
}

async fn handle_quic_stream(
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    store: Arc<ServerStore>,
) -> Result<()> {
    let mut reader = AdkQuicStreamReader::new(recv)?;
    let Some((frame, raw)) = reader.read_frame().await? else {
        return Ok(());
    };
    let env = WireEnvelope::from_bytes(&raw)?;
    let mut writer = AdkQuicStreamWriter::new(send, frame.header.priority, frame.header.stream_id, true)?;

    match env.body {
        Some(wire_envelope::Body::SyncReq(req)) => {
            if !store.authorize_token(Some(&req.auth_token)) {
                let err_reply = WireEnvelope {
                    body: Some(wire_envelope::Body::ControlReply(ControlReply {
                        client_request_id: String::new(),
                        ok: false,
                        status_code: 401,
                        error: "unauthorized".into(),
                        body_json: Vec::new(),
                    })),
                };
                writer
                    .write_payload(&err_reply.to_bytes(), FrameFlags::FINAL)
                    .await?;
                writer.finish().await?;
                return Ok(());
            }

            let session_upserts_json = store.list_sessions_summary_json_since_lsn(req.client_global_lsn)?;

            let mut events_json = Vec::new();
            let threshold = req.skeleton_threshold_bytes as usize;
            for cursor in &req.open_sessions {
                let evs = store.load_events_page(&cursor.session_id, cursor.after_seq, None, 200)?;
                for mut ev in evs {
                    if let Some((_sha, raw_bytes)) = compact_event_for_bandwidth(&mut ev, threshold) {
                        let _ = store.put_blob(&raw_bytes, Some("text/plain"));
                    }
                    events_json.push(serde_json::to_vec(&ev)?);
                }
            }

            let session_deletes = store.deleted_sessions_since_lsn(req.client_global_lsn);
            let health_json = Some(serde_json::to_vec(&store.health()?)?);
            let reply = WireEnvelope {
                body: Some(wire_envelope::Body::SyncDelta(SyncDeltaBatch {
                    server_global_lsn: store.global_lsn(),
                    session_upserts_json,
                    session_deletes,
                    events_json,
                    health_json,
                    has_more: false,
                })),
            };
            writer
                .write_payload(&reply.to_bytes(), FrameFlags::FINAL)
                .await?;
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
                execute_control_cmd(&store, cmd)
            };
            let out = WireEnvelope {
                body: Some(wire_envelope::Body::ControlReply(reply)),
            };
            writer
                .write_payload(&out.to_bytes(), FrameFlags::FINAL)
                .await?;
            writer.finish().await?;
        }

        Some(wire_envelope::Body::BlobChunk(chunk)) => {
            let reply = if !store.authorize_token(Some(&chunk.auth_token)) {
                ControlReply {
                    client_request_id: chunk.sha256,
                    ok: false,
                    status_code: 401,
                    error: "unauthorized".into(),
                    body_json: Vec::new(),
                }
            } else {
                let sha = store.put_blob(&chunk.data, None)?;
                ControlReply {
                    client_request_id: chunk.sha256,
                    ok: true,
                    status_code: 200,
                    error: String::new(),
                    body_json: serde_json::json!({ "sha256": sha }).to_string().into_bytes(),
                }
            };
            let out = WireEnvelope {
                body: Some(wire_envelope::Body::ControlReply(reply)),
            };
            writer
                .write_payload(&out.to_bytes(), FrameFlags::FINAL)
                .await?;
            writer.finish().await?;
        }

        _ => {}
    }

    Ok(())
}

fn execute_control_cmd(store: &Arc<ServerStore>, cmd: ControlCommand) -> ControlReply {
    let parsed: serde_json::Value =
        serde_json::from_slice(&cmd.body_json).unwrap_or(serde_json::Value::Null);

    let res: Result<Vec<u8>> = (|| match cmd.action.as_str() {
        "create_session" => {
            let id = parsed
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    if cmd.session_id.is_empty() {
                        None
                    } else {
                        Some(cmd.session_id.clone())
                    }
                });
            let title = parsed
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("New chat")
                .to_string();
            let backend: Backend = parsed
                .get("backend")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(Backend::Claude);
            let folder = parsed
                .get("folder")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let cwd = parsed
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let model = parsed
                .get("model")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let effort = parsed
                .get("effort")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let sess = store.create_session(id, title, backend, folder, cwd, model, effort)?;
            Ok(serde_json::to_vec(&sess)?)
        }
        "send_turn" => {
            let prompt = parsed
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let (run_id, deduped) =
                store.admit_turn(&cmd.session_id, prompt, Some(&cmd.client_request_id))?;
            Ok(serde_json::to_vec(&serde_json::json!({
                "run_id": run_id,
                "deduplicated": deduped
            }))?)
        }
        "patch_session" => {
            let sess = store.patch_session(&cmd.session_id, &parsed)?;
            Ok(serde_json::to_vec(&sess)?)
        }
        "delete_session" => {
            store.delete_session(&cmd.session_id)?;
            Ok(serde_json::to_vec(&serde_json::json!({ "deleted": cmd.session_id }))?)
        }
        "rewind_session" => {
            let through = parsed
                .get("through_seq")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let deleted = store.rewind_session(&cmd.session_id, through)?;
            Ok(serde_json::to_vec(&serde_json::json!({ "deleted": deleted }))?)
        }
        "fork_session" => {
            let through = parsed.get("through_seq").and_then(|v| v.as_i64());
            let title = parsed
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let forked = store.fork_session(&cmd.session_id, through, title)?;
            Ok(serde_json::to_vec(&forked)?)
        }
        "fetch_blob" => {
            let sha = parsed
                .get("sha256")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match store.get_blob(sha)? {
                Some(bytes) => Ok(bytes),
                None => anyhow::bail!("blob not found: {}", sha),
            }
        }
        "stop_session" => {
            let killed = store.stop_active_run(&cmd.session_id);
            let ev = store.append_event(
                &cmd.session_id,
                agentsdock_proto::Event {
                    event_type: "turn_stopped".into(),
                    message: Some("Stopped by P0 control".into()),
                    ..Default::default()
                },
                4096,
            )?;
            Ok(serde_json::to_vec(&serde_json::json!({
                "ok": true,
                "killed_process": killed,
                "event": ev
            }))?)
        }
        other => anyhow::bail!("unknown control action: {}", other),
    })();

    match res {
        Ok(body_json) => ControlReply {
            client_request_id: cmd.client_request_id,
            ok: true,
            status_code: 200,
            error: String::new(),
            body_json,
        },
        Err(e) => ControlReply {
            client_request_id: cmd.client_request_id,
            ok: false,
            status_code: 400,
            error: e.to_string(),
            body_json: Vec::new(),
        },
    }
}

#[allow(dead_code)]
fn _priority_marker(_p: Priority) {}
