//! Server-side sync state for Graph `calendarView/delta`: the frozen,
//! window-scoped rounds a delta walk pages out of.
//!
//! A real Graph delta keeps sync state on the server; the mock's change
//! log cannot stand in for it here, because a calendar view is made of
//! OCCURRENCES, and a rule, time or exclusion change moves occurrence ids
//! the log never recorded. So each round is computed from the fixture as
//! it is, against the snapshot the client's token names:
//!
//! - A [`Snapshot`] is what a client holds after a completed round: the
//!   scope (account, calendar, window) and, in row order, each row's id
//!   and the digest of the row as served. Its id is a digest of all of
//!   it, so a token is a pure function of content: two rounds that end
//!   in the same state hand out the same delta link, and a token still
//!   names the same state after `POST /test/fixture/reset` (it is then
//!   diffed against the rewound fixture, which is what a client holding
//!   it needs).
//! - A [`Round`] is one walk's frozen result (every changed row, then a
//!   tombstone per id that left the window) plus its target snapshot.
//!   Every page of a walk is served from it, incremental walks included,
//!   so a write landing mid-walk never shifts a row past an offset; it
//!   is reported by the next round. Next links name the round and a
//!   position and replay the page size fixed when the round was built.
//!   The link carries an unkeyed digest binding the position to the
//!   round, so a mangled or edited link is a 410 rather than skipped
//!   rows. It is no defence against a caller recomputing it, which a
//!   deterministic mock cannot keep secret. Token formats are in the
//!   `calendarView/delta` handler docs in `graph/calendar.rs`.
//! - Retention is per server: a [`DeltaStore`] handle on the `Fixture`,
//!   whose clones share it, so the live image and the post-load
//!   baseline that reset restores hold the same store while two
//!   independently loaded fixtures never do. It is bounded by retained
//!   bytes (least recently used evicted first). A round is admitted
//!   together with its target snapshot, sharing an already indexed one,
//!   and a snapshot is evicted together with the rounds that end in it,
//!   so every retained round's target is retained and each allocation is
//!   charged once. A refused admission evicts nothing. The
//!   budget bounds what is RETAINED: a round is built before it is
//!   judged, so it does not bound the peak of building one. An unknown
//!   or evicted token is the caller's 410.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

/// Retained bytes across every snapshot and round of one server.
const BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// The window and collection a snapshot or round belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub account_id: String,
    pub calendar_id: String,
    pub start: jiff::Timestamp,
    pub end: jiff::Timestamp,
}

/// A completed round's state: each row's id and digest, in row order.
#[derive(Debug)]
pub struct Snapshot {
    pub scope: Scope,
    pub rows: Vec<(String, String)>,
}

impl Snapshot {
    /// The snapshot of `rows` (id, served value) in `scope`.
    pub fn of(scope: Scope, rows: &[(String, Value)]) -> Self {
        let rows = rows
            .iter()
            .map(|(id, v)| (id.clone(), digest(&[v.to_string().as_bytes()])))
            .collect();
        Self { scope, rows }
    }

    /// The content id a delta token carries.
    pub fn id(&self) -> String {
        let mut parts: Vec<Vec<u8>> = vec![
            b"snapshot".to_vec(),
            self.scope.account_id.as_bytes().to_vec(),
            self.scope.calendar_id.as_bytes().to_vec(),
            self.scope.start.to_string().into_bytes(),
            self.scope.end.to_string().into_bytes(),
        ];
        for (id, d) in &self.rows {
            parts.push(id.as_bytes().to_vec());
            parts.push(d.as_bytes().to_vec());
        }
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        digest(&refs)
    }

    fn bytes(&self) -> usize {
        self.rows
            .iter()
            .map(|(id, d)| id.len() + d.len() + 48)
            .sum::<usize>()
            + self.scope.account_id.len()
            + self.scope.calendar_id.len()
            + 128
    }
}

/// One walk's frozen result.
#[derive(Debug)]
pub struct Round {
    pub target: Arc<Snapshot>,
    /// `target.id()`, kept so eviction can find a snapshot's rounds.
    pub target_id: String,
    pub rows: Vec<Value>,
    pub page_size: usize,
}

