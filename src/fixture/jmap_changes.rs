//! JMAP `/changes` paging (RFC 8620 section 5.2 `maxChanges`).
//!
//! Every JMAP `/changes` method resolves through [`Fixture::jmap_changes`],
//! which walks the requesting account's change log. State is per account
//! (RFC 8620 section 5.1), so the log already holds only that account's ids and
//! no post-walk account filter is needed. An unknown or evicted
//! `sinceState` is [`ChangesRefusal::UnknownState`] (reported as
//! `cannotCalculateChanges`); an account never mutated knows only the
//! seed. Each type reads the record placements the log derived at
//! `record_transition` time, never the producer id lists: Email and
//! Thread read `email_jmap` (JMAP visibility, so a reissued email that
//! changes account or thread is the old one leaving and a new one
//! arriving), CalendarEvent reads `listed_events` (event and calendar
//! presence at both ends, so an event is visible while its calendar is
//! listed), and Calendar, Mailbox and ContactCard read `presence`. An id
//! is classified by its placement at the window's two ends (both =
//! updated, end only = created, start only = destroyed, neither =
//! omitted: the RFC 8620 §5.2 net result), which is what makes a
//! reissued id correct. A cross-container move is an update account-wide.
//! A `maxChanges` cap
//! can cut the window at an intermediate
//! state: the end of one retained transition, whose `to_state` is a
//! `sinceState` the next call resumes from.
//!
//! A boundary is a valid cut when both hold:
//!
//! - the page's net delta (created + updated + destroyed) fits the cap;
//! - no id the page reports destroyed is present at ANY later boundary of
//!   the window. RFC 8620 section 5.2 forbids reporting a record created
//!   after a response that deemed it destroyed (or updated), and a
//!   reissued id (a change script destroying `ev-1` and creating a new
//!   `ev-1`) would otherwise come back as destroyed on one page and
//!   created on a later one. Checking only the net delta of the remaining
//!   window is not enough: a later page can expose a transient
//!   reappearance that the remainder nets away. Every page is chosen by
//!   the same rule from its own start, so no catch-up sequence served
//!   from one log breaks the ordering. (updated-then-created and
//!   destroyed-then-updated both reduce to this case: "updated" means
//!   present at the cut.)
//!
//! The LONGEST valid prefix is served (net counts are not monotonic in
//! the prefix length: create-then-destroy nets to nothing). When no
//! boundary is valid the answer is `cannotCalculateChanges`, which section
//! 5.2 requires when no intermediate state can be calculated.
//!
//! Safety is judged against the log as it stands when the page is served.
//! A reissue landing between two pages can still read as destroyed then
//! created; the same happens today with no paging at all (destroyed on
//! one poll, reissued, created on the next), so paging adds no new case.

use std::collections::{BTreeSet, HashMap};

use super::{DeltaSet, Fixture, RecordKind, Transition};

/// Which JMAP type a `/changes` call reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JmapChangesKind {
    Email,
    Thread,
    Mailbox,
    Calendar,
    CalendarEvent,
    ContactCard,
    Identity,
}

/// One `/changes` response's worth of delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesPage {
    pub delta: DeltaSet,
    /// `newState`: the current state, or the intermediate state the page
    /// was cut at.
    pub new_state: String,
    /// `hasMoreChanges`: the page stops short of the current state.
    pub has_more: bool,
    /// `Mailbox/changes` only (RFC 8621 section 2.2): every update on THIS
    /// page is a count move no producer made. `false` on an empty
    /// `updated`, and for every other kind.
    pub counts_only: bool,
}

/// Why `/changes` cannot answer: both are `cannotCalculateChanges`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangesRefusal {
    /// `sinceState` is unknown or evicted from the bounded log.
    UnknownState,
    /// No intermediate state both fits `maxChanges` and keeps the RFC 8620
    /// section 5.2 ordering.
    NoValidCut,
}

/// One id's touches inside the window: `(transition index, before, after)`.
type Touches = Vec<(usize, bool, bool)>;

/// The window-relative view one `/changes` walk classifies over. Boundary
/// `b` (0..=n) is the state before window transition `b`; boundary `n` is
/// the current state.
trait Walk {
    /// Ids (or thread ids) touched by transitions `a..b`, in first-touch
    /// order.
    fn touched(&self, a: usize, b: usize) -> Vec<String>;
    /// Whether `id` exists (is visible) at boundary `b`. Only asked about
    /// ids the window touched.
    fn present(&self, id: &str, b: usize) -> bool;
    /// For an id present at both `a` and `b`: whether that is a reportable
    /// update.
    fn updated(&self, _id: &str, _a: usize, _b: usize) -> bool {
        true
    }

