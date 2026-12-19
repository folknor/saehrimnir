//! Cross-protocol request log.
//!
//! Process-scoped, in-memory ring of `RequestEntry` rows that every
//! protocol layer appends to as it dispatches commands. Exposed to
//! tests over `GET /test/requests` (snapshot) and `DELETE
//! /test/requests` (clear) on the JMAP HTTP listener so harness
//! scripts can assert "client did/did not call X" without each test
//! plumbing its own capture. Distinct from `smtp::SubmissionLog`,
//! which captures *parsed messages* rather than per-command
//! envelopes.
//!
//! [`RequestLog`] is a cheap-to-clone `Arc<Mutex<..>>` handle threaded
//! into every protocol layer; each command / dispatch event appends one
//! entry. Each entry carries an optional `connection_id` (allocated by
//! `connection_id::next()` once per accepted TCP socket) so harness
//! scripts can group entries by session without this crate fixing an
//! aggregation schema. `GET /test/requests?stable=true` rewrites raw ids
//! to dense first-seen indices for byte-deterministic snapshots. Cleared
//! by `DELETE /test/requests` or `POST /test/fixture/reset`. The
//! consumer-facing contract (routes, entry shape, the on-disk mirror
//! format, and the per-protocol command / detail keys) is in
//! `docs/request-log.md`; this module doc holds the implementation.
//!
//! Determinism note: `received_at` is a wall-clock timestamp
//! (`timeutil::wall_clock`: RFC 3339 UTC, nine fractional digits), so
//! rendered JSON is *not* byte-identical across runs. Tests that
//! need byte-stable output should assert on `protocol` / `command`
//! / `detail` and ignore `received_at`. The wall clock is the only
//! non-deterministic field saehrimnir emits anywhere; we accept the
//! impurity here because timestamps are useful for diagnosing
//! ordering issues in CI logs.
//!
//! # Ring and eviction
//!
//! The ring holds at most [`REQUEST_LOG_CAP`] rows; an append past the
//! cap drops the front row and bumps an eviction counter that lives
//! under the same lock as the rows (`Ring`). `snapshot_counted` clones
//! the rows and reads the counter in one critical section, so the
//! `x-saehrimnir-requests-evicted` header (`test_admin::EVICTED_HEADER`)
//! always describes the snapshot it came with, and a concurrent push
//! waits for the clone rather than racing the cap. `clear` resets rows
//! and counter together. `extend` applies the cap row by row, so a batch
//! larger than the cap still leaves a coherent capped tail.
//!
//! # File mirror ordering
//!
//! The file sink is written before, and outside, the ring lock, so the
//! file and the ring each keep a consistent order of their own but two
//! concurrent recorders may land in opposite orders in the two. See
//! [`FileSink`] for the line format and durability.
//!
//! # Connection ids
//!
//! `connection_id::next()` is called once per accepted socket by the
//! IMAP / SMTP `serve_connection` paths; HTTP listeners are built with
//! `into_make_service_with_connect_info::<ConnInfo>` and handlers read
//! the id through the infallible `OptConnId` extractor, so paths that
//! bypass connect-info (`tower::ServiceExt::oneshot`) and direct
//! `RequestLog::record` calls record `None`. The `?stable=true`
//! projection (`test_admin::list_requests`) builds its dense index per
//! request from the snapshot, so it is stable across restarts.
//!
//! # Adding a protocol or detail key
//!
//! `RequestLog::record` takes any `serde_json::Value`; the contract is
//! conventional, so keep `docs/request-log.md` in step with what you
//! record. Prefer:
//!
//! - One row per logical client request. A request may fan into more
//!   than one recording (Graph and Google mutations add a body row to
//!   the middleware row) but each such second row must be documented.
//! - Stable lower-snake-case keys so scripts can match without
//!   translating.
//! - No secrets. The log is served unauthenticated on `/test/requests`
//!   and mirrored to disk, so SASL payloads, bearer tokens and similar
//!   follow the IMAP / SMTP pattern: record the mechanism, never the
//!   credential. Route mutation bodies through [`body_detail`].
//! - `record_with_conn` with the connection id wherever one is known.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;

/// Maximum number of entries retained in the cross-protocol log.
/// Past this, oldest entries drop off the front. Sized for a long
/// scale-test run (10k-email fixtures with deltas + sweeps); a
/// pathological client still can't grow the log without bound.
///
/// Deliberately not lowered to save heap: the process is a
/// short-lived test peer, and an eviction is silent, so a smaller cap
/// trades memory nobody is short of for whole-run assertions that
/// quietly read an incomplete tail. The row count is the wrong lever
/// for a heap budget anyway - a row's `detail` (JMAP `ids`, IMAP
/// args, HTTP queries) is uncapped; only mutation bodies go through
/// [`body_detail`]'s byte cap.
pub const REQUEST_LOG_CAP: usize = 100_000;

