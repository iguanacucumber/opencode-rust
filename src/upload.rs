//! Bounded request-body streaming helpers for upload routes.
//!
//! Upload handlers consume `axum::body::Body` directly (bypassing axum's
//! extractor buffer) and enforce their own limits while streaming: blob
//! uploads and fs writes spool to a temp file in bounded chunks, while
//! session import reads a small explicitly capped body into memory. Temp
//! files are guarded and removed on drop, including on errors, limit
//! rejection and client disconnect.

use axum::{
    Json,
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;

/// Axum's default extractor limit (2 MiB), enforced explicitly by routes
/// that consume the body stream themselves instead of a `Bytes`/`Json`
/// extractor.
pub const DEFAULT_BODY_LIMIT_BYTES: u64 = 2 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum BodyReadError {
    TooLarge { limit: u64 },
    Stream(String),
    Io(io::Error),
}

impl std::fmt::Display for BodyReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyReadError::TooLarge { limit } => write!(f, "request body exceeds {limit} bytes"),
            BodyReadError::Stream(message) => write!(f, "failed to read request body: {message}"),
            BodyReadError::Io(error) => write!(f, "upload temp file I/O failed: {error}"),
        }
    }
}

impl std::error::Error for BodyReadError {}

impl From<io::Error> for BodyReadError {
    fn from(error: io::Error) -> Self {
        BodyReadError::Io(error)
    }
}

/// Clear JSON 413 for upload routes whose streamed body exceeds the limit.
pub fn payload_too_large_response(limit: u64) -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(crate::types::err_body(
            "InvalidRequestError",
            &format!("Request body too large: maximum is {limit} bytes"),
            vec![("kind", json!("Payload"))],
        )),
    )
        .into_response()
}

/// Clear JSON 400 for malformed request bodies / body read failures on
/// routes that parse JSON themselves.
pub fn invalid_payload_response(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(crate::types::err_body(
            "InvalidRequestError",
            message,
            vec![("kind", json!("Payload"))],
        )),
    )
        .into_response()
}

/// Whether an advertised `Content-Length` already exceeds `limit`; lets
/// handlers reject oversized fixed-length uploads before reading a byte.
pub fn content_length_exceeds(headers: &HeaderMap, limit: u64) -> bool {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|length| length > limit)
}

/// Guarded temp file path removed on drop unless persisted. Declare the
/// guard before any open file handle binding so the handle closes first.
pub struct TempFile {
    path: PathBuf,
    armed: bool,
}

impl TempFile {
    pub fn create(dir: &Path, prefix: &str) -> io::Result<(Self, File)> {
        for _ in 0..64 {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let name = format!(".{prefix}-{}-{nanos}-{counter}.tmp", std::process::id());
            let path = dir.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok((Self { path, armed: true }, file));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("failed to create unique upload temp file"))
    }

    pub fn create_with_bytes(dir: &Path, prefix: &str, bytes: &[u8]) -> io::Result<Self> {
        let (temp, mut file) = Self::create(dir, prefix)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(temp)
    }

