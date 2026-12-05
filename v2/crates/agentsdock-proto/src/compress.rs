use anyhow::Result;
use zstd::stream::raw::{Decoder, Encoder, InBuffer, Operation, OutBuffer};

/// Hard ceiling for any single decompressed ADK2 streaming Zstd frame.
pub const DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Tight pre-authentication ceiling so unauthenticated peers cannot trigger large allocations.
pub const PRE_AUTH_MAX_DECOMPRESSED_FRAME_BYTES: usize = 64 * 1024;
const INITIAL_OUTPUT_CAP_BYTES: usize = 64 * 1024;

/// Pre-shared AgentsDock protocol dictionary seeded with high-frequency JSON/Protobuf/ANSI tokens.
/// Gives immediate compression gains even on the very first 60-byte delta frame.
pub const AGENTSDOCK_PROTOCOL_DICT: &[u8] = concat!(
    r#"{"seq":,"id":"evt_","session_id":"sess_","type":"assistant_delta","ts":"2026-"#,
    r#""run_id":"run_","backend":"claude","codex","cursor","gemini","opencode","text":""#,
    r#""tool_use","tool_result","tool_name":"Bash","Read","Edit","Write","Grep","Glob",""#,
    r#""turn_started","turn_finished","reasoning_summary_stream","session_summary",""#,
    r#""latest_event_seq":,"latest_agent_event_seq":,"last_read_agent_event_seq":,"running":true,"false,"#,
    r#""output_blob":{"sha256":"","byte_size":,"head_preview":"","tail_preview":""},"#,
    r#""changed_rows":[{"row":,"text":"","attrs":""}],"cursor_row":,"cursor_col":,"#,
    "\x1b[0m\x1b[1m\x1b[32m\x1b[33m\x1b[34m\x1b[36m\x1b[38;5;\r\n```rust\n```python\n```typescript\n"
).as_bytes();

/// Stateful streaming Zstd encoder: preserves the rolling LZ77 sliding window across frames.
/// Unlike per-message gzip/zstd (used by standard gRPC), 50-byte token deltas compress against
/// previous frames in the same stream plus the pre-shared protocol dictionary.
pub struct StreamZstdEncoder {
    encoder: Encoder<'static>,
    raw_bytes: u64,
    wire_bytes: u64,
}

impl StreamZstdEncoder {
    pub fn new(level: i32) -> Result<Self> {
        let encoder = Encoder::with_dictionary(level, AGENTSDOCK_PROTOCOL_DICT)?;
        Ok(Self {
            encoder,
            raw_bytes: 0,
            wire_bytes: 0,
        })
    }

    pub fn compress_frame(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        self.raw_bytes += input.len() as u64;
        let mut out = Vec::with_capacity(input.len() / 2 + 68);
        // 4-byte uncompressed length header enables exact length verification and exact drain
        // termination on multi-chunk frames without guessing zstd internal buffer state.
        out.extend_from_slice(&(input.len() as u32).to_be_bytes());
        let mut in_buf = InBuffer::around(input);
        let mut scratch = vec![0u8; 32 * 1024];

        while in_buf.pos < in_buf.src.len() {
            let mut out_buf = OutBuffer::around(&mut scratch);
            self.encoder.run(&mut in_buf, &mut out_buf)?;
            out.extend_from_slice(out_buf.as_slice());
        }

        loop {
            let mut out_buf = OutBuffer::around(&mut scratch);
            let remaining = self.encoder.flush(&mut out_buf)?;
            out.extend_from_slice(out_buf.as_slice());
            if remaining == 0 {
                break;
            }
        }

        self.wire_bytes += out.len() as u64;
        Ok(out)
    }

    pub fn stats(&self) -> (u64, u64) {
        (self.raw_bytes, self.wire_bytes)
    }
}

/// Paired stateful streaming Zstd decoder. Must receive frames in exact stream order.
pub struct StreamZstdDecoder {
    decoder: Decoder<'static>,
    max_frame_bytes: usize,
}

impl StreamZstdDecoder {
    pub fn new() -> Result<Self> {
        Self::with_max_frame_bytes(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES)
    }

