//! Occurrence expansion: the one recurrence engine every calendar read
//! surface uses. Google `singleEvents=true` and Graph `calendarView`
//! build instance rows from it; JMAP `CalendarEvent/query` and the
//! CalDAV `time-range` REPORT use it as their match.
//!
//! The rules it implements (each settled deliberately; change them only
//! with the reasoning beside them):
//!
//! - Generation runs in the series' ANCHOR civil frame: the wall clock of
//!   `Event::time_zone` for a zoned timed series, UTC digits for a UTC
//!   one, and the date labels for an all-day one. One FREQ period at a
//!   time (a calendar year for YEARLY, a month, a week starting on WKST,
//!   a day), the period's days are filtered by BYMONTH, BYWEEKNO,
//!   BYYEARDAY, BYMONTHDAY and BYDAY with the RFC 5545 defaults taken
//!   from DTSTART (dateutil semantics: filtering the whole period's days
//!   IS the RFC expansion), times of day come from BYHOUR / BYMINUTE /
//!   BYSECOND (default DTSTART's), and BYSETPOS selects over the WHOLE
//!   period before anything earlier than DTSTART is dropped. A YEARLY
//!   BYWEEKNO selects the days of that calendar year lying in the named
//!   weeks of whichever week-year they belong to, so every candidate of a
//!   period lies inside the period. BYSECOND=60 reads as 59 (RFC 5545
//!   3.3.5, for an implementation without leap seconds).
//! - Invalid dates (February 30, BYMONTHDAY=31 in April) are never
//!   generated and so never count. A generated wall clock in a DST gap
//!   resolves by RFC 5545 3.3.5 (the offset before the gap, jiff
//!   `compatible`, the same rule as every wire write); a fold reading
//!   takes its first side.
//! - Gap resolution can move a later civil reading before an earlier one
//!   (Oslo 2026-03-29: 02:30 resolves to 03:30, after 03:00), so resolved
//!   instants pass through an ordered buffer and leave it only once no
//!   unexamined period can produce an earlier one: every instant for a
//!   civil reading `c` lies within 26 hours of `c` read as UTC.
//! - Two civil readings resolving to one instant are ONE occurrence (the
//!   recurrence set is a set of starts) and count once for COUNT. An
//!   all-day series is keyed by date and never collapses.
//! - DTSTART is always the first occurrence and counts toward COUNT, at
//!   its stored instant (a later-fold DTSTART keeps its side); a civil
//!   candidate equal to the anchor IS that occurrence, and a resolved
//!   instant before DTSTART is not part of the set. An unsynchronized
//!   DTSTART (one the rule would not generate) is still the first
//!   occurrence: RFC 5545 leaves that set undefined, this is the mock's
//!   policy for raw iCalendar and fixtures (Graph writes refuse it).
//! - UNTIL admits by the exact [`super::Until::last_instant`] for a timed
//!   series and by date label for an all-day one; COUNT is applied to
//!   the distinct instants in order; EXDATE is applied after both, flags
//!   the occurrence it names exactly (`excluded`) and never replenishes
//!   COUNT. Writes keep a recurring series on whole seconds, so EXDATE
//!   and instance ids compare exactly.
//! - An occurrence ends after the EXACT stored span (end - start), the
//!   RFC 5545 DTEND rule, unless the end was written as a DURATION: then
//!   its nominal days are added to THAT occurrence's civil key in the
//!   anchor zone and the exact part after ([`super::Nominal::end_from`],
//!   RFC 5545 3.8.5.3 / RFC 8984 1.4.6). An all-day one ends after its
//!   day count. Seeking bounds an occurrence's length by
//!   [`super::Nominal::max_span`].
//! - DTSTART's civil key is the clock it was WRITTEN at
//!   ([`crate::fixture::Event::written_start`]): a wire write in a gap
//!   stores the resolved instant, and later occurrences repeat the
//!   written clock, not the resolved one.
//! - The search is finite: with no COUNT it seeks straight to the period
//!   near the caller's window; a rule with no civil candidate in a whole
//!   Gregorian cycle (400 years, `C / gcd(C, INTERVAL)` periods) has
//!   none ever; and generation stops at the end of the supported date
//!   domain.
//! - A rule this engine does not model (no FREQ, a sub-daily FREQ, or
//!   any part [`super::ParsedRule::unmodelled`] lists) expands to its
//!   DTSTART alone. Every write path refuses such a rule
//!   ([`super::check_written_rule`]); only an authored fixture can hold
//!   one.
//! - Edited occurrences ([`super::EventOverride`]): the generator yields
//!   SLOTS (the generated starts, the identity an instance id carries);
//!   [`Series::occurrences`] then replaces each overridden slot by its
//!   effective occurrence. Overridden slots are suppressed from the base
//!   walk and the effective occurrences are found from the override map
//!   itself, independently of where the base walk seeks, then merged in
//!   by effective start (ties by slot). So a range read that walks
//!   `occurrences` sees a moved occurrence at its new time and never at
//!   its slot. An excluded slot ignores any override it holds.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::{ByDay, EventOverride, Frequency, OverrideEnd, ParsedRule};

