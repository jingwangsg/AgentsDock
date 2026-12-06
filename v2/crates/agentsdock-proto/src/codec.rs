use anyhow::{bail, Result};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use prost::Message;

pub const ADK2_MAGIC: [u8; 4] = *b"ADK2";
pub const ADK2_VERSION: u8 = 2;
pub const FRAME_HEADER_LEN: usize = 24;
pub const MAX_FRAME_PAYLOAD: usize = 16 * 1024 * 1024;

/// 5-tier strict/weighted QoS priority. Lower numeric value = higher priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Priority {
    /// Cancel, Steer, Approvals, Terminal Keystrokes, Heartbeat Ping/Pong
    P0Control = 0,
    /// Active viewport token stream, Active terminal screen diffs
    P1ActiveStream = 1,
    /// Session list deltas, Unread counts, Emergency alerts, Mail hints
    P2Metadata = 2,
    /// On-demand history pages, Canvas render payloads, Workspace files & Git diffs
    P3InteractiveBulk = 3,
    /// Large file uploads/downloads, Full media/videos, Background prefetch
    P4BackgroundBulk = 4,
}

impl Priority {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Priority::P0Control,
            1 => Priority::P1ActiveStream,
            2 => Priority::P2Metadata,
            3 => Priority::P3InteractiveBulk,
            _ => Priority::P4BackgroundBulk,
        }
    }

    /// Maps QoS priority to QUIC stream priority (higher i32 = higher urgency in `quinn`).
    pub fn quic_priority(self) -> i32 {
        match self {
            Priority::P0Control => 100,
            Priority::P1ActiveStream => 75,
            Priority::P2Metadata => 50,
            Priority::P3InteractiveBulk => 25,
            Priority::P4BackgroundBulk => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameFlags(pub u8);

impl FrameFlags {
    pub const NONE: u8 = 0;
    pub const ZSTD_STREAM: u8 = 1 << 0;
    pub const COALESCABLE: u8 = 1 << 1;
    pub const FINAL: u8 = 1 << 2;
    pub const HEARTBEAT_PING: u8 = 1 << 3;
    pub const HEARTBEAT_PONG: u8 = 1 << 4;
    pub const ACK: u8 = 1 << 5;

    pub fn has(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub version: u8,
    pub priority: Priority,
    pub flags: FrameFlags,
    pub reserved: u8,
    pub stream_id: u32,
    pub seq: u64,
    pub payload_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdkFrame {
    pub header: FrameHeader,
    pub payload: Bytes,
}

impl AdkFrame {
    pub fn new(priority: Priority, flags: u8, stream_id: u32, seq: u64, payload: Bytes) -> Self {
        Self {
            header: FrameHeader {
                version: ADK2_VERSION,
                priority,
                flags: FrameFlags(flags),
                reserved: 0,
                stream_id,
                seq,
                payload_len: payload.len() as u32,
            },
            payload,
        }
    }

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(FRAME_HEADER_LEN + self.payload.len());
        buf.put_slice(&ADK2_MAGIC);
        buf.put_u8(self.header.version);
        buf.put_u8(self.header.priority as u8);
        buf.put_u8(self.header.flags.0);
        buf.put_u8(self.header.reserved);
        buf.put_u32(self.header.stream_id);
        buf.put_u64(self.header.seq);
        buf.put_u32(self.payload.len() as u32);
        buf.put_slice(&self.payload);
        buf.freeze()
    }

    pub fn decode_from_buf(buf: &mut BytesMut) -> Result<Option<Self>> {
        Self::decode_from_buf_with_limit(buf, MAX_FRAME_PAYLOAD)
    }

    pub fn decode_from_buf_with_limit(buf: &mut BytesMut, max_payload: usize) -> Result<Option<Self>> {
        if buf.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }
        if &buf[0..4] != ADK2_MAGIC {
            bail!("invalid ADK2 frame magic: {:?}", &buf[0..4]);
        }
        let version = buf[4];
        if version != ADK2_VERSION {
            bail!("unsupported ADK2 version: {}", version);
        }
        let priority = Priority::from_u8(buf[5]);
        let flags = FrameFlags(buf[6]);
        let reserved = buf[7];
        let stream_id = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let seq = u64::from_be_bytes([
            buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
        ]);
        let payload_len = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]) as usize;
        let cap = max_payload.min(MAX_FRAME_PAYLOAD);
        if payload_len > cap {
            bail!("ADK2 payload exceeds limit ({}): {}", cap, payload_len);
        }
        if buf.len() < FRAME_HEADER_LEN + payload_len {
            return Ok(None);
        }
        buf.advance(FRAME_HEADER_LEN);
        let payload = buf.split_to(payload_len).freeze();
        Ok(Some(Self {
            header: FrameHeader {
                version,
                priority,
                flags,
                reserved,
                stream_id,
                seq,
                payload_len: payload_len as u32,
            },
            payload,
        }))
    }
}

// ============================================================================
// Protobuf Wire Messages (prost::Message - zero protoc dependency, standard pb)
// ============================================================================

