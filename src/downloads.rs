//! Fixture-declared file downloads: a stand-in for link-hosted large
//! files (iCloud Mail Drop and kin) that a client follows out of an
//! incoming message and downloads over HTTP.
//!
//! Each `[[download]]` row (Lua `download({...})`) is served unauthenticated
//! on the JMAP HTTP listener at `GET /files/{id}/{name}` (the `{name}`
//! segment is cosmetic, like JMAP's download template, and `/files/{id}`
//! answers too). The path is stable across runs and ports, so an email
//! fixture can embed it after whatever host the client is configured to
//! use for the link. Bytes come from a file next to the fixture
//! (`data_path`) or are synthesized from a fixed pattern (`size`), which
//! stages a multi-gigabyte file without one on disk. A row can stage a
//! delay (`latency_ms`), a failure status (`status`, any 4xx / 5xx), or a
//! body that stops short (`truncate_at`): the response announces the full
//! `Content-Length`, sends the first `truncate_at` bytes, then drops the
//! connection. Single `bytes=` ranges are honoured (206 / 416); the cut
//! is a file offset, so only a response spanning it is cut and a resume
//! from the cut point completes the file. Every file carries a strong,
//! content-derived `ETag`, and a `Range` under a non-matching `If-Range`
//! is served whole, so a client resumes only the file it started. The
//! same routes are also served over TLS on the opt-in
//! `--files-tls-port` listener (`run.rs`). A query string is ignored.
//! See `reference/downloads.md`.

use std::collections::BTreeMap;
use std::path::Path as FsPath;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;

use crate::routes::AppState;

/// The pattern a synthesized (`size`-only) download repeats. Fixed, so
/// the bytes at any offset are the same on every run.
const PATTERN: &[u8] = b"saehrimnir download stand-in\n";

/// Largest frame the body hands hyper at once.
const CHUNK: u64 = 64 * 1024;

/// How long a truncated body holds the connection after its prefix
/// before dropping it (see `DownloadBody::poll_frame`).
const TRUNCATE_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// One fixture-declared download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// URL path segment: `/files/{id}/...`.
    pub id: String,
    /// File name, echoed in `Content-Disposition`.
    pub name: String,
    pub content_type: String,
    pub content: DownloadContent,
    /// Extra delay before the response, on top of the latency knob's
    /// `download` tag.
    pub latency_ms: u64,
    pub failure: Option<DownloadFailure>,
    /// Strong entity tag (quoted), derived from the content alone, so it
    /// is the same on every run and moves only when the bytes would.
    pub etag: String,
}

/// The strong ETag of `content`: SHA-256 of the file bytes, or of the
/// size plus the fixed pattern for a synthesized file (hashing a
/// multi-gigabyte pattern would cost load time for nothing; the size
/// and pattern determine every byte).
fn content_etag(content: &DownloadContent) -> String {
    use graviola::hashing::{Hash as _, HashContext as _, Sha256};
    let digest = match content {
        DownloadContent::Bytes(b) => Sha256::hash(b),
        DownloadContent::Synthetic(n) => {
            let mut ctx = Sha256::new();
            ctx.update(b"synthetic\0");
            ctx.update(&n.to_be_bytes());
            ctx.update(PATTERN);
            ctx.finish()
        }
    };
    let hex: String = digest.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("\"{hex}\"")
}

/// Where a download's bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadContent {
    /// Read from `data_path` at load.
    Bytes(Arc<Vec<u8>>),
    /// `size` bytes of [`PATTERN`], generated as served.
    Synthetic(u64),
}

impl DownloadContent {
    pub fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => b.len() as u64,
            Self::Synthetic(n) => *n,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes in `[start, end)`. Callers keep `end <= len()` and the
    /// span within [`CHUNK`].
    #[allow(clippy::cast_possible_truncation)]
    fn slice(&self, start: u64, end: u64) -> Bytes {
        match self {
            Self::Bytes(b) => Bytes::copy_from_slice(&b[start as usize..end as usize]),
            Self::Synthetic(_) => {
                let plen = PATTERN.len() as u64;
                (start..end)
                    .map(|i| PATTERN[(i % plen) as usize])
                    .collect::<Vec<u8>>()
                    .into()
            }
        }
    }
}