/// The override map of a series that has none (raw iCalendar timings,
/// synthetic series).
pub static NO_OVERRIDES: BTreeMap<Stamp, EventOverride> = BTreeMap::new();

/// A recurring (or single) event as the expander reads it.
#[derive(Debug, Clone)]
pub struct Series<'a> {
    pub start: Timestamp,
    pub end: Timestamp,
    pub all_day: bool,
    /// The anchor zone of a timed series (`None`: UTC or all-day).
    pub zone: Option<TimeZone>,
    pub rule: Option<&'a str>,
    pub exdates: &'a [Timestamp],
    /// The end as a written DURATION (every occurrence ends by it);
    /// `None` ends each after the exact `end - start`.
    pub duration: Option<super::Nominal>,
    /// The written wall clock of DTSTART when it differs from `start`'s
    /// reading (a gap): the anchor the rule generates from.
    pub written: Option<DateTime>,
    /// Edited occurrences by slot ([`NO_OVERRIDES`] for none).
    pub overrides: &'a BTreeMap<Stamp, EventOverride>,
}

impl<'a> Series<'a> {
    pub fn of(e: &'a crate::fixture::Event) -> Self {
        Self {
            start: e.start,
            end: e.end,
            all_day: e.is_all_day,
            zone: e.zone(),
            rule: e.recurrence_rule.as_deref(),
            exdates: &e.recurrence_exdates,
            duration: e.duration,
            written: e.written_start.filter(|_| !e.is_all_day),
            overrides: if e.recurrence_rule.is_some() {
                &e.overrides
            } else {
                &NO_OVERRIDES
            },
        }
    }

    /// The same series with its overrides ignored: the generated slots.
    pub fn slots_only(&self) -> Self {
        Self {
            overrides: &NO_OVERRIDES,
            ..self.clone()
        }
    }

    /// The effective occurrence of `occ` (a generated slot): its
    /// override applied, if it has one and is not excluded.
    fn effective(&self, mut occ: Occurrence) -> Occurrence {
        if occ.excluded {
            return occ;
        }
        let Some(ov) = self.overrides.get(&occ.stamp(self.all_day)) else {
            return occ;
        };
        occ.overridden = true;
        let (start, end) = self.override_interval(&occ, ov);
        occ.start = start;
        occ.end = end.unwrap_or(start);
        occ
    }

    pub(crate) fn override_interval(
        &self,
        occ: &Occurrence,
        ov: &super::EventOverride,
    ) -> (Timestamp, Option<Timestamp>) {
        let start = ov.start.unwrap_or(occ.slot);
        let civil = ov
            .written_start
            .filter(|_| ov.start.is_some() && !self.all_day)
            .or_else(|| {
                ov.start
                    .is_none()
                    .then(|| occ.civil.first().copied())
                    .flatten()
            })
            .unwrap_or_else(|| self.civil(start));
        let end = match ov.end {
            Some(OverrideEnd::Instant(t)) => Some(t),
            Some(OverrideEnd::Duration(d)) => d.end_from(start, civil, self.zone.as_ref()),
            None if ov.start.is_none() => Some(occ.end),
            None => match self.duration {
                Some(d) if !self.all_day => d.end_from(start, civil, self.zone.as_ref()),
                _ => start.checked_add(self.end.duration_since(self.start)).ok(),
            },
        };
        (start, end)
    }

    /// Whether the series recurs at all (a rule the engine expands).
    pub fn recurs(&self) -> bool {
        self.rule.is_some()
    }

    /// The civil reading of `ts` in the anchor frame.
    fn civil(&self, ts: Timestamp) -> DateTime {
        match &self.zone {
            Some(tz) => crate::timeutil::instant_to_local(ts, tz),
            None => crate::timeutil::civil_utc(ts),
        }
    }

    /// DTSTART's civil reading: the written clock, else `start`'s.
    fn anchor(&self) -> DateTime {
        self.written.unwrap_or_else(|| self.civil(self.start))
    }

    /// The longest an occurrence can last: the exact span, or a written
    /// duration's bound ([`super::Nominal::max_span`]). `None` when it
    /// cannot be represented (the caller then walks without seeking).
    pub fn max_span(&self) -> Option<SignedDuration> {
        match self.duration {
            Some(d) if !self.all_day => d.max_span(),
            _ => Some(self.end.duration_since(self.start)),
        }
    }

    /// Every occurrence in start order. `from` is a hint: the caller only
    /// needs occurrences ending after it, which lets an unbounded series
    /// seek instead of walking from DTSTART; earlier ones may still be
    /// yielded and are the caller's to skip.
    pub fn occurrences(&self, from: Option<Timestamp>) -> Occurrences {
        Occurrences::new(self, from)
    }

