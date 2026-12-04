use anyhow::Result;
use zstd::stream::raw::{Decoder, Encoder, InBuffer, Operation, OutBuffer};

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
        // 4-byte uncompressed length header enables exact preallocation and exact drain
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
}

impl StreamZstdDecoder {
    pub fn new() -> Result<Self> {
        let decoder = Decoder::with_dictionary(AGENTSDOCK_PROTOCOL_DICT)?;
        Ok(Self { decoder })
    }

    pub fn decompress_frame(&mut self, compressed: &[u8]) -> Result<Vec<u8>> {
        if compressed.len() < 4 {
            anyhow::bail!("truncated zstd stream frame header");
        }
        let expected_len =
            u32::from_be_bytes([compressed[0], compressed[1], compressed[2], compressed[3]]) as usize;
        if expected_len > 64 * 1024 * 1024 {
            anyhow::bail!("zstd decompressed frame exceeds 64 MiB limit: {}", expected_len);
        }
        let mut out = Vec::with_capacity(expected_len);
        let mut in_buf = InBuffer::around(&compressed[4..]);
        let mut scratch = vec![0u8; 64 * 1024];

        while out.len() < expected_len {
            let mut out_buf = OutBuffer::around(&mut scratch);
            self.decoder.run(&mut in_buf, &mut out_buf)?;
            let produced = out_buf.pos();
            out.extend_from_slice(out_buf.as_slice());
            if produced == 0 && in_buf.pos >= in_buf.src.len() {
                anyhow::bail!(
                    "zstd frame underflow: expected {} bytes, got {}",
                    expected_len,
                    out.len()
                );
            }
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
}