/// One dispatch event. `protocol` is the lowercase protocol tag
/// (`"jmap"`, `"imap"`, `"graph"`, ...; `docs/request-log.md`
/// lists every tag). `command`
/// is the protocol-native verb: a JMAP method name, an IMAP command
/// keyword, an SMTP verb, or for HTTP-based protocols the request
/// `METHOD path` (query string stripped to keep entries stable).
/// `detail` is a free-form JSON object protocol layers populate
/// with whatever structured extras they have on hand (call ids,
/// account ids, sequence sets, query params).
#[derive(Debug, Clone, Serialize)]
pub struct RequestEntry {
    pub protocol: &'static str,
    pub command: String,
    /// Wall clock, rendered by `timeutil::wall_clock` (fixed nine
    /// fractional digits).
    #[serde(serialize_with = "crate::timeutil::serialize_wall_clock")]
    pub received_at: Timestamp,
    pub detail: Value,
    /// Per-accepted-TCP-connection id assigned by
    /// `crate::connection_id::next()` in the listener's
    /// `serve_connection` path. `None` when the entry was recorded
    /// outside any connection boundary - which today means
    /// `tower::ServiceExt::oneshot` test paths (they bypass
    /// axum's `into_make_service_with_connect_info`) and direct
    /// `RequestLog` construction in unit tests. Harness scripts
    /// group entries by this field to assert per-session
    /// behavior (e.g. "one LOGIN + one SELECT per folder").
    /// `GET /test/requests?stable=true` rewrites raw ids to
    /// dense first-seen indices for byte-deterministic snapshots;
    /// see `test_admin::list_requests`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<u64>,
}

/// Shared, cheap-to-clone handle. Backed by a
/// `Mutex<VecDeque<_>>`; the log is process-scoped and capped at
/// `REQUEST_LOG_CAP` entries (drop-oldest). Tests clear it via
/// `DELETE /test/requests` or `POST /test/fixture/reset`.
///
/// Every method `expect("request log mutex poisoned")`. The ring's
/// critical sections run no caller code and no I/O - an append (or a
/// batch of them), a clone for `snapshot`, a `clear` - so nothing
/// under the lock can panic short of allocation failure. If one ever
/// did, the lock would be poisoned and every later recorder would
/// panic its own task (the request it was serving fails; the process
/// keeps running). That is deliberate fail-loud for a test mock: a
/// harness sees failed requests, never silently missing rows.
/// `PoisonError::into_inner` would instead keep recording into a
/// ring a panic may have left half-written.
#[derive(Debug, Clone, Default)]
pub struct RequestLog {
    entries: Arc<Mutex<Ring>>,
    /// Optional on-disk JSON Lines mirror. See [`FileSink`].
    sink: Option<Arc<FileSink>>,
}

/// The in-memory ring plus how many rows it has evicted since the last
/// clear. One lock covers both, so a readout's count always describes
/// exactly the rows it was taken with.
#[derive(Debug, Default)]
struct Ring {
    rows: VecDeque<RequestEntry>,
    evicted: u64,
}

impl Ring {
    fn append(&mut self, entry: RequestEntry) {
        if self.rows.len() >= REQUEST_LOG_CAP {
            self.rows.pop_front();
            self.evicted += 1;
        }
        self.rows.push_back(entry);
    }
}

/// Append-only JSON Lines mirror of the request log, so a consumer's
/// failed harness run keeps a record of what the mock was asked (and
/// what it answered) even when nobody called `GET /test/requests`
/// before teardown, and even when the mock was SIGKILLed.
///
/// Each line is one complete JSON object written with a single
/// `write_all` on an unbuffered `File` under a mutex, so lines never
/// interleave and a killed process leaves every line it reported
/// written (at worst the very last one is torn). Two line kinds:
///
/// - `"kind": "request"` - every [`RequestEntry`] as it is recorded,
///   the same fields `GET /test/requests` serves.
/// - `"kind": "response"` - one per HTTP request on every HTTP
///   listener, written after the handler (including the catchall /
///   fallback 404s) produced its status: `protocol`, `method`,
///   `path`, `query`, `status`, `connection_id`. This is what shows
///   which URL a protocol 404d. IMAP / SMTP have no per-request
///   status line; their `request` lines carry the command.
///
/// Unlike the in-memory ring, the file is not capped and is not
/// cleared by `DELETE /test/requests` or `POST /test/fixture/reset`:
/// it is a forensic record of the whole process lifetime.
#[derive(Debug)]
pub struct FileSink {
    file: Mutex<std::fs::File>,
}

