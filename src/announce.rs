//! Request-ordered change-script triggers: the mock's affordance for
//! the cold-start backfill race.
//!
//! A consumer opening an account does two things at once - it walks a
//! paginated inventory (the backfill) and it consumes a live change
//! feed. The interesting behaviour lives at the seam: an object the
//! feed announces WHILE the walk is in flight may also be served by
//! the walk, and the consumer has to reconcile the two.
//!
//! `POST /test/fixture/step` cannot stage that. It only ever
//! interleaves between whole request/response pairs, and the consumer
//! decides when it asks - so a harness can put a change before or
//! after a backfill, but never DURING one. A fixture's
//! [`crate::fixture::AnnounceTrigger`] closes that gap: it names a
//! change-script step and a request line, and the step is applied (and
//! pushed) in the listener's middleware, before the handler that
//! serves that request runs.
//!
//! The `nth` knob picks which side of an id the change lands on: fire
//! before the page that CONTAINS the id, and both the feed and the
//! page offer it; fire before a LATER page, and the id was already
//! handed out when the feed changed it.
//!
//! ## The limit of this affordance
//!
//! Request granularity is the ceiling. A window that sits between two
//! operations INSIDE a consumer, with no intervening request, is not
//! addressable from here however the trigger is keyed - there is no
//! server interaction in that window to order against. Fixtures built
//! on this surface stage what the server does; the consumer's own
//! scheduling is still its own. Claiming otherwise in a fixture header
//! is worse than not having the fixture, because it makes a race look
//! covered.
//!
//! A hold is released once Gmail builds a history response that includes
//! the announced change. The consumer can receive or apply that response
//! later. A gate requiring application before the next page needs a
//! consumer-side acknowledgement.
//!
//! ANNOUNCE rows precede the held request's row. Barrier outcomes are
//! correlated by id because other requests can log while the hold waits.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::shared::SharedHandles;
use crate::test_admin::{StepResult, advance_change_cursor_locked};

const HOLD_TIMEOUT: Duration = Duration::from_secs(5);

/// The fixture epoch sampled at request-tap entry, before a hold or latency.
#[derive(Clone, Copy)]
pub(crate) struct RequestEpoch(pub u64);

#[derive(Clone, Default)]
pub struct Barriers(Arc<Mutex<BarrierRegistry>>);

#[derive(Default)]
struct BarrierRegistry {
    next_id: u64,
    pending: BTreeMap<u64, PendingHold>,
}

struct PendingHold {
    epoch: u64,
    prefix: String,
    records: BTreeMap<String, u64>,
    deadline: Instant,
    complete: oneshot::Sender<HoldOutcome>,
}

#[derive(Clone, Copy)]
enum HoldOutcome {
    Released,
    Timeout,
    Reset,
}

struct Hold {
    registry: Barriers,
    id: u64,
    step: String,
    deadline: Instant,
    outcome: oneshot::Receiver<HoldOutcome>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.registry
            .0
            .lock()
            .expect("barrier registry poisoned")
            .pending
            .remove(&self.id);
    }
}

impl Barriers {
    fn arm(
        &self,
        epoch: u64,
        prefix: String,
        step: String,
        pushes: &[crate::push::AccountPush],
    ) -> Hold {
        let mut registry = self.0.lock().expect("barrier registry poisoned");
        registry.next_id += 1;
        let id = registry.next_id;
        let (complete, outcome) = oneshot::channel();
        let deadline = Instant::now() + HOLD_TIMEOUT;
        registry.pending.insert(
            id,
            PendingHold {
                epoch,
                prefix,
                records: pushes
                    .iter()
                    .filter(|push| !push.gmail_change_labels.is_empty())
                    .map(|push| (push.account_id.clone(), push.history_id))
                    .collect(),
                deadline,
                complete,
            },
        );
        Hold {
            registry: self.clone(),
            id,
            step,
            deadline,
            outcome,
        }
    }

    /// Called only by the Gmail history handler after building its response.
    pub(crate) fn history_served(
        &self,
        epoch: u64,
        request_line: &str,
        account_id: &str,
        records: &[crate::fixture::GmailHistoryRecord],
    ) {
        let mut registry = self.0.lock().expect("barrier registry poisoned");
        let mut released = Vec::new();
        let now = Instant::now();
        for (&id, hold) in &mut registry.pending {
            if now < hold.deadline
                && hold.epoch == epoch
                && request_line.starts_with(&hold.prefix)
                && hold
                    .records
                    .get(account_id)
                    .is_some_and(|id| records.iter().any(|r| r.id == *id))
            {
                hold.records.remove(account_id);
                if hold.records.is_empty() {
                    released.push(id);
                }
            }
        }
        for id in released {
            if let Some(hold) = registry.pending.remove(&id) {
                let _ = hold.complete.send(HoldOutcome::Released);
            }
        }
    }