    pub fn with_max_frame_bytes(max_frame_bytes: usize) -> Result<Self> {
        let decoder = Decoder::with_dictionary(AGENTSDOCK_PROTOCOL_DICT)?;
        Ok(Self {
            decoder,
            max_frame_bytes: max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES),
        })
    }

    pub fn set_max_frame_bytes(&mut self, max_frame_bytes: usize) {
        self.max_frame_bytes = max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
    }

    pub fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    pub fn decompress_frame(&mut self, compressed: &[u8]) -> Result<Vec<u8>> {
        self.decompress_frame_with_limit(compressed, self.max_frame_bytes)
    }

    pub fn decompress_frame_with_limit(
        &mut self,
        compressed: &[u8],
        max_frame_bytes: usize,
    ) -> Result<Vec<u8>> {
        if compressed.len() < 4 {
            anyhow::bail!("truncated zstd stream frame header");
        }
        let expected_len = u32::from_be_bytes([
            compressed[0],
            compressed[1],
            compressed[2],
            compressed[3],
        ]) as usize;
        let limit = max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
        if expected_len > limit {
            anyhow::bail!(
                "zstd decompressed frame exceeds {} byte limit: {}",
                limit,
                expected_len
            );
        }

        // Bound initial allocation so an untrusted header cannot force multi-MiB upfront allocation.
        let mut out = Vec::with_capacity(expected_len.min(INITIAL_OUTPUT_CAP_BYTES));
        let mut in_buf = InBuffer::around(&compressed[4..]);
        let mut scratch = vec![0u8; INITIAL_OUTPUT_CAP_BYTES];

        // Always run at least once so `expected_len == 0` still drains the empty Zstd frame header/block
        // and keeps the stateful decoder synchronized for subsequent frames on the same stream.
        loop {
            let prev_in = in_buf.pos;
            let mut out_buf = OutBuffer::around(&mut scratch);
            self.decoder.run(&mut in_buf, &mut out_buf)?;
            let produced = out_buf.pos();
            if produced > 0 {
                let new_len = out.len().saturating_add(produced);
                if new_len > expected_len {
                    anyhow::bail!(
                        "zstd frame overshoot: expected {} bytes, decoded at least {}",
                        expected_len,
                        new_len
                    );
                }
                out.extend_from_slice(out_buf.as_slice());
            }
            if in_buf.pos >= in_buf.src.len() && produced < scratch.len() {
                break;
            }
            if in_buf.pos == prev_in && produced == 0 {
                break;
            }
        }

        if in_buf.pos < in_buf.src.len() {
            anyhow::bail!(
                "zstd frame has {} unread trailing bytes",
                in_buf.src.len() - in_buf.pos
            );
        }
        if out.len() != expected_len {
            anyhow::bail!(
                "zstd frame length mismatch: expected {} bytes, got {}",
                expected_len,
                out.len()
            );
        }
        Ok(out)
    }
}