/// A staged failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFailure {
    /// Answer this status (4xx / 5xx) with no file bytes.
    Status(u16),
    /// A response whose span crosses this file offset announces its full
    /// length, sends bytes up to the offset, then drops the connection.
    TruncateAt(u64),
}

/// TOML `[[download]]` / Lua `download({...})`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawDownload {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) data_path: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
    #[serde(default)]
    pub(crate) content_type: Option<String>,
    #[serde(default)]
    pub(crate) latency_ms: Option<u64>,
    #[serde(default)]
    pub(crate) status: Option<u16>,
    #[serde(default)]
    pub(crate) truncate_at: Option<u64>,
}

/// Validate the raw rows and load their bytes, keyed by id.
pub(crate) fn normalize(
    raws: Vec<RawDownload>,
    fixture_dir: &FsPath,
) -> Result<BTreeMap<String, Download>, String> {
    let mut out = BTreeMap::new();
    for raw in raws {
        let id = raw.id;
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
            || id == "."
            || id == ".."
        {
            return Err(format!(
                "download {id:?}: id must be non-empty URL-safe ASCII (letters, digits, - _ . ~)"
            ));
        }
        let name = raw.name.unwrap_or_else(|| id.clone());
        if name.is_empty() || name.contains('/') || name.chars().any(char::is_control) {
            return Err(format!(
                "download {id:?}: name {name:?} must be non-empty with no '/' or control characters"
            ));
        }
        let content = match (raw.data_path, raw.size) {
            (Some(p), None) => {
                let path = fixture_dir.join(&p);
                let data = std::fs::read(&path)
                    .map_err(|e| format!("download {id:?}: read {}: {e}", path.display()))?;
                DownloadContent::Bytes(Arc::new(data))
            }
            (None, Some(n)) => DownloadContent::Synthetic(n),
            _ => {
                return Err(format!(
                    "download {id:?}: exactly one of data_path or size is required"
                ));
            }
        };
        let failure = match (raw.status, raw.truncate_at) {
            (None, None) => None,
            (Some(s), None) => {
                if !(400..=599).contains(&s) {
                    return Err(format!(
                        "download {id:?}: status {s} must be a 4xx or 5xx failure"
                    ));
                }
                Some(DownloadFailure::Status(s))
            }
            (None, Some(t)) => {
                if t >= content.len() {
                    return Err(format!(
                        "download {id:?}: truncate_at {t} must be below the file size {}",
                        content.len()
                    ));
                }
                Some(DownloadFailure::TruncateAt(t))
            }
            (Some(_), Some(_)) => {
                return Err(format!(
                    "download {id:?}: status and truncate_at are exclusive"
                ));
            }
        };
        let content_type = raw
            .content_type
            .unwrap_or_else(|| "application/octet-stream".to_string());
        if content_type.chars().any(char::is_control) {
            return Err(format!(
                "download {id:?}: content_type holds a control character"
            ));
        }
        let dl = Download {
            id: id.clone(),
            name,
            content_type,
            etag: content_etag(&content),
            content,
            latency_ms: raw.latency_ms.unwrap_or(0),
            failure,
        };
        if out.insert(id.clone(), dl).is_some() {
            return Err(format!("duplicate download id {id:?}"));
        }
    }
    Ok(out)
}

/// The `/files/...` routes, merged into the JMAP listener's router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/files/{id}", get(serve_bare))
        .route("/files/{id}/{name}", get(serve_named))
        .with_state(state)
}

async fn serve_bare(
    State(state): State<AppState>,
    conn: crate::connection_id::OptConnId,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    serve(state, conn.0, &headers, id).await
}

async fn serve_named(
    State(state): State<AppState>,
    conn: crate::connection_id::OptConnId,
    headers: HeaderMap,
    Path((id, _name)): Path<(String, String)>,
) -> Response {
    serve(state, conn.0, &headers, id).await
}

/// What a `Range` header asks of a file of `total` bytes.
#[derive(Debug, PartialEq, Eq)]
enum RangeAsk {
    /// No usable range: serve the whole file.
    Whole,
    /// `[start, end)`.
    Span(u64, u64),
    /// Syntactically a single range, but none of it lies in the file.
    Unsatisfiable,
}