#[derive(Clone, PartialEq, Message)]
pub struct SessionCursor {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(int64, tag = "2")]
    pub after_seq: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct SyncRequest {
    #[prost(string, tag = "1")]
    pub auth_token: String,
    #[prost(uint64, tag = "2")]
    pub client_global_lsn: u64,
    #[prost(message, repeated, tag = "3")]
    pub open_sessions: Vec<SessionCursor>,
    /// Client bandwidth hint in bytes/sec (0 = auto/unconstrained).
    #[prost(uint64, tag = "4")]
    pub max_bytes_per_sec: u64,
    /// Tool output truncation threshold in bytes (skeleton-first). 0 = full.
    #[prost(uint32, tag = "5")]
    pub skeleton_threshold_bytes: u32,
    #[prost(bool, tag = "6")]
    pub include_reasoning_stream: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct SyncDeltaBatch {
    #[prost(uint64, tag = "1")]
    pub server_global_lsn: u64,
    /// Compact UTF-8 JSON payloads for schema extensibility inside Protobuf + Zstd stream.
    #[prost(bytes = "vec", repeated, tag = "2")]
    pub session_upserts_json: Vec<Vec<u8>>,
    #[prost(string, repeated, tag = "3")]
    pub session_deletes: Vec<String>,
    #[prost(bytes = "vec", repeated, tag = "4")]
    pub events_json: Vec<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "5")]
    pub health_json: Option<Vec<u8>>,
    #[prost(bool, tag = "6")]
    pub has_more: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct ControlCommand {
    #[prost(string, tag = "1")]
    pub client_request_id: String,
    #[prost(string, tag = "2")]
    pub action: String, // send_turn | steer | queue | stop | create_session | patch_session | rewind | fork | fetch_blob | git_commit | ...
    #[prost(string, tag = "3")]
    pub session_id: String,
    #[prost(bytes = "vec", tag = "4")]
    pub body_json: Vec<u8>,
    #[prost(string, tag = "5")]
    pub auth_token: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ControlReply {
    #[prost(string, tag = "1")]
    pub client_request_id: String,
    #[prost(bool, tag = "2")]
    pub ok: bool,
    #[prost(uint32, tag = "3")]
    pub status_code: u32,
    #[prost(string, tag = "4")]
    pub error: String,
    #[prost(bytes = "vec", tag = "5")]
    pub body_json: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct TerminalFrame {
    #[prost(string, tag = "1")]
    pub session_id: String,
    /// 0 = raw_input, 1 = raw_output, 2 = resize, 3 = vt_screen_diff_json, 4 = ack
    #[prost(uint32, tag = "2")]
    pub kind: u32,
    #[prost(uint32, tag = "3")]
    pub cols: u32,
    #[prost(uint32, tag = "4")]
    pub rows: u32,
    #[prost(uint64, tag = "5")]
    pub generation: u64,
    #[prost(bytes = "vec", tag = "6")]
    pub data: Vec<u8>,
    #[prost(string, tag = "7")]
    pub auth_token: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct BlobChunkFrame {
    #[prost(string, tag = "1")]
    pub sha256: String,
    #[prost(uint64, tag = "2")]
    pub offset: u64,
    #[prost(uint64, tag = "3")]
    pub total_size: u64,
    #[prost(bool, tag = "4")]
    pub is_last: bool,
    #[prost(bytes = "vec", tag = "5")]
    pub data: Vec<u8>,
    #[prost(string, tag = "6")]
    pub auth_token: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct SubscribeEventsReq {
    #[prost(string, tag = "1")]
    pub auth_token: String,
    /// Optional session_id filter for `timeline_event` frames; empty subscribes to all sessions.
    #[prost(string, repeated, tag = "2")]
    pub session_ids: Vec<String>,
    #[prost(bool, tag = "3")]
    pub include_summaries: bool,
    #[prost(uint64, tag = "4")]
    pub client_global_lsn: u64,
    #[prost(uint32, tag = "5")]
    pub skeleton_threshold_bytes: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct PushEvent {
    /// `"session_summary" | "timeline_event" | "global_lsn" | "heartbeat"`
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(uint64, tag = "2")]
    pub server_global_lsn: u64,
    #[prost(string, tag = "3")]
    pub session_id: String,
    #[prost(bytes = "vec", tag = "4")]
    pub payload_json: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WireEnvelope {
    #[prost(oneof = "wire_envelope::Body", tags = "1, 2, 3, 4, 5, 6, 7, 8")]
    pub body: Option<wire_envelope::Body>,
}

pub mod wire_envelope {
    use super::*;
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        SyncReq(SyncRequest),
        #[prost(message, tag = "2")]
        SyncDelta(SyncDeltaBatch),
        #[prost(message, tag = "3")]
        ControlCmd(ControlCommand),
        #[prost(message, tag = "4")]
        ControlReply(ControlReply),
        #[prost(message, tag = "5")]
        Terminal(TerminalFrame),
        #[prost(message, tag = "6")]
        BlobChunk(BlobChunkFrame),
        #[prost(message, tag = "7")]
        SubscribeEvents(SubscribeEventsReq),
        #[prost(message, tag = "8")]
        PushEvent(PushEvent),
    }
}

impl WireEnvelope {
    pub fn to_bytes(&self) -> Bytes {
        let mut buf = Vec::with_capacity(self.encoded_len());
        self.encode(&mut buf).expect("in-memory protobuf encode");
        Bytes::from(buf)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Self::decode(bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adk_frame_roundtrip_and_partial_read() {
        let env = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "req_1".into(),
                action: "send_turn".into(),
                session_id: "sess_1".into(),
                body_json: br#"{"prompt":"hello"}"#.to_vec(),
                auth_token: "tok".into(),
            })),
        };
        let frame = AdkFrame::new(
            Priority::P0Control,
            FrameFlags::ZSTD_STREAM,
            42,
            99,
            env.to_bytes(),
        );
        let encoded = frame.encode();
        let mut partial = BytesMut::from(&encoded[..10]);
        assert!(AdkFrame::decode_from_buf(&mut partial).unwrap().is_none());
        partial.extend_from_slice(&encoded[10..]);
        let decoded = AdkFrame::decode_from_buf(&mut partial).unwrap().unwrap();
        assert_eq!(decoded, frame);
        assert!(partial.is_empty());
        let decoded_env = WireEnvelope::from_bytes(&decoded.payload).unwrap();
        assert_eq!(decoded_env, env);
    }
}