    /// The generated slot an instance id's stamp names (an all-day
    /// series by date label, a timed one by its exact whole-second
    /// start), with its override applied. `None` when the series
    /// generates no such slot.
    pub fn occurrence_at(&self, stamp: &Stamp) -> Option<Occurrence> {
        self.slot_at(stamp).map(|o| self.effective(o))
    }

    /// Every live edited occurrence (an override whose slot the series
    /// generates and does not exclude), effective, in slot order: the
    /// order detached iCalendar VEVENTs are emitted in.
    pub fn live_overrides(&self) -> Vec<Occurrence> {
        self.overrides
            .keys()
            .filter_map(|stamp| self.occurrence_at(stamp))
            .filter(|o| o.overridden)
            .collect()
    }

    /// The generated slot `stamp` names, override NOT applied.
    pub fn slot_at(&self, stamp: &Stamp) -> Option<Occurrence> {
        let key = match stamp {
            Stamp::Date(d) => crate::timeutil::utc_midnight(*d)?,
            Stamp::Utc(t) => *t,
        };
        if self.all_day != matches!(stamp, Stamp::Date(_)) {
            return None;
        }
        let from = self.max_span().and_then(|span| key.checked_sub(span).ok());
        Slots::new(self, from)
            .take_while(|o| o.slot <= key)
            .find(|o| o.slot == key)
    }

    /// Resolve a key in the series frame, including written gap aliases.
    pub fn slot_at_civil(&self, civil: DateTime) -> Option<Occurrence> {
        let stamp = if self.all_day {
            if civil.time() != jiff::civil::Time::midnight() {
                return None;
            }
            Stamp::Date(civil.date())
        } else {
            let at = match &self.zone {
                Some(zone) => crate::timeutil::local_to_instant(civil, zone),
                None => crate::timeutil::utc(civil),
            }?;
            Stamp::Utc(at)
        };
        self.slot_at(&stamp)
            .filter(|occ| occ.civil.contains(&civil))
    }

    /// The live (non-excluded) slots immediately before and after the
    /// slot `stamp` names, each with its override applied.
    pub fn neighbours(&self, stamp: &Stamp) -> (Option<Occurrence>, Option<Occurrence>) {
        let Some(at) = self.slot_at(stamp) else {
            return (None, None);
        };
        let mut prev = None;
        for o in Slots::new(self, None) {
            if o.slot == at.slot {
                continue;
            }
            if o.slot > at.slot {
                if !o.excluded {
                    return (prev, Some(self.effective(o)));
                }
                continue;
            }
            if !o.excluded {
                prev = Some(self.effective(o));
            }
        }
        (prev, None)
    }
}

/// One occurrence of a series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    /// The occurrence's effective start: its slot, or where an override
    /// moved it. An all-day one is a date label at UTC midnight.
    pub start: Timestamp,
    pub end: Timestamp,
    /// The generated start, the recurrence key the instance id carries
    /// (`start` unless an override moved it).
    pub slot: Timestamp,
    /// Every anchor-frame civil reading that resolved to `slot` (two in
    /// a DST gap collision). Raw iCalendar RECURRENCE-IDs written with a
    /// TZID claim an occurrence by these.
    pub civil: Vec<DateTime>,
    /// Named by an EXDATE.
    pub excluded: bool,
    /// Carries an override ([`super::EventOverride`]).
    pub overridden: bool,
}

impl Occurrence {
    /// The slot's identity: its date label for an all-day series, its
    /// UTC start for a timed one.
    pub fn stamp(&self, all_day: bool) -> Stamp {
        if all_day {
            Stamp::Date(crate::timeutil::civil_utc(self.slot).date())
        } else {
            Stamp::Utc(self.slot)
        }
    }
}

/// An instance id's suffix: `_YYYYMMDD` for an all-day occurrence,
/// `_YYYYMMDDTHHMMSSZ` for a timed one (its UTC start).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stamp {
    Date(Date),
    Utc(Timestamp),
}

/// The instance id of `occ` of the series `master`: Google's
/// `{id}_{YYYYMMDDTHHMMSSZ}` / `{id}_{YYYYMMDD}` convention. Graph uses
/// the same shape (its real ids are opaque). The shape is RESERVED: no
/// stored event may carry an id that splits by [`split_instance_id`].
/// It names the SLOT, so it survives an override moving the occurrence.
pub fn instance_id(master: &str, occ: &Occurrence, all_day: bool) -> String {
    if all_day {
        format!("{master}_{}", occ.slot.strftime("%Y%m%d"))
    } else {
        format!("{master}_{}", occ.slot.strftime("%Y%m%dT%H%M%SZ"))
    }
}