    fn delta(&self, a: usize, b: usize) -> DeltaSet {
        let mut out = DeltaSet::default();
        for id in self.touched(a, b) {
            match (self.present(&id, a), self.present(&id, b)) {
                (true, true) if self.updated(&id, a, b) => out.updated.push(id),
                (false, true) => out.created.push(id),
                (true, false) => out.destroyed.push(id),
                _ => {}
            }
        }
        out
    }
}

/// Every kind whose ids carry their own per-transition before / after:
/// stored record placement, event and email visibility, and identities.
struct Lifecycle {
    order: Vec<String>,
    touches: HashMap<String, Touches>,
}

impl Lifecycle {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            touches: HashMap::new(),
        }
    }

    /// Record one touch. Several records of one id in one transition fold
    /// into one: present before if any says so, present after if any does.
    fn touch(&mut self, id: &str, idx: usize, before: bool, after: bool) {
        let list = self.touches.entry(id.to_string()).or_insert_with(|| {
            self.order.push(id.to_string());
            Vec::new()
        });
        match list.last_mut() {
            Some(last) if last.0 == idx => {
                last.1 |= before;
                last.2 |= after;
            }
            _ => list.push((idx, before, after)),
        }
    }
}

impl Walk for Lifecycle {
    fn touched(&self, a: usize, b: usize) -> Vec<String> {
        self.order
            .iter()
            .filter(|id| {
                self.touches[id.as_str()]
                    .iter()
                    .any(|(i, _, _)| (a..b).contains(i))
            })
            .cloned()
            .collect()
    }

    fn present(&self, id: &str, b: usize) -> bool {
        let Some(list) = self.touches.get(id) else {
            return false;
        };
        match list.iter().find(|(i, _, _)| *i >= b) {
            Some((_, before, _)) => *before,
            None => list.last().is_some_and(|(_, _, after)| *after),
        }
    }
}

/// `Thread/changes`: a thread exists while it has a visible member, and is
/// updated only when its visible membership moved (a Thread is only its
/// `emailIds`).
struct Threads {
    /// Threads touched, in first-touch order, with the transitions that
    /// touched each.
    order: Vec<String>,
    thread_touches: HashMap<String, BTreeSet<usize>>,
    /// Per email: its records in the window as `(idx, thread, before, after)`.
    email_touches: HashMap<String, Vec<(usize, String, bool, bool)>>,
    /// Per thread: every email that can be a member at some boundary - the
    /// current visible members plus every email recorded under it.
    candidates: HashMap<String, BTreeSet<String>>,
    /// Current visible `(email, thread)` pairs.
    current: BTreeSet<(String, String)>,
}

impl Threads {
    /// Whether `email` is a visible member of `thread` at boundary `b`. An
    /// email with records at or after `b` is what its first such
    /// transition says it was before; with none, it is what it is now. A
    /// thread departure always records an `(email, old thread)` entry, so
    /// an email whose first later transition names no record under
    /// `thread` was not in it.
    fn member(&self, email: &str, thread: &str, b: usize) -> bool {
        let later = self
            .email_touches
            .get(email)
            .and_then(|recs| recs.iter().find(|r| r.0 >= b).map(|r| (r.0, recs)));
        match later {
            Some((idx, recs)) => recs.iter().any(|r| r.0 == idx && r.1 == thread && r.2),
            None => self
                .current
                .contains(&(email.to_string(), thread.to_string())),
        }
    }
}

impl Walk for Threads {
    fn touched(&self, a: usize, b: usize) -> Vec<String> {
        self.order
            .iter()
            .filter(|t| self.thread_touches[t.as_str()].range(a..b).next().is_some())
            .cloned()
            .collect()
    }

    fn present(&self, thread: &str, b: usize) -> bool {
        self.candidates
            .get(thread)
            .is_some_and(|c| c.iter().any(|e| self.member(e, thread, b)))
    }

    fn updated(&self, thread: &str, a: usize, b: usize) -> bool {
        self.candidates.get(thread).is_some_and(|c| {
            c.iter()
                .any(|e| self.member(e, thread, a) != self.member(e, thread, b))
        })
    }
}

fn delta_len(d: &DeltaSet) -> usize {
    d.created.len() + d.updated.len() + d.destroyed.len()
}