    pub fn create_by_copying(dir: &Path, prefix: &str, source: &Path) -> io::Result<Self> {
        let (temp, mut output) = Self::create(dir, prefix)?;
        let mut input = File::open(source)?;
        io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        Ok(temp)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically rename this temp file onto `target` (same-directory temp
    /// for atomic replacement). On failure the guard still removes it.
    pub fn persist(mut self, target: &Path) -> io::Result<()> {
        std::fs::rename(&self.path, target)?;
        if let Some(parent) = target.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            if let Err(error) = File::open(parent).and_then(|dir| dir.sync_all()) {
                tracing::warn!(%error, path = %parent.display(), "parent directory fsync failed after persist");
            }
        }
        self.armed = false;
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct StreamedTemp {
    temp: TempFile,
    pub size: u64,
    pub sha256: String,
    prefix: [u8; 8],
    prefix_len: usize,
}

impl StreamedTemp {
    pub fn path(&self) -> &Path {
        self.temp.path()
    }

    pub fn prefix(&self) -> &[u8] {
        &self.prefix[..self.prefix_len]
    }

    pub fn persist(self, target: &Path) -> io::Result<()> {
        self.temp.persist(target)
    }
}

/// Stream a request body into a temp file in `dir` without buffering it in
/// memory, computing its size, SHA-256 and first eight bytes incrementally.
/// The temp file is bounded by `limit` and removed by its guard on any
/// error, limit rejection or future cancellation.
pub async fn stream_body_to_temp(body: Body, dir: &Path, prefix: &str, limit: u64) -> Result<StreamedTemp, BodyReadError> {
    let (temp, std_file) = TempFile::create(dir, prefix)?;
    let mut file = tokio::fs::File::from_std(std_file);
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut prefix_buf = [0u8; 8];
    let mut prefix_len = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| BodyReadError::Stream(error.to_string()))?;
        let new_total = total.checked_add(chunk.len() as u64).ok_or(BodyReadError::TooLarge { limit })?;
        if new_total > limit {
            return Err(BodyReadError::TooLarge { limit });
        }
        if prefix_len < prefix_buf.len() {
            let take = (prefix_buf.len() - prefix_len).min(chunk.len());
            prefix_buf[prefix_len..prefix_len + take].copy_from_slice(&chunk[..take]);
            prefix_len += take;
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        total = new_total;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut sha256 = String::with_capacity(64);
    for byte in digest {
        sha256.push(HEX[(byte >> 4) as usize] as char);
        sha256.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(StreamedTemp {
        temp,
        size: total,
        sha256,
        prefix: prefix_buf,
        prefix_len,
    })
}

/// Read a reqwest response body incrementally, aborting once `limit` bytes
/// have been received. Applies to chunked responses and servers that omit or
/// misstate `Content-Length`.
pub async fn read_response_bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    use futures_util::StreamExt as _;
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("failed to read response: {error}"))?;
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(format!("response exceeded {limit} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Read a request body into memory with an explicit cap, for JSON routes
/// that need a complete bounded document for parsing.
pub async fn read_body_bounded(body: Body, limit: u64) -> Result<Vec<u8>, BodyReadError> {
    let mut out = Vec::new();
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| BodyReadError::Stream(error.to_string()))?;
        let new_total = total.checked_add(chunk.len() as u64).ok_or(BodyReadError::TooLarge { limit })?;
        if new_total > limit {
            return Err(BodyReadError::TooLarge { limit });
        }
        out.extend_from_slice(&chunk);
        total = new_total;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("opencode-rust-upload-unit-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn chunk_stream(chunks: Vec<Vec<u8>>) -> Body {
        Body::from_stream(futures_util::stream::iter(
            chunks.into_iter().map(|chunk| Ok::<Bytes, io::Error>(Bytes::from(chunk))),
        ))
    }

    #[tokio::test]
    async fn stream_body_to_temp_hashes_and_cleans_up() {
        let dir = test_dir("hash");
        let body = chunk_stream(vec![b"ab".to_vec(), b"cdef".to_vec()]);
        let streamed = stream_body_to_temp(body, &dir, "unit-upload", 100).await.unwrap();
        assert_eq!(streamed.size, 6);
        assert_eq!(streamed.sha256, crate::storage::sha256_hex(b"abcdef"));
        assert_eq!(streamed.prefix(), b"abcdef");
        assert_eq!(std::fs::read(streamed.path()).unwrap(), b"abcdef");
        let path = streamed.path().to_path_buf();
        assert!(path.exists());
        drop(streamed);
        assert!(!path.exists(), "dropping StreamedTemp removes the temp file");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stream_body_to_temp_rejects_limit_and_removes_temp() {
        let dir = test_dir("limit");
        let body = chunk_stream(vec![vec![1u8; 4], vec![2u8; 4]]);
        let error = stream_body_to_temp(body, &dir, "unit-upload", 6).await.err().unwrap();
        assert!(matches!(error, BodyReadError::TooLarge { limit: 6 }), "{error}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "limit rejection cleans temp file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_body_bounded_accepts_at_limit_and_rejects_over() {
        let bytes = read_body_bounded(chunk_stream(vec![vec![1u8; 3], vec![2u8; 3]]), 6).await.unwrap();
        assert_eq!(bytes, vec![1, 1, 1, 2, 2, 2]);
        let error = read_body_bounded(chunk_stream(vec![vec![0u8; 7]]), 6).await.err().unwrap();
        assert!(matches!(error, BodyReadError::TooLarge { limit: 6 }), "{error}");
    }

    #[tokio::test]
    async fn body_stream_error_cleans_temp() {
        let dir = test_dir("streamerr");
        let stream = futures_util::stream::iter(vec![
            Ok::<Bytes, io::Error>(Bytes::from_static(b"partial")),
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "client went away")),
        ]);
        let error = stream_body_to_temp(Body::from_stream(stream), &dir, "unit-upload", 100)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, BodyReadError::Stream(_)), "{error}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "stream error cleans temp file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