impl Round {
    /// The content id a next link carries: the base it was diffed from
    /// (`None` for an initial walk), its target, and its page size.
    pub fn id(base: Option<&str>, target: &str, page_size: usize) -> String {
        let size = page_size.to_string();
        digest(&[
            b"round",
            base.map_or(b"initial".as_slice(), |b| b.as_bytes()),
            target.as_bytes(),
            size.as_bytes(),
        ])
    }

    /// The tag a next link carries beside its position, binding the
    /// position to the round, so a link whose position was edited is
    /// refused rather than skipping rows on the way to the delta link. It
    /// guards against a consumer that miscomputes or mangles a link, not
    /// one that recomputes the digest: a keyed tag would need a secret,
    /// and a per-process secret would make links differ between runs of
    /// one fixture, which determinism forbids.
    pub fn page_tag(round_id: &str, position: usize) -> String {
        let pos = position.to_string();
        digest(&[b"page", round_id.as_bytes(), pos.as_bytes()])[..16].to_string()
    }

    /// The round's own rows (its target is charged as a snapshot).
    fn bytes(&self) -> usize {
        self.rows
            .iter()
            .map(|v| v.to_string().len() + 48)
            .sum::<usize>()
            + 128
    }
}

/// The round would not fit the retention budget even alone.
#[derive(Debug)]
pub struct TooLarge;

/// A server's delta state; see the module docs. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct DeltaStore(Arc<Mutex<Inner>>);

/// Equality is over fixture DATA: the retained sync state of a server
/// is not part of what two fixtures are compared on.
impl PartialEq for DeltaStore {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for DeltaStore {}

/// Retention invariant: every retained round's target snapshot is
/// retained too (a round shares the indexed allocation, and evicting a
/// snapshot evicts the rounds that end in it), so each allocation is
/// charged exactly once, by its index entry.
#[derive(Debug, Default)]
struct Inner {
    tick: u64,
    bytes: usize,
    snapshots: HashMap<String, Entry<Snapshot>>,
    rounds: HashMap<String, Entry<Round>>,
}

#[derive(Debug)]
struct Entry<T> {
    value: Arc<T>,
    used: u64,
    bytes: usize,
}

impl DeltaStore {
    /// The store, past a poisoned lock: every update leaves it
    /// consistent, so a panic elsewhere cannot have torn it.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The snapshot a delta token names, if still retained.
    pub fn snapshot(&self, id: &str) -> Option<Arc<Snapshot>> {
        let mut inner = self.lock();
        let tick = inner.next_tick();
        let e = inner.snapshots.get_mut(id)?;
        e.used = tick;
        Some(Arc::clone(&e.value))
    }

    /// The round a next link names, if still retained (its target is
    /// refreshed with it, so it is never the older of the two).
    pub fn round(&self, id: &str) -> Option<Arc<Round>> {
        let mut inner = self.lock();
        let tick = inner.next_tick();
        let e = inner.rounds.get_mut(id)?;
        e.used = tick;
        let round = Arc::clone(&e.value);
        if let Some(s) = inner.snapshots.get_mut(&round.target_id) {
            s.used = tick;
        }
        Some(round)
    }