/// Split a reserved-shape id into its master id and stamp. Every id this
/// returns `Some` for is in the instance namespace: it is routed only
/// through instance lookup, never to a stored record of that name.
pub fn split_instance_id(id: &str) -> Option<(&str, Stamp)> {
    let (master, stamp) = id.rsplit_once('_')?;
    if master.is_empty() {
        return None;
    }
    if stamp.len() == 8 && stamp.bytes().all(|b| b.is_ascii_digit()) {
        let d = Date::strptime("%Y%m%d", stamp).ok()?;
        return Some((master, Stamp::Date(d)));
    }
    let digits = stamp.strip_suffix('Z')?;
    if digits.len() != 15 {
        return None;
    }
    let dt = DateTime::strptime("%Y%m%dT%H%M%S", digits).ok()?;
    Some((master, Stamp::Utc(crate::timeutil::utc(dt)?)))
}

/// Whether `id` is in the reserved instance namespace (see
/// [`instance_id`]); every id ingress refuses such an id for a stored
/// record.
pub fn is_reserved_instance_id(id: &str) -> bool {
    split_instance_id(id).is_some()
}

/// The `[start, end)` an occurrence occupies when an all-day date label
/// is made concrete in `frame` (the query's or collection's zone); a
/// timed occurrence is already absolute.
pub fn framed(occ: &Occurrence, all_day: bool, frame: &TimeZone) -> (Timestamp, Timestamp) {
    if !all_day {
        return (occ.start, occ.end);
    }
    let at = |ts: Timestamp| {
        let d = crate::timeutil::civil_utc(ts).date();
        crate::timeutil::local_to_instant(d.to_datetime(Time::midnight()), frame).unwrap_or(ts)
    };
    (at(occ.start), at(occ.end))
}

/// The half-open overlap Google (`timeMin` / `timeMax`), Graph
/// (`calendarView`) and JMAP (`after` / `before`) use: the occurrence
/// ends strictly after the lower bound and starts strictly before the
/// upper one. An absent bound is open.
pub fn overlaps(
    (start, end): (Timestamp, Timestamp),
    lo: Option<Timestamp>,
    hi: Option<Timestamp>,
) -> bool {
    lo.is_none_or(|l| end > l) && hi.is_none_or(|h| start < h)
}

/// RFC 4791 9.9 for a VEVENT: the `overlaps` test, except that a
/// zero-length occurrence matches when its start lies in `[lo, hi)`.
pub fn overlaps_caldav(
    (start, end): (Timestamp, Timestamp),
    lo: Option<Timestamp>,
    hi: Option<Timestamp>,
) -> bool {
    if start == end {
        return lo.is_none_or(|l| start >= l) && hi.is_none_or(|h| start < h);
    }
    overlaps((start, end), lo, hi)
}

/// Whether some non-excluded occurrence of `series`, made concrete in
/// `frame`, satisfies `test` against `[lo, hi)`. The walk stops at the
/// first occurrence starting at or after `hi`.
pub fn any_occurrence(
    series: &Series<'_>,
    frame: &TimeZone,
    lo: Option<Timestamp>,
    hi: Option<Timestamp>,
    test: fn((Timestamp, Timestamp), Option<Timestamp>, Option<Timestamp>) -> bool,
) -> bool {
    // An all-day label can sit up to a day either side of its framed
    // instant, so seek a little earlier.
    let from = lo.and_then(|l| l.checked_sub(SignedDuration::from_hours(48)).ok());
    for occ in series.occurrences(from) {
        if let Some(h) = hi
            && occ
                .start
                .checked_sub(SignedDuration::from_hours(48))
                .is_ok_and(|s| s >= h)
        {
            return false;
        }
        let span = framed(&occ, series.all_day, frame);
        if !occ.excluded && test(span, lo, hi) {
            return true;
        }
    }
    false
}

/// Whether the rule `raw`, anchored at the civil start `anchor`, itself
/// generates that start (a synchronized DTSTART). A rule the expander
/// does not model is not judged (`true`).
pub fn rule_generates_start(raw: &str, anchor: DateTime, all_day: bool) -> bool {
    let rule = ParsedRule::parse(raw);
    if rule.freq.is_none() || !rule.unmodelled.is_empty() {
        return true;
    }
    let Some(start) = crate::timeutil::utc(anchor) else {
        return true;
    };
    let series = Series {
        start,
        end: start,
        all_day,
        zone: None,
        rule: Some(raw),
        exdates: &[],
        duration: None,
        written: None,
        overrides: &NO_OVERRIDES,
    };
    let seed = Occurrence {
        start,
        end: start,
        slot: start,
        civil: vec![anchor],
        excluded: false,
        overridden: false,
    };
    let g = Generator::new(&series, rule, seed, None);
    let want = if all_day {
        anchor.date().to_datetime(Time::midnight())
    } else {
        anchor
    };
    g.candidates(0).is_some_and(|c| c.contains(&want))
}