/// Stateless gzip helper for legacy HTTP/1.1 compatibility comparisons.
pub fn gzip_stateless(input: &[u8]) -> Result<Vec<u8>> {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
    enc.write_all(input)?;
    Ok(enc.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stateful_zstd_vastly_beats_per_frame_gzip_on_token_stream() {
        let mut enc = StreamZstdEncoder::new(3).unwrap();
        let mut dec = StreamZstdDecoder::new().unwrap();

        let mut total_raw = 0usize;
        let mut total_zstd = 0usize;
        let mut total_per_msg_gzip = 0usize;

        for i in 0..200 {
            let msg = format!(
                r#"{{"seq":{},"id":"evt_{:06}","session_id":"sess_26b42e03d91f4471","type":"assistant_delta","ts":"2026-12-04T15:00:{:02}Z","run_id":"run_001","backend":"claude","text":"token chunk {} for streaming benchmark "}}"#,
                i + 1,
                i + 1,
                i % 60,
                i
            );
            let raw = msg.as_bytes();
            let z = enc.compress_frame(raw).unwrap();
            let restored = dec.decompress_frame(&z).unwrap();
            assert_eq!(restored, raw);

            let gz = gzip_stateless(raw).unwrap();
            total_raw += raw.len();
            total_zstd += z.len();
            total_per_msg_gzip += gz.len();
        }

        // Stateful zstd must beat raw by >5x and beat per-message gzip by >3x!
        assert!(
            total_zstd * 5 < total_raw,
            "expected >5x stateful compression, got raw={} zstd={}",
            total_raw,
            total_zstd
        );
        assert!(
            total_zstd * 3 < total_per_msg_gzip,
            "expected stateful zstd ({}) to be <1/3 of per-msg gzip ({})",
            total_zstd,
            total_per_msg_gzip
        );

        // Regression test: large >200 KB single frame must drain completely without truncation!
        let large: Vec<u8> = (0..220_000).map(|i| ((i * 31) % 95 + 32) as u8).collect();
        let lz = enc.compress_frame(&large).unwrap();
        let restored_large = dec.decompress_frame(&lz).unwrap();
        assert_eq!(restored_large, large);
    }

    #[test]
    fn zero_len_frame_drains_and_preserves_stream_sync() {
        let mut enc = StreamZstdEncoder::new(3).unwrap();
        let mut dec = StreamZstdDecoder::new().unwrap();

        // Empty frame from encoder before and between real frames stays synchronized
        let z0 = enc.compress_frame(b"").unwrap();
        assert_eq!(dec.decompress_frame(&z0).unwrap(), b"");

        let z1 = enc.compress_frame(b"first non-empty payload").unwrap();
        assert_eq!(dec.decompress_frame(&z1).unwrap(), b"first non-empty payload");

        let z2 = enc.compress_frame(b"").unwrap();
        assert_eq!(dec.decompress_frame(&z2).unwrap(), b"");

        let z3 = enc.compress_frame(b"second non-empty payload after empty").unwrap();
        assert_eq!(
            dec.decompress_frame(&z3).unwrap(),
            b"second non-empty payload after empty"
        );

        // Explicit 0-byte standalone Zstd frame bytes MUST be drained by decoder
        let empty_zstd_bytes = zstd::bulk::compress(b"", 3).unwrap();
        assert!(!empty_zstd_bytes.is_empty());
        let mut framed_empty = 0u32.to_be_bytes().to_vec();
        framed_empty.extend_from_slice(&empty_zstd_bytes);
        let mut dec_fresh = StreamZstdDecoder::new().unwrap();
        assert_eq!(dec_fresh.decompress_frame(&framed_empty).unwrap(), b"");

        // Corrupt bytes behind expected_len == 0 MUST be rejected (not silently skipped)
        let corrupt_zero = vec![0, 0, 0, 0, 0xff, 0xfe, 0xfd, 0xfc];
        let mut dec_corrupt = StreamZstdDecoder::new().unwrap();
        assert!(dec_corrupt.decompress_frame(&corrupt_zero).is_err());
    }

    #[test]
    fn rejects_overshoot_underflow_trailing_and_dos_limits() {
        let mut enc = StreamZstdEncoder::new(3).unwrap();
        let valid = enc.compress_frame(b"hello world payload 1234567890").unwrap();

        // 1. Pre-auth / configurable limit enforcement
        let mut dec_small = StreamZstdDecoder::with_max_frame_bytes(16).unwrap();
        let err = dec_small.decompress_frame(&valid).unwrap_err();
        assert!(err.to_string().contains("exceeds"));

        // 2. Overshoot: header claims 5 bytes, compressed stream produces 30 bytes
        let mut overshoot = valid.clone();
        overshoot[0..4].copy_from_slice(&5u32.to_be_bytes());
        let mut dec_over = StreamZstdDecoder::new().unwrap();
        let err = dec_over.decompress_frame(&overshoot).unwrap_err();
        assert!(err.to_string().contains("overshoot"));

        // 3. Underflow / fake huge expected_len DoS (does NOT allocate 64 MiB upfront)
        let mut fake_huge = valid.clone();
        fake_huge[0..4].copy_from_slice(&(60u32 * 1024 * 1024).to_be_bytes());
        let mut dec_under = StreamZstdDecoder::new().unwrap();
        let err = dec_under.decompress_frame(&fake_huge).unwrap_err();
        assert!(err.to_string().contains("length mismatch"));

        // 4. Trailing corrupt bytes rejected
        let mut trailing = valid.clone();
        trailing.extend_from_slice(&[0xff, 0xfe, 0xfd, 0xfc]);
        let mut dec_trail = StreamZstdDecoder::new().unwrap();
        assert!(dec_trail.decompress_frame(&trailing).is_err());
    }
}