impl FileSink {
    /// Create (truncating) the file at `path`.
    pub fn create(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self {
            file: Mutex::new(std::fs::File::create(path)?),
        })
    }

    /// Write one JSON value as one line. I/O errors are reported on
    /// stderr and otherwise swallowed: losing a forensic line must
    /// never fail the request being served.
    pub fn write_line(&self, value: &Value) {
        use std::io::Write;
        let mut line = value.to_string();
        line.push('\n');
        let mut f = self.file.lock().expect("request log sink mutex poisoned");
        if let Err(e) = f.write_all(line.as_bytes()) {
            eprintln!("saehrimnir: request log file write failed: {e}");
        }
    }
}

impl RequestLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// A log that also mirrors every entry to `sink` (see [`FileSink`]).
    pub fn with_sink(sink: Arc<FileSink>) -> Self {
        Self {
            entries: Arc::default(),
            sink: Some(sink),
        }
    }

    fn sink_entry(&self, entry: &RequestEntry) {
        if let Some(sink) = &self.sink {
            sink.write_line(&serde_json::json!({
                "kind": "request",
                "protocol": entry.protocol,
                "command": entry.command,
                "received_at": crate::timeutil::wall_clock(entry.received_at),
                "detail": entry.detail,
                "connection_id": entry.connection_id,
            }));
        }
    }

    /// Mirror one HTTP response status to the file sink (no-op without
    /// one). Not added to the in-memory ring: `GET /test/requests`
    /// keeps its one-entry-per-dispatch contract.
    pub fn sink_response(
        &self,
        protocol: &'static str,
        method: &str,
        path: &str,
        query: Option<&str>,
        status: u16,
        connection_id: Option<u64>,
    ) {
        if let Some(sink) = &self.sink {
            sink.write_line(&serde_json::json!({
                "kind": "response",
                "protocol": protocol,
                "method": method,
                "path": path,
                "query": query,
                "status": status,
                "received_at": crate::timeutil::wall_clock(Timestamp::now()),
                "connection_id": connection_id,
            }));
        }
    }

    /// Append one entry, evicting the oldest if the ring is full.
    /// The ring lock is held only for the append; the per-protocol
    /// callers build the `RequestEntry` first and hand it over.
    ///
    /// The file sink is written first, outside the ring lock; see the
    /// module docs, "File mirror ordering".
    pub fn push(&self, entry: RequestEntry) {
        self.sink_entry(&entry);
        self.entries
            .lock()
            .expect("request log mutex poisoned")
            .append(entry);
    }

    /// Convenience: build an entry from `protocol` + `command` +
    /// `detail` and stamp `received_at` to `Timestamp::now()`. Most
    /// callers should use this rather than constructing
    /// `RequestEntry` by hand.
    pub fn record(&self, protocol: &'static str, command: impl Into<String>, detail: Value) {
        self.record_with_conn(protocol, command, detail, None);
    }

    /// Like [`record`], but stamps a per-connection id. Used by the
    /// protocol layers from inside `serve_connection` (IMAP, SMTP)
    /// or from an axum handler that extracted
    /// `ConnectInfo<crate::connection_id::ConnInfo>`. Pass `None`
    /// when no connection boundary is meaningful (test-only paths,
    /// background recorders).
    pub fn record_with_conn(
        &self,
        protocol: &'static str,
        command: impl Into<String>,
        detail: Value,
        connection_id: Option<u64>,
    ) {
        self.push(RequestEntry {
            protocol,
            command: command.into(),
            received_at: Timestamp::now(),
            detail,
            connection_id,
        });
    }

    /// Append many entries under one lock acquisition. Used by
    /// JMAP's `api()` so a 16-call batch costs one mutex round-
    /// trip rather than 16. The ring cap is applied incrementally
    /// inside the loop so a batch larger than `REQUEST_LOG_CAP`
    /// still leaves a coherent (capped) tail.
    ///
    /// The iterator is drained BEFORE the lock is taken: a caller's
    /// iterator builds entries (JMAP's builds each `detail`), and
    /// running it under the lock would put caller code, and any panic
    /// in it, inside the critical section. The sink is written before
    /// the lock too; see [`RequestLog::push`] for what that means for
    /// ordering.
    pub fn extend(&self, entries: impl IntoIterator<Item = RequestEntry>) {
        let entries: Vec<RequestEntry> = entries.into_iter().collect();
        for entry in &entries {
            self.sink_entry(entry);
        }
        let mut g = self.entries.lock().expect("request log mutex poisoned");
        for entry in entries {
            g.append(entry);
        }
    }

    /// Snapshot the current contents for read-out. Holds the mutex
    /// for the duration of the clone so a concurrent `record` /
    /// `extend` blocks briefly (typical: a 100k-entry clone is on
    /// the order of milliseconds; the deque is bounded at
    /// `REQUEST_LOG_CAP`). The lock is never released mid-clone, so a
    /// push cannot slip in and evict rows the snapshot just returned.
    pub fn snapshot(&self) -> Vec<RequestEntry> {
        self.snapshot_counted().0
    }

    /// [`Self::snapshot`] plus the number of rows the ring evicted
    /// (past `REQUEST_LOG_CAP`) since the last [`Self::clear`], both
    /// read under one lock acquisition so a concurrent append cannot
    /// make the count describe different rows than the snapshot holds.
    /// A whole-run "this call never happened" assertion is only sound
    /// when the count is zero.
    pub fn snapshot_counted(&self) -> (Vec<RequestEntry>, u64) {
        let g = self.entries.lock().expect("request log mutex poisoned");
        (g.rows.iter().cloned().collect(), g.evicted)
    }

    /// Empty the ring and reset its eviction count together.
    pub fn clear(&self) {
        let mut g = self.entries.lock().expect("request log mutex poisoned");
        g.rows.clear();
        g.evicted = 0;
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .expect("request log mutex poisoned")
            .rows
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Wrap an HTTP listener's router so every response status is
/// mirrored to the log's file sink as a `"kind": "response"` line
/// (see [`FileSink`]). Outermost layer, so it sees every request -
/// including bearer-denied ones and fallback / catchall 404s, which
/// the per-protocol logging middleware may never record. A no-op
/// pass-through when the log has no sink.
pub fn with_response_sink(
    router: axum::Router,
    log: RequestLog,
    protocol: &'static str,
) -> axum::Router {
    if log.sink.is_none() {
        return router;
    }
    router.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let log = log.clone();
            async move {
                let method = req.method().to_string();
                let path = req.uri().path().to_string();
                let query = req.uri().query().map(str::to_string);
                let conn = req
                    .extensions()
                    .get::<axum::extract::ConnectInfo<crate::connection_id::ConnInfo>>()
                    .map(|c| c.id);
                let resp = next.run(req).await;
                log.sink_response(
                    protocol,
                    &method,
                    &path,
                    query.as_deref(),
                    resp.status().as_u16(),
                    conn,
                );
                resp
            }
        },
    ))
}