/// Parse a single `bytes=` range (RFC 9110 14.2). A multi-range or a
/// malformed header is ignored, which the RFC permits.
fn parse_range(value: Option<&str>, total: u64) -> RangeAsk {
    let Some(spec) = value.and_then(|v| v.trim().strip_prefix("bytes=")) else {
        return RangeAsk::Whole;
    };
    if spec.contains(',') {
        return RangeAsk::Whole;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return RangeAsk::Whole;
    };
    let parse = |s: &str| -> Option<u64> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            None
        } else {
            s.parse().ok()
        }
    };
    match (first.is_empty(), last.is_empty()) {
        // Suffix range: the last N bytes.
        (true, false) => match parse(last) {
            Some(0) => RangeAsk::Unsatisfiable,
            Some(n) => RangeAsk::Span(total.saturating_sub(n), total),
            None => RangeAsk::Whole,
        },
        (false, _) => {
            let Some(start) = parse(first) else {
                return RangeAsk::Whole;
            };
            let end = if last.is_empty() {
                total
            } else {
                match parse(last) {
                    Some(l) if l >= start => l.saturating_add(1).min(total),
                    _ => return RangeAsk::Whole,
                }
            };
            if start >= total {
                RangeAsk::Unsatisfiable
            } else {
                RangeAsk::Span(start, end)
            }
        }
        (true, true) => RangeAsk::Whole,
    }
}

async fn serve(state: AppState, conn: Option<u64>, headers: &HeaderMap, id: String) -> Response {
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let found = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        fixture.downloads.get(&id).cloned()
    };
    let outcome = match &found {
        None => "not_found".to_string(),
        Some(d) => match d.failure {
            Some(DownloadFailure::Status(s)) => format!("status {s}"),
            Some(DownloadFailure::TruncateAt(t)) => format!("truncate_at {t}"),
            None => "ok".to_string(),
        },
    };
    state.shared.request_log.record_with_conn(
        "download",
        format!("GET /files/{id}"),
        json!({ "id": id, "range": range_header, "outcome": outcome }),
        conn,
    );
    state.shared.latency.sleep_for("download").await;
    let Some(dl) = found else {
        return (StatusCode::NOT_FOUND, format!("download {id} not found\n")).into_response();
    };
    if dl.latency_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(dl.latency_ms)).await;
    }
    if let Some(DownloadFailure::Status(s)) = dl.failure {
        let code = StatusCode::from_u16(s).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (code, format!("download {id} staged to fail with {s}\n")).into_response();
    }
    let total = dl.content.len();
    let disposition = format!(
        "attachment; filename*=UTF-8''{}",
        crate::routes::rfc5987_encode(&dl.name)
    );
    // RFC 9110 13.1.5: a Range under an If-Range that does not name the
    // current representation by its strong ETag is ignored, and the
    // whole file is sent. There is no Last-Modified, so a date never
    // matches; a weak tag never matches a strong comparison.
    let if_range = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok());
    let range_header = match if_range {
        Some(v) if v.trim() != dl.etag => None,
        _ => range_header,
    };
    let (status, start, end) = match parse_range(range_header, total) {
        RangeAsk::Whole => (StatusCode::OK, 0, total),
        RangeAsk::Span(s, e) => (StatusCode::PARTIAL_CONTENT, s, e),
        RangeAsk::Unsatisfiable => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [
                    (header::CONTENT_RANGE, format!("bytes */{total}")),
                    (header::ACCEPT_RANGES, "bytes".to_string()),
                    (header::ETAG, dl.etag.clone()),
                ],
            )
                .into_response();
        }
    };
    let cut = match dl.failure {
        // The cut lies at a file offset: a response spanning it stops
        // there, and a range starting at or past it (the resume) is whole.
        Some(DownloadFailure::TruncateAt(t)) if start < t && t < end => Some(t),
        _ => None,
    };
    let body = DownloadBody {
        content: dl.content.clone(),
        pos: start,
        stop: cut.unwrap_or(end),
        announced: end - start,
        fail_at_stop: cut.is_some(),
        failed: false,
        pause: None,
    };
    let mut resp = Response::new(Body::new(body));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    let mut put = |name: header::HeaderName, value: String| {
        if let Ok(v) = header::HeaderValue::from_str(&value) {
            h.insert(name, v);
        }
    };
    put(header::CONTENT_TYPE, dl.content_type.clone());
    put(header::CONTENT_DISPOSITION, disposition);
    put(header::ACCEPT_RANGES, "bytes".to_string());
    put(header::ETAG, dl.etag.clone());
    put(header::CONTENT_LENGTH, (end - start).to_string());
    if status == StatusCode::PARTIAL_CONTENT {
        put(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{total}", end.saturating_sub(1)),
        );
    }
    resp
}

