//! Unified async HTTP file-range streaming (`tokio::fs::File` + `AsyncSeekExt` +
//! `tokio_util::io::ReaderStream`) with `If-None-Match`, `If-Range`, Unix `(dev, ino)`
//! pinning, `HEAD`, and constant O(chunk_size) memory usage.

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::io::SeekFrom;
use std::path::Path;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, Take};
use tokio_util::io::ReaderStream;

pub const DEFAULT_RANGE_CHUNK_BYTES: usize = 64 * 1024;
const MAX_RANGE_HEADER_LEN: usize = 256;

/// Bounded async file-slice stream backed by `tokio::fs::File` + `ReaderStream`.
pub type RangeFileStream = ReaderStream<Take<File>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeParseResult {
    None,
    Valid(u64, u64),
    Unsatisfiable,
}

#[derive(Debug, Clone)]
pub struct RangeStreamOptions {
    pub content_type: String,
    pub etag: Option<String>,
    pub content_disposition: Option<String>,
    pub cache_control: Option<String>,
    pub extra_headers: Vec<(HeaderName, HeaderValue)>,
    pub is_head: bool,
    pub chunk_size: usize,
    pub expected_inode: Option<(u64, u64)>,
}

impl Default for RangeStreamOptions {
    fn default() -> Self {
        Self {
            content_type: "application/octet-stream".to_string(),
            etag: None,
            content_disposition: None,
            cache_control: None,
            extra_headers: Vec::new(),
            is_head: false,
            chunk_size: DEFAULT_RANGE_CHUNK_BYTES,
            expected_inode: None,
        }
    }
}

/// Parses a single HTTP byte range (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`).
/// Multi-range specs and malformed or out-of-bounds ranges return `RangeParseResult::Unsatisfiable`.
pub fn parse_single_byte_range(header: &str, total_len: u64) -> RangeParseResult {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return RangeParseResult::None;
    }
    if trimmed.len() > MAX_RANGE_HEADER_LEN || total_len == 0 {
        return RangeParseResult::Unsatisfiable;
    }
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return RangeParseResult::Unsatisfiable;
    }
    let spec = trimmed[6..].trim();
    if spec.is_empty() || spec.contains(',') {
        return RangeParseResult::Unsatisfiable;
    }
    let Some((raw_start, raw_end)) = spec.split_once('-') else {
        return RangeParseResult::Unsatisfiable;
    };
    let (a, b) = (raw_start.trim(), raw_end.trim());
    if a.is_empty() && b.is_empty() {
        return RangeParseResult::Unsatisfiable;
    }
    if a.is_empty() {
        let Some(suffix) = parse_ascii_u64(b) else {
            return RangeParseResult::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeParseResult::Unsatisfiable;
        }
        return RangeParseResult::Valid(total_len.saturating_sub(suffix), total_len - 1);
    }
    let Some(start) = parse_ascii_u64(a) else {
        return RangeParseResult::Unsatisfiable;
    };
    if start >= total_len {
        return RangeParseResult::Unsatisfiable;
    }
    if b.is_empty() {
        return RangeParseResult::Valid(start, total_len - 1);
    }
    let Some(end) = parse_ascii_u64(b) else {
        return RangeParseResult::Unsatisfiable;
    };
    if end < start {
        return RangeParseResult::Unsatisfiable;
    }
    RangeParseResult::Valid(start, end.min(total_len - 1))
}

/// Seeks an open `tokio::fs::File` to `start` and returns a `RangeFileStream` yielding at most `len` bytes.
pub async fn build_range_file_stream(
    mut file: File,
    start: u64,
    len: u64,
    chunk_size: usize,
) -> std::io::Result<RangeFileStream> {
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await?;
    }
    Ok(ReaderStream::with_capacity(file.take(len), chunk_size.max(1)))
}

/// Opens `path` asynchronously and serves it with full `If-None-Match`, `If-Range`,
/// Unix `(dev, ino)` pinning, `206 Partial Content` / `416`, `HEAD`, and O(chunk_size) streaming.
pub async fn serve_range_file(
    path: &Path,
    req_headers: &HeaderMap,
    opts: RangeStreamOptions,
) -> Response {
    let file = match File::open(path).await {
        Ok(f) => f,
        Err(_) => return json_detail_response(StatusCode::NOT_FOUND, "file not found on disk"),
    };
    serve_open_range_file(file, req_headers, opts).await
}

