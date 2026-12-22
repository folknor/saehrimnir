//! Per-protocol latency knob.
//!
//! Each delay adds the global and tag-specific settings. IMAP and SMTP
//! delay commands. Graph, Gmail, Google Calendar, People and DAV delay
//! HTTP dispatch. JMAP delays API envelopes and uploads. Linked files
//! use the download tag. Session discovery, EWS, OAuth and admin calls
//! have no general delay.
//!
//! Mutated by `POST /test/latency` and read by
//! `GET /test/latency`. Reset by `POST /test/fixture/reset`. Lives
//! on `crate::shared::SharedHandles` so every protocol's `AppState`
//! sees the same view.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Milliseconds per tag, initially empty. JMAP blob downloads, Gmail
/// and Graph attachment fetches and IMAP UID FETCH attachment parts
/// use a separate delay of `global + attachment + attachment:<blob_id>`.
/// This counts global twice when a dispatch delay also applies.
#[derive(Debug, Clone, Default)]
pub struct LatencyKnob(Arc<Mutex<BTreeMap<String, u64>>>);

impl LatencyKnob {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compute the effective delay for `protocol` and sleep that
    /// long under tokio. The lock is held only long enough to read
    /// the two relevant entries; the actual sleep is unlocked.
    ///
    /// Stays `async` on the zero-delay path on purpose: the future
    /// completes on its first poll and builds no timer, so a sync
    /// fast path would save nothing measurable while splitting every
    /// call site into a lookup plus a conditional sleep.
    pub async fn sleep_for(&self, protocol: &str) {
        let ms = self.lookup(protocol);
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }

    /// The effective delay for `protocol`: `global` plus the
    /// per-protocol value, in milliseconds.
    fn lookup(&self, protocol: &str) -> u64 {
        let g = self.0.lock().expect("latency knob mutex poisoned");
        let global = g.get("global").copied().unwrap_or(0);
        let specific = g.get(protocol).copied().unwrap_or(0);
        global.saturating_add(specific)
    }

    /// Compute the effective delay for serving a specific attachment
    /// and sleep that long. The sleep is `global + attachment +
    /// attachment:<blob_id>`, so a script can leave the base
    /// `attachment` knob at 0 and stage one slow blob via
    /// `attachment:<blob_id>` without slowing the others.
    pub async fn sleep_for_attachment(&self, blob_id: &str) {
        let ms = {
            let g = self.0.lock().expect("latency knob mutex poisoned");
            let global = g.get("global").copied().unwrap_or(0);
            let base = g.get("attachment").copied().unwrap_or(0);
            let per = g
                .get(&format!("attachment:{blob_id}"))
                .copied()
                .unwrap_or(0);
            global.saturating_add(base).saturating_add(per)
        };
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }

    /// Set a per-key value. Pass `protocol = "global"` for the
    /// global knob.
    pub fn set(&self, protocol: &str, ms: u64) {
        let mut settings = self.0.lock().expect("latency knob mutex poisoned");
        Self::assign(&mut settings, protocol, ms);
    }

    fn assign(settings: &mut BTreeMap<String, u64>, key: &str, ms: u64) {
        if ms == 0 {
            settings.remove(key);
        } else {
            settings.insert(key.to_owned(), ms);
        }
    }

    /// Apply a validated patch and capture its result under one lock.
    pub(crate) fn update(&self, changes: &[(&str, u64)]) -> BTreeMap<String, u64> {
        let mut settings = self.0.lock().expect("latency knob mutex poisoned");
        for &(key, ms) in changes {
            Self::assign(&mut settings, key, ms);
        }
        settings.clone()
    }

    /// Sorted for byte-stable serialisation.
    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.0.lock().expect("latency knob mutex poisoned").clone()
    }

    /// Drop every entry. Called by `POST /test/fixture/reset` so a
    /// harness gets a clean slate without restarting the binary.
    pub fn clear(&self) {
        self.0.lock().expect("latency knob mutex poisoned").clear();
    }
}