/// Streams `[pos, stop)` in [`CHUNK`] frames while announcing
/// `announced` bytes. When `fail_at_stop` is set the body errors at
/// `stop`, which makes hyper abort the connection short of the
/// announced length: the truncated transfer a client must notice.
struct DownloadBody {
    content: DownloadContent,
    pos: u64,
    stop: u64,
    announced: u64,
    fail_at_stop: bool,
    failed: bool,
    pause: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl http_body::Body for DownloadBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, std::io::Error>>> {
        if self.pos < self.stop {
            let end = (self.pos + CHUNK).min(self.stop);
            let data = self.content.slice(self.pos, end);
            self.pos = end;
            return Poll::Ready(Some(Ok(http_body::Frame::data(data))));
        }
        if self.fail_at_stop && !self.failed {
            // Park once before erroring: hyper flushes what it holds
            // (head and prefix) when the body goes pending, whereas an
            // error on the very next poll discards the unflushed bytes
            // and the client would see no response at all.
            let pause = self
                .pause
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(TRUNCATE_PAUSE)));
            if pause.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.failed = true;
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "staged download truncation",
            ))));
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.pos >= self.stop && (!self.fail_at_stop || self.failed)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.announced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 10), RangeAsk::Whole);
        assert_eq!(parse_range(Some("bytes=2-4"), 10), RangeAsk::Span(2, 5));
        assert_eq!(parse_range(Some("bytes=2-"), 10), RangeAsk::Span(2, 10));
        assert_eq!(parse_range(Some("bytes=-3"), 10), RangeAsk::Span(7, 10));
        assert_eq!(parse_range(Some("bytes=5-99"), 10), RangeAsk::Span(5, 10));
        assert_eq!(parse_range(Some("bytes=10-"), 10), RangeAsk::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 10), RangeAsk::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=4-2"), 10), RangeAsk::Whole);
        assert_eq!(parse_range(Some("bytes=0-1,3-4"), 10), RangeAsk::Whole);
        assert_eq!(parse_range(Some("items=0-1"), 10), RangeAsk::Whole);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn loader_refusals() {
        let cases = [
            ("id = \"a/b\"\nsize = 1", "URL-safe"),
            ("id = \"..\"\nsize = 1", "URL-safe"),
            ("id = \"a\"", "exactly one of"),
            (
                "id = \"a\"\nsize = 1\ndata_path = \"blobs/sample.txt\"",
                "exactly one of",
            ),
            ("id = \"a\"\nsize = 1\nname = \"x/y\"", "no '/'"),
            ("id = \"a\"\nsize = 1\nstatus = 200", "4xx or 5xx"),
            (
                "id = \"a\"\nsize = 10\ntruncate_at = 10",
                "below the file size",
            ),
            (
                "id = \"a\"\nsize = 10\ntruncate_at = 1\nstatus = 404",
                "exclusive",
            ),
            (
                "id = \"a\"\nsize = 1\n\n[[download]]\nid = \"a\"\nsize = 2",
                "duplicate",
            ),
            ("id = \"a\"\ndata_path = \"blobs/missing.bin\"", "read "),
        ];
        for (body, want) in cases {
            let text = format!("name = \"x\"\n[[download]]\n{body}\n");
            let raw: crate::fixture::RawFixture = toml::from_str(&text).unwrap();
            let err = normalize(raw.downloads, FsPath::new("fixtures")).unwrap_err();
            assert!(err.contains(want), "{body:?}: {err}");
        }
        let unknown = "name = \"x\"\n[[download]]\nid = \"a\"\nsize = 1\nbogus = 1\n";
        assert!(toml::from_str::<crate::fixture::RawFixture>(unknown).is_err());
    }

    #[test]
    fn synthetic_bytes_follow_the_pattern() {
        let c = DownloadContent::Synthetic(100);
        let plen = PATTERN.len();
        assert_eq!(&c.slice(0, 5)[..], &PATTERN[..5]);
        assert_eq!(c.slice(plen as u64, plen as u64 + 3)[..], PATTERN[..3]);
    }
}