impl Fixture {
    /// The JMAP `/changes` page for `kind` on `account_id` since `since`,
    /// capped at `max_changes` when supplied. See the module
    /// docs for the cut rule.
    pub fn jmap_changes(
        &self,
        kind: JmapChangesKind,
        since: &str,
        account_id: &str,
        max_changes: Option<usize>,
    ) -> Result<ChangesPage, ChangesRefusal> {
        let Some(log) = self.account_logs.get(account_id) else {
            // An account never mutated knows only the seed.
            return if since == self.state_seed {
                Ok(ChangesPage {
                    delta: DeltaSet::default(),
                    new_state: self.state_seed.clone(),
                    has_more: false,
                    counts_only: false,
                })
            } else {
                Err(ChangesRefusal::UnknownState)
            };
        };
        let start = log
            .window_start(since)
            .ok_or(ChangesRefusal::UnknownState)?;
        let window: Vec<&Transition> = log.transitions.iter().skip(start).collect();
        let n = window.len();
        let walk: Box<dyn Walk> = match kind {
            JmapChangesKind::Email => Box::new(email_walk(&window)),
            JmapChangesKind::Thread => Box::new(self.thread_walk(&window, account_id)),
            JmapChangesKind::Mailbox => Box::new(record_walk(&window, RecordKind::Mailbox)),
            JmapChangesKind::Calendar => Box::new(record_walk(&window, RecordKind::Calendar)),
            JmapChangesKind::CalendarEvent => {
                Box::new(presence_walk(&window, |t| t.listed_events.iter()))
            }
            JmapChangesKind::ContactCard => Box::new(record_walk(&window, RecordKind::Contact)),
            JmapChangesKind::Identity => Box::new(identity_walk(&window)),
        };
        let (delta, cut) = choose_cut(walk.as_ref(), 0, n, max_changes)?;
        let new_state = if cut == n {
            log.state.clone()
        } else {
            window[cut - 1].to_state.clone()
        };
        let counts_only = kind == JmapChangesKind::Mailbox && {
            // A producer-touched mailbox (in any list: a destroyed and
            // re-created one is an update whose every property may
            // differ) is a full update; only a mailbox no producer
            // touched on this page moved by its counts alone.
            let produced: BTreeSet<&str> = window[..cut]
                .iter()
                .flat_map(|t| {
                    [&t.mailbox_created, &t.mailbox_updated, &t.mailbox_destroyed]
                        .into_iter()
                        .flatten()
                })
                .map(String::as_str)
                .collect();
            !delta.updated.is_empty()
                && delta
                    .updated
                    .iter()
                    .all(|id| !produced.contains(id.as_str()))
        };
        Ok(ChangesPage {
            delta,
            new_state,
            has_more: cut < n,
            counts_only,
        })
    }

    fn thread_walk(&self, window: &[&Transition], account_id: &str) -> Threads {
        let mut w = Threads {
            order: Vec::new(),
            thread_touches: HashMap::new(),
            email_touches: HashMap::new(),
            candidates: HashMap::new(),
            current: BTreeSet::new(),
        };
        for e in self.jmap_emails_for(account_id) {
            w.current.insert((e.id.clone(), e.thread_id.clone()));
            w.candidates
                .entry(e.thread_id.clone())
                .or_default()
                .insert(e.id.clone());
        }
        for (idx, t) in window.iter().enumerate() {
            for v in &t.email_jmap {
                if !w.thread_touches.contains_key(&v.thread_id) {
                    w.order.push(v.thread_id.clone());
                }
                w.thread_touches
                    .entry(v.thread_id.clone())
                    .or_default()
                    .insert(idx);
                w.email_touches.entry(v.id.clone()).or_default().push((
                    idx,
                    v.thread_id.clone(),
                    v.before,
                    v.after,
                ));
                w.candidates
                    .entry(v.thread_id.clone())
                    .or_default()
                    .insert(v.id.clone());
            }
        }
        w
    }
}

/// Stored presence for one record kind across the account. A record
/// that moves between containers is an update here.
fn record_walk(window: &[&Transition], kind: RecordKind) -> Lifecycle {
    presence_walk(window, |t| {
        t.presence.iter().filter(move |p| p.kind == kind)
    })
}