/// Same as [`serve_range_file`], operating on an already-opened `tokio::fs::File`
/// (e.g. opened with `O_NOFOLLOW | O_NONBLOCK` to prevent symlink/FIFO races).
pub async fn serve_open_range_file(
    file: File,
    req_headers: &HeaderMap,
    opts: RangeStreamOptions,
) -> Response {
    let Ok(meta) = file.metadata().await else {
        return json_detail_response(StatusCode::NOT_FOUND, "file not found");
    };
    if !meta.is_file() {
        return json_detail_response(StatusCode::NOT_FOUND, "file not found");
    }

    if let Some((exp_dev, exp_ino)) = opts.expected_inode {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != exp_dev || meta.ino() != exp_ino {
                return json_detail_response(StatusCode::GONE, "file inode changed");
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (exp_dev, exp_ino);
        }
    }

    let total = meta.len();
    let etag = opts.etag.unwrap_or_else(|| default_etag(&meta));

    let mut h = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&opts.content_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        h.insert(header::ETAG, v);
    }
    if let Some(ref disp) = opts.content_disposition {
        if let Ok(v) = HeaderValue::from_str(disp) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    if let Some(ref cc) = opts.cache_control {
        if let Ok(v) = HeaderValue::from_str(cc) {
            h.insert(header::CACHE_CONTROL, v);
        }
    }
    for (k, v) in opts.extra_headers {
        h.insert(k, v);
    }

    if req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| if_none_match_hits(inm, &etag))
    {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }

    let range_headers: Vec<&HeaderValue> = req_headers.get_all(header::RANGE).iter().collect();
    let if_range_ok = req_headers
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|ir| {
            let trimmed = ir.trim();
            !trimmed.starts_with("W/") && trimmed == etag
        })
        .unwrap_or(true);

    let slice = if !range_headers.is_empty() && if_range_ok {
        if range_headers.len() > 1 {
            return unsatisfiable_response(h, total);
        }
        let Ok(raw) = range_headers[0].to_str() else {
            return unsatisfiable_response(h, total);
        };
        match parse_single_byte_range(raw, total) {
            RangeParseResult::None => None,
            RangeParseResult::Valid(start, end) => Some((start, end)),
            RangeParseResult::Unsatisfiable => return unsatisfiable_response(h, total),
        }
    } else {
        None
    };

    let (status, start, len) = match slice {
        Some((s, e)) => {
            if let Ok(v) = HeaderValue::from_str(&format!("bytes {s}-{e}/{total}")) {
                h.insert(header::CONTENT_RANGE, v);
            }
            (StatusCode::PARTIAL_CONTENT, s, e - s + 1)
        }
        None => (StatusCode::OK, 0, total),
    };
    if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
        h.insert(header::CONTENT_LENGTH, v);
    }

    if opts.is_head || len == 0 {
        return (status, h, Body::empty()).into_response();
    }

    let stream = match build_range_file_stream(file, start, len, opts.chunk_size).await {
        Ok(s) => s,
        Err(_) => return json_detail_response(StatusCode::INTERNAL_SERVER_ERROR, "range seek failed"),
    };
    (status, h, Body::from_stream(stream)).into_response()
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten()
}

fn default_etag(meta: &std::fs::Metadata) -> String {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("\"{:x}-{:x}\"", meta.len(), mtime_ns)
}

fn if_none_match_hits(raw: &str, etag: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "*" {
        return true;
    }
    trimmed.split(',').map(str::trim).any(|cand| {
        cand == etag || cand.strip_prefix("W/").is_some_and(|w| w == etag)
    })
}

fn unsatisfiable_response(mut h: HeaderMap, total: u64) -> Response {
    if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
        h.insert(header::CONTENT_RANGE, v);
    }
    (
        StatusCode::RANGE_NOT_SATISFIABLE,
        h,
        Json(serde_json::json!({ "detail": "Requested range not satisfiable" })),
    )
        .into_response()
}