    /// Retain `round` under `id` together with its target snapshot (an
    /// already indexed target is shared, not copied); a round already
    /// retained is reused and refreshed. Refused, evicting nothing, when
    /// it can never fit.
    pub fn admit_round(&self, id: &str, mut round: Round) -> Result<Arc<Round>, TooLarge> {
        let mut inner = self.lock();
        let tick = inner.next_tick();
        if let Some(e) = inner.rounds.get_mut(id) {
            e.used = tick;
            let round = Arc::clone(&e.value);
            if let Some(s) = inner.snapshots.get_mut(&round.target_id) {
                s.used = tick;
            }
            return Ok(round);
        }
        let indexed = inner.snapshots.get_mut(&round.target_id).map(|s| {
            s.used = tick;
            Arc::clone(&s.value)
        });
        let snap_bytes = match &indexed {
            Some(s) => {
                round.target = Arc::clone(s);
                0
            }
            None => round.target.bytes(),
        };
        let bytes = round.bytes();
        let keep = indexed.is_some().then(|| round.target_id.clone());
        inner.make_room(bytes.saturating_add(snap_bytes), keep.as_deref())?;
        let value = Arc::new(round);
        if snap_bytes > 0 {
            inner.bytes += snap_bytes;
            inner.snapshots.insert(
                value.target_id.clone(),
                Entry {
                    value: Arc::clone(&value.target),
                    used: tick,
                    bytes: snap_bytes,
                },
            );
        }
        inner.bytes += bytes;
        inner.rounds.insert(
            id.to_string(),
            Entry {
                value: Arc::clone(&value),
                used: tick,
                bytes,
            },
        );
        Ok(value)
    }

    /// The last page of `round`: make sure the target its delta link names
    /// is retained (re-admitting it if a concurrent admission evicted it
    /// since the page was read) and return its id.
    pub fn publish(&self, round: &Arc<Round>) -> Result<String, TooLarge> {
        let mut inner = self.lock();
        let tick = inner.next_tick();
        if let Some(e) = inner.snapshots.get_mut(&round.target_id) {
            e.used = tick;
            return Ok(round.target_id.clone());
        }
        let bytes = round.target.bytes();
        inner.make_room(bytes, None)?;
        inner.bytes += bytes;
        inner.snapshots.insert(
            round.target_id.clone(),
            Entry {
                value: Arc::clone(&round.target),
                used: tick,
                bytes,
            },
        );
        Ok(round.target_id.clone())
    }
}

impl Inner {
    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Evict least recently used snapshots (each with the rounds that end
    /// in it) and rounds until `bytes` more fit, never the snapshot
    /// `keep` (the rounds ending in it may go); refuse, evicting nothing,
    /// when they never could.
    fn make_room(&mut self, bytes: usize, keep: Option<&str>) -> Result<(), TooLarge> {
        let kept = keep.map_or(0, |k| self.snapshots.get(k).map_or(0, |e| e.bytes));
        if bytes.saturating_add(kept) > BUDGET_BYTES {
            return Err(TooLarge);
        }
        while self.bytes + bytes > BUDGET_BYTES {
            let oldest_round = self.rounds.iter().map(|(k, e)| (e.used, k.clone())).min();
            let oldest_snap = self
                .snapshots
                .iter()
                .filter(|(k, _)| keep != Some(k.as_str()))
                .map(|(k, e)| (e.used, k.clone()))
                .min();
            match (oldest_round, oldest_snap) {
                (Some(r), Some(s)) if r.0 <= s.0 => self.evict_round(&r.1),
                (_, Some(s)) => self.evict_snapshot(&s.1),
                (Some(r), None) => self.evict_round(&r.1),
                (None, None) => return Err(TooLarge),
            }
        }
        Ok(())
    }

    fn evict_round(&mut self, id: &str) {
        if let Some(e) = self.rounds.remove(id) {
            self.bytes -= e.bytes;
        }
    }

    /// A snapshot leaves with every round that ends in it, keeping the
    /// retention invariant.
    fn evict_snapshot(&mut self, id: &str) {
        if let Some(e) = self.snapshots.remove(id) {
            self.bytes -= e.bytes;
        }
        let ending: Vec<String> = self
            .rounds
            .iter()
            .filter(|(_, e)| e.value.target_id == id)
            .map(|(k, _)| k.clone())
            .collect();
        for k in ending {
            self.evict_round(&k);
        }
    }
}

/// Lowercase-hex SHA-256 over length-prefixed parts (so no two part
/// lists collide by concatenation).
fn digest(parts: &[&[u8]]) -> String {
    use graviola::hashing::{Hash as _, HashContext as _, Sha256};
    let mut ctx = Sha256::new();
    for p in parts {
        ctx.update(&(p.len() as u64).to_be_bytes());
        ctx.update(p);
    }
    let mut out = String::with_capacity(64);
    for byte in ctx.finish().as_ref() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}