/// Days in one Gregorian cycle, and the number of each FREQ unit in it:
/// the calendar (weekdays included, 146097 being a multiple of 7)
/// repeats after it, so a rule with no candidate in that many periods
/// has none ever.
const CYCLE_DAYS: i64 = 146_097;
const CYCLE_WEEKS: i64 = CYCLE_DAYS / 7;
const CYCLE_MONTHS: i64 = 4800;
const CYCLE_YEARS: i64 = 400;

/// The bound on how far any instant can sit from its civil reading read
/// as UTC (every real offset is under 26 hours).
fn max_offset() -> SignedDuration {
    SignedDuration::from_hours(26)
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Iterator over a series' effective occurrences, in effective start
/// order (ties by slot); see the module docs.
pub struct Occurrences {
    base: Slots,
    /// Slots whose effective occurrence comes from `moved` instead.
    skip: BTreeSet<Timestamp>,
    /// The overridden occurrences, sorted.
    moved: VecDeque<Occurrence>,
    peeked: Option<Occurrence>,
}

impl Occurrences {
    fn new(s: &Series<'_>, from: Option<Timestamp>) -> Self {
        let mut moved: Vec<Occurrence> = Vec::new();
        let mut skip = BTreeSet::new();
        if !s.overrides.is_empty() {
            for stamp in s.overrides.keys() {
                if let Some(slot) = s.slot_at(stamp)
                    && !slot.excluded
                {
                    skip.insert(slot.slot);
                    moved.push(s.effective(slot));
                }
            }
        }
        moved.sort_by(|a, b| a.start.cmp(&b.start).then(a.slot.cmp(&b.slot)));
        Self {
            base: Slots::new(s, from),
            skip,
            moved: moved.into(),
            peeked: None,
        }
    }
}

impl Iterator for Occurrences {
    type Item = Occurrence;

    fn next(&mut self) -> Option<Occurrence> {
        if self.peeked.is_none() {
            self.peeked = self.base.by_ref().find(|o| !self.skip.contains(&o.slot));
        }
        let take_moved = match (&self.peeked, self.moved.front()) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(b), Some(m)) => (m.start, m.slot) < (b.start, b.slot),
        };
        if take_moved {
            self.moved.pop_front()
        } else {
            self.peeked.take()
        }
    }
}

/// Iterator over a series' generated slots (overrides not applied).
struct Slots {
    generator: Option<Generator>,
    /// A single event (or an unexpandable rule): its one occurrence.
    single: Option<Occurrence>,
}

impl Slots {
    fn new(s: &Series<'_>, from: Option<Timestamp>) -> Self {
        let seed = Occurrence {
            start: s.start,
            end: s.end,
            slot: s.start,
            civil: vec![s.anchor()],
            excluded: s.exdates.contains(&s.start),
            overridden: false,
        };
        let rule = s.rule.map(ParsedRule::parse);
        let Some(rule) = rule.filter(|r| r.freq.is_some() && r.unmodelled.is_empty()) else {
            return Self {
                generator: None,
                single: Some(seed),
            };
        };
        Self {
            generator: Some(Generator::new(s, rule, seed, from)),
            single: None,
        }
    }
}

impl Iterator for Slots {
    type Item = Occurrence;

    fn next(&mut self) -> Option<Occurrence> {
        if let Some(g) = &mut self.generator {
            return g.next();
        }
        self.single.take()
    }
}

struct Generator {
    freq: Frequency,
    interval: i64,
    rule: ParsedRule,
    anchor: DateTime,
    seed: Timestamp,
    all_day: bool,
    zone: Option<TimeZone>,
    /// The exact span every occurrence lasts, unless `duration` is set.
    span: SignedDuration,
    /// A written timed DURATION: each occurrence ends by it, counted
    /// from that occurrence's civil key.
    duration: Option<super::Nominal>,
    /// The longest occurrence ([`Series::max_span`]); `None` disables
    /// seeking.
    max_span: Option<SignedDuration>,
    until_instant: Option<Timestamp>,
    until_date: Option<Date>,
    count_left: Option<u32>,
    exdates: Vec<Timestamp>,
    /// Next period index to examine (0 = the period holding DTSTART).
    period: i64,
    /// Resolved candidates not yet safe to emit, with their civil keys.
    pending: BTreeMap<Timestamp, Vec<DateTime>>,
    /// Periods left to examine before a candidate-free rule is proven
    /// empty; `None` once any candidate was seen.
    empty_budget: Option<i64>,
    generating: bool,
    finished: bool,
    first_examined: bool,
}