fn presence_walk<'a, I: Iterator<Item = &'a super::Presence>>(
    window: &[&'a Transition],
    changes: impl Fn(&'a Transition) -> I,
) -> Lifecycle {
    let mut w = Lifecycle::new();
    for (idx, t) in window.iter().enumerate() {
        for p in changes(t) {
            w.touch(&p.id, idx, p.before.is_some(), p.after.is_some());
        }
    }
    w
}

/// JMAP email visibility (RFC 8621 section 4.1.1: a `\Deleted` message is
/// invisible), so gaining `\Deleted` is a destroy and losing it a create.
fn email_walk(window: &[&Transition]) -> Lifecycle {
    let mut w = Lifecycle::new();
    for (idx, t) in window.iter().enumerate() {
        for v in &t.email_jmap {
            w.touch(&v.id, idx, v.before, v.after);
        }
    }
    w
}

/// Identities are fixed at load: every touch is an update.
fn identity_walk(window: &[&Transition]) -> Lifecycle {
    let mut w = Lifecycle::new();
    for (idx, t) in window.iter().enumerate() {
        for id in &t.identity_updated {
            w.touch(id, idx, true, true);
        }
    }
    w
}

/// The longest valid page `s..cut` of the transitions `s..n` and its
/// delta. Uncapped, all of them; none left is the empty page.
fn choose_cut(
    walk: &dyn Walk,
    s: usize,
    n: usize,
    max: Option<usize>,
) -> Result<(DeltaSet, usize), ChangesRefusal> {
    let Some(max) = max else {
        return Ok((walk.delta(s, n), n));
    };
    if s == n {
        return Ok((DeltaSet::default(), n));
    }
    for cut in (s + 1..=n).rev() {
        let delta = walk.delta(s, cut);
        if delta_len(&delta) > max {
            continue;
        }
        let reappears = delta
            .destroyed
            .iter()
            .any(|id| (cut..=n).any(|b| walk.present(id, b)));
        if !reappears {
            return Ok((delta, cut));
        }
    }
    Err(ChangesRefusal::NoValidCut)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lifecycle from `(transition, id, before, after)` touches.
    fn walk(touches: &[(usize, &str, bool, bool)]) -> Lifecycle {
        let mut w = Lifecycle::new();
        for (idx, id, before, after) in touches {
            w.touch(id, *idx, *before, *after);
        }
        w
    }

    /// Every page a client paging at `max` from boundary 0 is served.
    fn pages(w: &Lifecycle, n: usize, max: usize) -> Result<Vec<DeltaSet>, ChangesRefusal> {
        let mut out = Vec::new();
        let mut s = 0;
        loop {
            let (delta, cut) = choose_cut(w, s, n, Some(max))?;
            out.push(delta);
            if cut == n {
                return Ok(out);
            }
            s = cut;
        }
    }

    /// RFC 8620 section 5.2: no page reports an id created (or updated)
    /// after an earlier page reported it destroyed.
    fn assert_ordered(pages: &[DeltaSet]) {
        let mut gone: Vec<&String> = Vec::new();
        for p in pages {
            for id in p.created.iter().chain(&p.updated) {
                assert!(
                    !gone.contains(&id),
                    "{id} resurfaced after destroy: {pages:?}"
                );
            }
            gone.extend(&p.destroyed);
        }
    }

    #[test]
    fn uncapped_is_the_whole_window() {
        let w = walk(&[(0, "a", false, true), (1, "b", true, false)]);
        let (d, cut) = choose_cut(&w, 0, 2, None).unwrap();
        assert_eq!(cut, 2);
        assert_eq!(d.created, vec!["a"]);
        assert_eq!(d.destroyed, vec!["b"]);
    }

    #[test]
    fn capped_pages_stop_at_transition_boundaries() {
        let w = walk(&[
            (0, "a", false, true),
            (1, "b", true, true),
            (2, "c", true, false),
        ]);
        let p = pages(&w, 3, 1).unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].created, vec!["a"]);
        assert_eq!(p[1].updated, vec!["b"]);
        assert_eq!(p[2].destroyed, vec!["c"]);
    }

    /// Net counts are not monotonic: a first transition over the cap can
    /// still be served when a later boundary nets it away.
    #[test]
    fn longest_prefix_wins_over_an_oversized_first_transition() {
        let w = walk(&[
            (0, "a", false, true),
            (0, "b", false, true),
            (1, "a", true, false),
            (1, "b", true, false),
        ]);
        let (d, cut) = choose_cut(&w, 0, 2, Some(1)).unwrap();
        assert_eq!(cut, 2);
        assert_eq!(d, DeltaSet::default());
    }

    /// The counterexample that rules out checking only the remainder's
    /// net delta: S0 {A, C}; S1 destroys A, updates C; S2 reissues A and
    /// creates B; S3 destroys A and creates D, E. A cut at S1 would
    /// report A destroyed and a later page would report it created.
    #[test]
    fn a_destroy_is_never_cut_before_a_later_reappearance() {
        let w = walk(&[
            (0, "A", true, false),
            (0, "C", true, true),
            (1, "A", false, true),
            (1, "B", false, true),
            (2, "A", true, false),
            (2, "D", false, true),
            (2, "E", false, true),
        ]);
        for max in 1..=6 {
            match pages(&w, 3, max) {
                Ok(p) => assert_ordered(&p),
                Err(e) => assert_eq!(e, ChangesRefusal::NoValidCut),
            }
        }
        // With room for the whole window there is one page and A is gone.
        let p = pages(&w, 3, 6).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].destroyed, vec!["A"]);
    }

    #[test]
    fn no_valid_cut_is_refused() {
        let w = walk(&[(0, "a", false, true), (0, "b", false, true)]);
        assert_eq!(
            choose_cut(&w, 0, 1, Some(1)).unwrap_err(),
            ChangesRefusal::NoValidCut
        );
    }
}
