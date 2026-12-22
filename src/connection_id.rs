//! Per-accepted-TCP-connection ids for the cross-protocol request log.
//!
//! Process-wide monotonic `u64` allocated once per accepted socket
//! (IMAP / SMTP `serve_connection`, and per HTTP connection in `listener`).
//! Stamped into every `RequestEntry`
//! recorded on that connection so harness scripts can group entries
//! by session without sæhrimnir locking in an aggregation schema.
//!
//! Counter starts at 1; 0 is never issued. Resets on process
//! restart only - same lifecycle as `RequestEntry::received_at`,
//! which is also wall-clock and not byte-stable across runs.
//! `?stable=true` on `/test/requests` normalizes raw ids to dense
//! first-seen indices (see `test_admin::list_requests`).

use std::sync::atomic::{AtomicU64, Ordering};

static GEN: AtomicU64 = AtomicU64::new(1);

/// Allocate the next connection id. Cheap (one atomic add); safe to
/// call from any thread / task.
pub fn next() -> u64 {
    GEN.fetch_add(1, Ordering::Relaxed)
}

/// Connection metadata for HTTP request and response logs. Absent in
/// direct calls unless the caller supplies it.
#[derive(Clone, Debug)]
pub struct ConnInfo {
    pub peer: std::net::SocketAddr,
    pub id: u64,
}

/// Optional id extracted by HTTP handlers.
#[derive(Clone, Copy, Debug, Default)]
pub struct OptConnId(pub Option<u64>);