impl Generator {
    fn new(
        s: &Series<'_>,
        mut rule: ParsedRule,
        seed: Occurrence,
        from: Option<Timestamp>,
    ) -> Self {
        let freq = rule.freq.expect("checked by the caller");
        let anchor = s.anchor();
        let interval = i64::from(rule.interval.unwrap_or(1).max(1));
        apply_defaults(&mut rule, freq, anchor);
        let (until_instant, until_date) = match rule.until {
            None => (None, None),
            Some(u) if s.all_day => match u.lowered(true, None) {
                Some(super::Until::Date(d)) => (None, Some(d)),
                _ => (None, None),
            },
            Some(u) => (u.last_instant(s.zone.as_ref()), None),
        };
        let cycle = match freq {
            Frequency::Daily => CYCLE_DAYS,
            Frequency::Weekly => CYCLE_WEEKS,
            Frequency::Monthly => CYCLE_MONTHS,
            Frequency::Yearly => CYCLE_YEARS,
        };
        let mut g = Self {
            freq,
            interval,
            count_left: rule.count,
            exdates: s.exdates.to_vec(),
            rule,
            anchor,
            seed: s.start,
            all_day: s.all_day,
            zone: s.zone.clone(),
            span: s.end.duration_since(s.start),
            duration: s.duration.filter(|_| !s.all_day),
            max_span: s.max_span(),
            until_instant,
            until_date,
            period: 0,
            pending: BTreeMap::new(),
            empty_budget: Some(cycle / gcd(cycle, interval)),
            generating: true,
            finished: false,
            first_examined: false,
        };
        g.pending.insert(seed.start, seed.civil);
        if g.count_left.is_none()
            && let Some(f) = from
        {
            g.seek(f);
        }
        g
    }

    /// Skip the periods that cannot hold an occurrence ending after `f`.
    fn seek(&mut self, f: Timestamp) {
        let Some(span) = self.max_span else {
            return;
        };
        let Ok(t) = f
            .checked_sub(span)
            .and_then(|t| t.checked_sub(max_offset()))
            .and_then(|t| t.checked_sub(SignedDuration::from_hours(24)))
        else {
            return;
        };
        let target = crate::timeutil::civil_utc(t).date();
        let a = self.anchor.date();
        let units = match self.freq {
            Frequency::Daily => day_diff(a, target),
            Frequency::Weekly => {
                day_diff(week_start(a, self.wkst()), week_start(target, self.wkst())) / 7
            }
            Frequency::Monthly => month_index(target) - month_index(a),
            Frequency::Yearly => i64::from(target.year()) - i64::from(a.year()),
        };
        let k = units.div_euclid(self.interval) - 1;
        if k > 0 {
            self.period = k;
            self.first_examined = true;
        }
    }

    fn wkst(&self) -> super::Weekday {
        self.rule.wkst.unwrap_or(super::Weekday::Mo)
    }

    /// The first civil date of period `k`, or `None` past the date domain.
    fn period_start(&self, k: i64) -> Option<Date> {
        let a = self.anchor.date();
        let n = k.checked_mul(self.interval)?;
        match self.freq {
            Frequency::Daily => add_days(a, n),
            Frequency::Weekly => add_days(week_start(a, self.wkst()), n.checked_mul(7)?),
            Frequency::Monthly => month_from_index(month_index(a).checked_add(n)?),
            Frequency::Yearly => Date::new(i16::try_from(i64::from(a.year()) + n).ok()?, 1, 1).ok(),
        }
    }

    /// Every day of period `k`, in order.
    fn period_days(&self, k: i64) -> Option<Vec<Date>> {
        let first = self.period_start(k)?;
        let len = match self.freq {
            Frequency::Daily => 1,
            Frequency::Weekly => 7,
            Frequency::Monthly => i64::from(first.days_in_month()),
            Frequency::Yearly => i64::from(first.days_in_year()),
        };
        (0..len).map(|i| add_days(first, i)).collect()
    }