fn json_detail_response(status: StatusCode, detail: &str) -> Response {
    (status, Json(serde_json::json!({ "detail": detail }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::time::Instant;

    #[test]
    fn parse_single_byte_range_handles_standard_and_edge_cases() {
        assert_eq!(parse_single_byte_range("", 100), RangeParseResult::None);
        assert_eq!(parse_single_byte_range("   ", 100), RangeParseResult::None);
        assert_eq!(parse_single_byte_range("bytes=0-9", 100), RangeParseResult::Valid(0, 9));
        assert_eq!(parse_single_byte_range("BYTES=2-5", 16), RangeParseResult::Valid(2, 5));
        assert_eq!(parse_single_byte_range("bytes=0-999", 100), RangeParseResult::Valid(0, 99));
        assert_eq!(parse_single_byte_range("bytes=90-", 100), RangeParseResult::Valid(90, 99));
        assert_eq!(parse_single_byte_range("bytes=-10", 100), RangeParseResult::Valid(90, 99));
        assert_eq!(parse_single_byte_range("bytes=-500", 100), RangeParseResult::Valid(0, 99));
        assert_eq!(parse_single_byte_range("bytes=-0", 100), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("bytes=-", 100), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("bytes=100-", 100), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("bytes=10-5", 100), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("bytes=0-1, 2-3", 100), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("bytes=0-0", 0), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("items=0-5", 100), RangeParseResult::Unsatisfiable);
        assert_eq!(parse_single_byte_range("bytes=+0-5", 100), RangeParseResult::Unsatisfiable);
    }

    #[tokio::test]
    async fn serve_range_file_handles_200_206_304_416_head_if_range_and_inode_pin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        std::fs::write(&path, b"0123456789ABCDEF").unwrap();

        let opts = || RangeStreamOptions {
            content_type: "application/octet-stream".into(),
            cache_control: Some("no-store".into()),
            content_disposition: Some("inline".into()),
            ..Default::default()
        };

        // Full 200 + ETag + nosniff
        let resp = serve_range_file(&path, &HeaderMap::new(), opts()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "16");
        let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap().to_string();
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"0123456789ABCDEF");

        // 304 Not Modified on If-None-Match
        let mut h304 = HeaderMap::new();
        h304.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let resp = serve_range_file(&path, &h304, opts()).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

        // 206 Partial Content with matching If-Range
        let mut h206 = HeaderMap::new();
        h206.insert(header::RANGE, HeaderValue::from_static("bytes=4-9"));
        h206.insert(header::IF_RANGE, HeaderValue::from_str(&etag).unwrap());
        let resp = serve_range_file(&path, &h206, opts()).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_RANGE).unwrap(), "bytes 4-9/16");
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "6");
        assert_eq!(to_bytes(resp.into_body(), 1024).await.unwrap().as_ref(), b"456789");

        // Mismatched If-Range -> full 200
        let mut h_mismatch = HeaderMap::new();
        h_mismatch.insert(header::RANGE, HeaderValue::from_static("bytes=4-9"));
        h_mismatch.insert(header::IF_RANGE, HeaderValue::from_static("\"stale\""));
        let resp = serve_range_file(&path, &h_mismatch, opts()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(to_bytes(resp.into_body(), 1024).await.unwrap().len(), 16);

        // 416 Range Not Satisfiable
        let mut h416 = HeaderMap::new();
        h416.insert(header::RANGE, HeaderValue::from_static("bytes=100-200"));
        let resp = serve_range_file(&path, &h416, opts()).await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers().get(header::CONTENT_RANGE).unwrap(), "bytes */16");

        // HEAD returns exact headers and empty body
        let mut head_opts = opts();
        head_opts.is_head = true;
        let resp = serve_range_file(&path, &HeaderMap::new(), head_opts).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "16");
        assert!(to_bytes(resp.into_body(), 1024).await.unwrap().is_empty());

        // Unix (dev, ino) pinning rejects atomic file swap with 410 Gone
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let orig_meta = std::fs::metadata(&path).unwrap();
            let orig_pin = (orig_meta.dev(), orig_meta.ino());
            let swapped = dir.path().join("replacement.bin");
            std::fs::write(&swapped, b"SWAPPED_CONTENT!").unwrap();
            std::fs::rename(&swapped, &path).unwrap();

            let mut pinned_opts = opts();
            pinned_opts.expected_inode = Some(orig_pin);
            let resp = serve_range_file(&path, &HeaderMap::new(), pinned_opts).await;
            assert_eq!(resp.status(), StatusCode::GONE);
        }
    }

    #[tokio::test]
    async fn streaming_range_file_streams_slice_from_large_file_with_constant_chunk_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bin");
        // 8 MiB file, request a 192 KiB slice near the end using 64 KiB chunks.
        let total = 8 * 1024 * 1024usize;
        let mut data = vec![0u8; total];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        std::fs::write(&path, &data).unwrap();

        let start = 7 * 1024 * 1024u64;
        let slice_len = 192 * 1024u64;
        let end = start + slice_len - 1;
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            header::RANGE,
            HeaderValue::from_str(&format!("bytes={start}-{end}")).unwrap(),
        );

        let t0 = Instant::now();
        let resp = serve_range_file(
            &path,
            &req_headers,
            RangeStreamOptions {
                content_type: "application/octet-stream".into(),
                chunk_size: DEFAULT_RANGE_CHUNK_BYTES,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            &format!("bytes {start}-{end}/{total}")
        );
        let mut stream = resp.into_body().into_data_stream();
        let mut streamed = Vec::with_capacity(slice_len as usize);
        let mut chunk_count = 0usize;
        let mut max_chunk = 0usize;
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let bytes = chunk.unwrap();
            assert!(
                bytes.len() <= DEFAULT_RANGE_CHUNK_BYTES,
                "chunk {} exceeded 64 KiB cap: {} bytes",
                chunk_count,
                bytes.len()
            );
            max_chunk = max_chunk.max(bytes.len());
            chunk_count += 1;
            streamed.extend_from_slice(&bytes);
        }
        let elapsed = t0.elapsed();
        assert_eq!(streamed.len(), slice_len as usize);
        assert_eq!(streamed.as_slice(), &data[start as usize..=end as usize]);
        assert!(chunk_count >= 3, "expected chunked streaming (>=3 chunks for 192 KiB), got {chunk_count}");
        eprintln!(
            "[range_stream microbench] file_mib=8 slice_kib=192 chunks={} max_chunk_bytes={} elapsed_ms={:.3}",
            chunk_count,
            max_chunk,
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