    pub(crate) fn reset(&self) {
        let mut registry = self.0.lock().expect("barrier registry poisoned");
        for (_, hold) in std::mem::take(&mut registry.pending) {
            let _ = hold.complete.send(HoldOutcome::Reset);
        }
    }
}

/// Per-trigger match counts, keyed by the trigger's index in
/// `Fixture::announce`. Process-volatile - a trigger's "fire before
/// the 2nd matching request" is a property of this run, not of the
/// fixture image - and cleared by `POST /test/fixture/reset` so a
/// harness can replay the same script in one process.
pub type AnnounceCounters = Arc<Mutex<HashMap<usize, u64>>>;

/// Count and apply triggers under the cursor lock, preserving request
/// order across counting, committing and registering any resulting hold.
/// Only the async hold waits outside the ordered section.
fn fire_for_request(
    shared: &SharedHandles,
    protocol: &'static str,
    request_line: &str,
    epoch: RequestEpoch,
) -> Vec<Hold> {
    let matches: Vec<_> = {
        let fixture = shared.fixture.read().expect("fixture lock poisoned");
        fixture
            .announce
            .iter()
            .enumerate()
            .filter(|(_, t)| request_line.starts_with(&t.before))
            .map(|(index, trigger)| (index, trigger.clone()))
            .collect()
    };
    if matches.is_empty() {
        return Vec::new();
    }

    let mut cursor = shared.change_cursor.lock().expect("cursor lock poisoned");
    if shared
        .fixture
        .read()
        .expect("fixture lock poisoned")
        .reset_epoch
        != epoch.0
    {
        return Vec::new();
    }

    let due: Vec<_> = {
        let mut counts = shared
            .announce_counts
            .lock()
            .expect("announce counter lock poisoned");
        matches
            .into_iter()
            .filter_map(|(index, trigger)| {
                let seen = counts.entry(index).or_default();
                *seen = seen.saturating_add(1);
                (*seen == u64::from(trigger.nth)).then_some(trigger)
            })
            .collect()
    };

    let mut holds = Vec::new();
    for trigger in due {
        let crate::fixture::AnnounceTrigger {
            step,
            nth,
            hold_until,
            ..
        } = trigger;
        let mut hold = None;
        let outcome =
            advance_change_cursor_locked(shared, &mut cursor, Some(&step), |epoch, pushes| {
                if let Some(prefix) = hold_until {
                    hold = Some(
                        shared
                            .announce_barriers
                            .arm(epoch, prefix, step.clone(), pushes),
                    );
                }
            });
        let mut detail = match &outcome {
            Ok(StepResult::Applied(applied)) => json!({
                "announce": true,
                "step": step,
                "nth": nth,
                "applied": true,
                "state": applied.new_state,
            }),
            // Both remaining cases are authoring faults, not runtime
            // conditions: the script ran out, or the cursor is not at
            // the step this trigger names (steps applied out of order,
            // or a step already consumed by an explicit
            // `POST /test/fixture/step`). Recorded loudly rather than
            // swallowed - a trigger that quietly did nothing is the
            // failure mode this whole surface exists to avoid.
            Ok(StepResult::Exhausted { .. }) => json!({
                "announce": true,
                "step": step,
                "nth": nth,
                "applied": false,
                "error": "change script is exhausted; the cursor is past its end",
            }),
            Err((code, payload)) => json!({
                "announce": true,
                "step": step,
                "nth": nth,
                "applied": false,
                "error": payload,
                "status": code.as_u16(),
            }),
        };
        detail["request"] = json!(request_line);
        if let Some(hold) = hold {
            detail["barrier_id"] = json!(hold.id);
            holds.push(hold);
        }
        shared
            .request_log
            .record(protocol, format!("ANNOUNCE {step}"), detail);
    }
    holds
}

pub(crate) async fn tap(
    shared: &SharedHandles,
    protocol: &'static str,
    request_line: &str,
    query: Option<String>,
    conn_id: Option<u64>,
    epoch: RequestEpoch,
) -> bool {
    let holds = fire_for_request(shared, protocol, request_line, epoch);
    let mut detail = json!({ "query": query });
    if !holds.is_empty() {
        detail["barrier_ids"] = json!(holds.iter().map(|h| h.id).collect::<Vec<_>>());
    }
    shared
        .request_log
        .record_with_conn(protocol, request_line, detail, conn_id);
    let mut reset = false;
    for mut hold in holds {
        let outcome = match tokio::time::timeout_at(hold.deadline, &mut hold.outcome).await {
            Ok(Ok(outcome)) => outcome,
            _ => HoldOutcome::Timeout,
        };
        reset |= matches!(outcome, HoldOutcome::Reset);
        let outcome = match outcome {
            HoldOutcome::Released => "released",
            HoldOutcome::Timeout => "timeout",
            HoldOutcome::Reset => "reset",
        };
        shared.request_log.record_with_conn(
            protocol,
            format!("ANNOUNCE BARRIER {}", hold.step),
            json!({"barrier_id": hold.id, "request": request_line, "outcome": outcome}),
            conn_id,
        );
    }
    reset
}