    fn times(&self) -> Vec<Time> {
        if self.all_day {
            return vec![Time::midnight()];
        }
        let a = self.anchor;
        let pick = |list: &[u8], default: i8| -> Vec<i8> {
            if list.is_empty() {
                vec![default]
            } else {
                list.iter().map(|v| i8::try_from(*v).unwrap_or(0)).collect()
            }
        };
        let hours = pick(&self.rule.by_hour, a.hour());
        let minutes = pick(&self.rule.by_minute, a.minute());
        let seconds: Vec<i8> = pick(&self.rule.by_second, a.second())
            .into_iter()
            .map(|s| s.min(59))
            .collect();
        let mut out = Vec::new();
        for h in &hours {
            for m in &minutes {
                for s in &seconds {
                    if let Ok(t) = Time::new(*h, *m, *s, a.subsec_nanosecond()) {
                        out.push(t);
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Generate period `self.period` into `pending`.
    fn generate(&mut self) {
        let k = self.period;
        self.period += 1;
        let Some(cands) = self.candidates(k) else {
            self.generating = false;
            return;
        };
        self.take(cands);
    }

    /// The civil candidates of period `k` after BYSETPOS, in order;
    /// `None` past the date domain.
    fn candidates(&self, k: i64) -> Option<Vec<DateTime>> {
        let days = self.period_days(k)?;
        let times = self.times();
        let mut cands: Vec<DateTime> = Vec::new();
        for d in days.into_iter().filter(|d| self.day_matches(*d)) {
            for t in &times {
                cands.push(d.to_datetime(*t));
            }
        }
        if !self.rule.by_set_pos.is_empty() {
            let n = i64::try_from(cands.len()).unwrap_or(i64::MAX);
            let mut idx: Vec<usize> = self
                .rule
                .by_set_pos
                .iter()
                .filter_map(|p| {
                    let p = i64::from(*p);
                    let i = if p > 0 { p - 1 } else { n + p };
                    (0..n)
                        .contains(&i)
                        .then(|| usize::try_from(i).ok())
                        .flatten()
                })
                .collect();
            idx.sort_unstable();
            idx.dedup();
            cands = idx.into_iter().map(|i| cands[i]).collect();
        }
        Some(cands)
    }

    /// Admit one period's candidates into `pending`.
    fn take(&mut self, cands: Vec<DateTime>) {
        // Emptiness: a whole cycle of periods past the first (clipped)
        // one with no candidate at all proves the rule has none.
        if !cands.is_empty() && self.first_examined {
            self.empty_budget = None;
        }
        if self.first_examined
            && let Some(b) = &mut self.empty_budget
        {
            *b -= 1;
            if *b <= 0 {
                self.generating = false;
            }
        }
        self.first_examined = true;
        for c in cands {
            if c < self.anchor {
                continue;
            }
            let at = if c == self.anchor {
                Some(self.seed)
            } else if self.all_day {
                crate::timeutil::utc_midnight(c.date())
            } else {
                match &self.zone {
                    Some(tz) => crate::timeutil::local_to_instant(c, tz),
                    None => crate::timeutil::utc(c),
                }
            };
            let Some(at) = at else { continue };
            let keys = self.pending.entry(at).or_default();
            if !keys.contains(&c) {
                keys.push(c);
            }
        }
    }

    /// Instants below this can no longer be preceded by anything an
    /// unexamined period produces.
    fn watermark(&self) -> Option<Timestamp> {
        if !self.generating {
            return None;
        }
        let d = self.period_start(self.period)?;
        crate::timeutil::utc(d.to_datetime(Time::midnight()))?
            .checked_sub(max_offset())
            .ok()
    }

    fn day_matches(&self, d: Date) -> bool {
        let r = &self.rule;
        if !r.by_month.is_empty() && !r.by_month.contains(&u8::try_from(d.month()).unwrap_or(0)) {
            return false;
        }
        if !r.by_week_no.is_empty() && !week_no_matches(d, self.wkst(), &r.by_week_no) {
            return false;
        }
        if !r.by_year_day.is_empty()
            && !signed_matches(
                i64::from(d.day_of_year()),
                i64::from(d.days_in_year()),
                r.by_year_day.iter().map(|v| i64::from(*v)),
            )
        {
            return false;
        }
        if !r.by_month_day.is_empty()
            && !signed_matches(
                i64::from(d.day()),
                i64::from(d.days_in_month()),
                r.by_month_day.iter().map(|v| i64::from(*v)),
            )
        {
            return false;
        }
        if !r.by_day.is_empty() && !r.by_day.iter().any(|bd| self.by_day_matches(bd, d)) {
            return false;
        }
        true
    }

    fn by_day_matches(&self, bd: &ByDay, d: Date) -> bool {
        if bd.weekday.to_jiff() != d.weekday() {
            return false;
        }
        let Some(n) = bd.ordinal else { return true };
        // An ordinal counts within the month for MONTHLY (and YEARLY with
        // BYMONTH), within the year for a plain YEARLY, and means nothing
        // elsewhere (RFC 5545 forbids it there; writes refuse it).
        let (pos, len) = match self.freq {
            Frequency::Monthly => (i16::from(d.day()), i16::from(d.days_in_month())),
            Frequency::Yearly if !self.rule.by_week_no.is_empty() => return true,
            Frequency::Yearly if !self.rule.by_month.is_empty() => {
                (i16::from(d.day()), i16::from(d.days_in_month()))
            }
            Frequency::Yearly => (d.day_of_year(), d.days_in_year()),
            Frequency::Weekly | Frequency::Daily => return true,
        };
        let (pos, len) = (i32::from(pos), i32::from(len));
        n == (pos - 1) / 7 + 1 || n == -((len - pos) / 7 + 1)
    }

    fn finalize(&mut self, at: Timestamp, civil: Vec<DateTime>) -> Option<Occurrence> {
        if at < self.seed {
            return None;
        }
        if at != self.seed {
            let over = match (self.until_instant, self.until_date) {
                (Some(u), _) => at > u,
                (None, Some(d)) => crate::timeutil::civil_utc(at).date() > d,
                (None, None) => false,
            };
            if over {
                self.finished = true;
                return None;
            }
        }
        if let Some(c) = &mut self.count_left {
            if *c == 0 {
                self.finished = true;
                return None;
            }
            *c -= 1;
        }
        // A written duration ends each occurrence from its own civil key
        // (the first reading generated for it; DTSTART's written clock
        // for the seed, which is inserted first).
        let end = match (self.duration, civil.first()) {
            (Some(d), Some(c)) => d.end_from(at, *c, self.zone.as_ref()),
            _ => at.checked_add(self.span).ok(),
        };
        Some(Occurrence {
            start: at,
            end: end.unwrap_or(at).max(at),
            slot: at,
            civil,
            excluded: self.exdates.contains(&at),
            overridden: false,
        })
    }
}

impl Iterator for Generator {
    type Item = Occurrence;

    fn next(&mut self) -> Option<Occurrence> {
        loop {
            if self.finished {
                return None;
            }
            if let Some((&at, _)) = self.pending.first_key_value() {
                let safe = self.watermark().is_none_or(|w| at < w);
                if safe {
                    let civil = self.pending.remove(&at).unwrap_or_default();
                    if let Some(o) = self.finalize(at, civil) {
                        return Some(o);
                    }
                    continue;
                }
            }
            if !self.generating {
                return None;
            }
            self.generate();
        }
    }
}

/// RFC 5545 defaults: with no day-selecting part, the day comes from
/// DTSTART (its month and day for YEARLY, its day for MONTHLY, its
/// weekday for WEEKLY).
fn apply_defaults(rule: &mut ParsedRule, freq: Frequency, anchor: DateTime) {
    let no_day_parts = rule.by_week_no.is_empty()
        && rule.by_year_day.is_empty()
        && rule.by_month_day.is_empty()
        && rule.by_day.is_empty();
    if !no_day_parts {
        return;
    }
    let a = anchor.date();
    match freq {
        Frequency::Yearly => {
            if rule.by_month.is_empty() {
                rule.by_month = vec![u8::try_from(a.month()).unwrap_or(1)];
            }
            rule.by_month_day = vec![a.day()];
        }
        Frequency::Monthly => rule.by_month_day = vec![a.day()],
        Frequency::Weekly => {
            rule.by_day = vec![ByDay {
                ordinal: None,
                weekday: super::Weekday::from_jiff(a.weekday()),
            }];
        }
        Frequency::Daily => {}
    }
}

fn signed_matches(pos: i64, len: i64, list: impl Iterator<Item = i64>) -> bool {
    let mut list = list;
    list.any(|n| if n > 0 { n == pos } else { len + n + 1 == pos })
}

fn add_days(d: Date, n: i64) -> Option<Date> {
    d.checked_add(jiff::Span::new().try_days(n).ok()?).ok()
}

fn day_diff(a: Date, b: Date) -> i64 {
    a.until((jiff::Unit::Day, b))
        .map(|s| i64::from(s.get_days()))
        .unwrap_or(0)
}

fn month_index(d: Date) -> i64 {
    i64::from(d.year()) * 12 + i64::from(d.month()) - 1
}

fn month_from_index(i: i64) -> Option<Date> {
    let y = i16::try_from(i.div_euclid(12)).ok()?;
    let m = i8::try_from(i.rem_euclid(12) + 1).ok()?;
    Date::new(y, m, 1).ok()
}

/// The first day of the week holding `d`, weeks starting on `wkst`.
fn week_start(d: Date, wkst: super::Weekday) -> Date {
    let back = (d.weekday().to_monday_zero_offset() - wkst.to_jiff().to_monday_zero_offset())
        .rem_euclid(7);
    add_days(d, -i64::from(back)).unwrap_or(d)
}

/// The start of week 1 of `year`: the week (starting on `wkst`) holding
/// January 4, that is the first with at least four days in the year.
fn week_one(year: i16, wkst: super::Weekday) -> Option<Date> {
    Some(week_start(Date::new(year, 1, 4).ok()?, wkst))
}

/// Whether `d` lies in one of the weeks `list` names, counted in the
/// week-year `d` belongs to (negative numbers from that year's end).
fn week_no_matches(d: Date, wkst: super::Weekday, list: &[i8]) -> bool {
    let y = d.year();
    let Some(wy) = [y.saturating_add(1), y, y.saturating_sub(1)]
        .into_iter()
        .find(|wy| week_one(*wy, wkst).is_some_and(|s| s <= d))
    else {
        return false;
    };
    let (Some(start), Some(next)) = (week_one(wy, wkst), week_one(wy.saturating_add(1), wkst))
    else {
        return false;
    };
    let wn = day_diff(start, d) / 7 + 1;
    let weeks = day_diff(start, next) / 7;
    list.iter().any(|n| {
        let n = i64::from(*n);
        if n > 0 { n == wn } else { weeks + n + 1 == wn }
    })
}