/// Inline mutation-body cap for request-log entries. Bodies whose
/// serialized form exceeds this serialize to
/// `{"truncated": true, "size": N}` instead of the full Value.
/// Tests that assert on body content stay well under this;
/// fixtures with large bodies (calendar invites with embedded
/// VTIMEZONE, etc.) don't blow up the steady-state heap of the
/// 100k-cap log between `DELETE /test/requests` calls.
pub const REQUEST_LOG_BODY_MAX_BYTES: usize = 4096;

/// Wrap `body` in `{"body": ...}` shape suitable for the
/// `RequestEntry::detail` field, truncating when the serialized
/// form exceeds [`REQUEST_LOG_BODY_MAX_BYTES`].
pub fn body_detail(body: &Value) -> Value {
    let serialized = body.to_string();
    if serialized.len() > REQUEST_LOG_BODY_MAX_BYTES {
        return serde_json::json!({
            "body": {
                "truncated": true,
                "size": serialized.len(),
            }
        });
    }
    serde_json::json!({ "body": body })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> RequestEntry {
        RequestEntry {
            protocol: "test",
            command: "X".into(),
            received_at: Timestamp::UNIX_EPOCH,
            detail: Value::Null,
            connection_id: None,
        }
    }

    /// Evictions are counted on both append paths, read with the rows
    /// they describe, and reset by `clear`.
    #[test]
    fn eviction_count_tracks_push_and_extend_and_resets_on_clear() {
        let log = RequestLog::new();
        log.extend((0..REQUEST_LOG_CAP + 2).map(|_| entry()));
        log.push(entry());
        let (rows, evicted) = log.snapshot_counted();
        assert_eq!(rows.len(), REQUEST_LOG_CAP);
        assert_eq!(evicted, 3);
        log.clear();
        assert_eq!(log.snapshot_counted().1, 0);
        log.push(entry());
        let (rows, evicted) = log.snapshot_counted();
        assert_eq!((rows.len(), evicted), (1, 0));
    }
}
