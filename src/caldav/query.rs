//! `REPORT calendar-query` (RFC 4791 7.8): the filter grammar the mock
//! evaluates, read from the strictly parsed request body.
//!
//! What is modelled, under `VCALENDAR` > `VEVENT`:
//! - `time-range` on the VEVENT, judged per instance (RFC 4791 9.9)
//!   through the shared expander in `crate::recurrence`, on the same
//!   VEVENT as the prop-filters (see [`selects`] for raw bodies);
//! - `prop-filter` with no test (property defined), `is-not-defined`,
//!   or `text-match` (`collation`, `negate-condition`), judged per
//!   VEVENT of the SERVED iCalendar body: every prop-filter must hold
//!   on the same VEVENT, a nested component's properties (a VALARM's
//!   DESCRIPTION) are not the event's, and a raw multi-VEVENT resource
//!   matches if any one of its VEVENTs does.
//!
//! A `comp-filter` naming another component (VTODO, VJOURNAL) matches
//! nothing, since every member is a VEVENT. Valid filter shapes the
//! mock does not evaluate (`param-filter`, a `time-range` on a property,
//! a condition on the VCALENDAR itself, several component filters, a
//! comp-filter nested under VEVENT) are refused with 403
//! `CALDAV:supported-filter`, the signal on which a client falls back to
//! filtering locally, rather than answered wrongly. A shape outside the
//! RFC 4791 9.7 grammar (a duplicated `time-range`, `is-not-defined`
//! beside other tests, an element child in `text-match`) is 400.
//!
//! Collations: `i;octet` is exact, `i;ascii-casemap` folds ASCII, and
//! `i;unicode-casemap` lower-cases both sides with Rust's full Unicode
//! mapping. The CalDAV client uses the same fold when it filters hydrated
//! events. It can search a different spelling, such as a percent-decoded
//! attendee mailbox, while this report searches the served URI.
//! An unknown collation is 403
//! `CALDAV:supported-collation`.

use axum::http::StatusCode;
use axum::response::Response;

use super::{
    Multistatus, ReportProps, calendar_events, dav_error, event_body, event_href, ical, xml,
};

/// A parsed `<C:time-range>`: either side may be absent (open), per
/// RFC 4791 9.9.
type TimeRange = (Option<jiff::Timestamp>, Option<jiff::Timestamp>);

enum Collation {
    Octet,
    AsciiCasemap,
    UnicodeCasemap,
}

impl Collation {
    fn fold(&self, s: &str) -> String {
        match self {
            Self::Octet => s.to_string(),
            Self::AsciiCasemap => s.to_ascii_lowercase(),
            Self::UnicodeCasemap => s.to_lowercase(),
        }
    }
}

enum PropTest {
    Defined,
    NotDefined,
    Text {
        needle: String,
        collation: Collation,
        negate: bool,
    },
}

struct PropFilter {
    name: String,
    test: PropTest,
}

impl PropFilter {
    /// Judge one VEVENT's properties. A text-match needs the property
    /// present under either polarity; `negate-condition` applies to each
    /// occurrence, and any occurrence satisfying the test satisfies it.
    /// ATTENDEE is a URI-valued property. Matching a decoded mailbox here
    /// would hide a false negative in a client that treats the URI search
    /// as a complete prefilter for its later mailbox search.
    fn holds(&self, vevent: &[(String, String)]) -> bool {
        let mut values = vevent
            .iter()
            .filter(|(n, _)| *n == self.name)
            .map(|(_, v)| v);
        match &self.test {
            PropTest::Defined => values.next().is_some(),
            PropTest::NotDefined => values.next().is_none(),
            PropTest::Text {
                needle,
                collation,
                negate,
            } => {
                let needle = collation.fold(needle);
                values.any(|v| collation.fold(v).contains(&needle) != *negate)
            }
        }
    }
}

enum Selection {
    /// No component filter beneath VCALENDAR: every resource.
    All,
    /// A filter no VEVENT resource can satisfy.
    Nothing,
    Vevent {
        range: Option<TimeRange>,
        props: Vec<PropFilter>,
    },
}

fn unsupported_filter() -> Response {
    dav_error(StatusCode::FORBIDDEN, "<C:supported-filter/>")
}

fn named(el: &xml::Element, name: &str) -> bool {
    el.attr("name")
        .is_some_and(|n| n.eq_ignore_ascii_case(name))
}

fn parse_range(el: &xml::Element) -> Result<TimeRange, Response> {
    let mut range: TimeRange = (None, None);
    for (slot, attr) in [(&mut range.0, "start"), (&mut range.1, "end")] {
        if let Some(s) = el.attr(attr) {
            // A present bound that does not parse is refused rather than
            // read as open, which would widen the result and hide the
            // client's bad timestamp.
            *slot = Some(ical::parse_dt(s).ok_or_else(|| {
                super::bad_request(&format!(
                    "time-range {attr} is not an iCalendar UTC date-time"
                ))
            })?);
        }
    }
    if let (Some(s), Some(e)) = range
        && e <= s
    {
        return Err(super::bad_request("time-range end must follow its start"));
    }
    Ok(range)
}

fn malformed(msg: &str) -> Response {
    super::bad_request(&format!("calendar-query filter: {msg}"))
}

/// The children of a `comp-filter` (RFC 4791 9.7.1:
/// `is-not-defined | (time-range?, prop-filter*, comp-filter*)`),
/// sorted by kind. Anything outside that grammar is malformed (400);
/// grammar the caller cannot evaluate it refuses itself (403).
struct CompChildren<'a> {
    not_defined: bool,
    range: Option<&'a xml::Element>,
    props: Vec<&'a xml::Element>,
    comps: Vec<&'a xml::Element>,
}

fn comp_children(comp: &xml::Element) -> Result<CompChildren<'_>, Response> {
    if comp.attr("name").is_none() {
        return Err(malformed("comp-filter needs a name"));
    }
    let mut out = CompChildren {
        not_defined: false,
        range: None,
        props: Vec::new(),
        comps: Vec::new(),
    };
    for child in &comp.children {
        if child.is(xml::CALDAV, "is-not-defined") && comp.children.len() == 1 {
            out.not_defined = true;
        } else if child.is(xml::CALDAV, "time-range") && out.range.is_none() {
            out.range = Some(child);
        } else if child.is(xml::CALDAV, "prop-filter") {
            out.props.push(child);
        } else if child.is(xml::CALDAV, "comp-filter") {
            out.comps.push(child);
        } else {
            return Err(malformed(&format!(
                "unexpected {} in comp-filter",
                child.local
            )));
        }
    }
    Ok(out)
}

fn parse_prop_filter(el: &xml::Element) -> Result<PropFilter, Response> {
    let Some(name) = el.attr("name") else {
        return Err(malformed("prop-filter needs a name"));
    };
    // RFC 4791 9.7.2: `is-not-defined | ((time-range | text-match)?,
    // param-filter*)`.
    let test = match el.children.as_slice() {
        [] => PropTest::Defined,
        [only] if only.is(xml::CALDAV, "is-not-defined") => PropTest::NotDefined,
        [only] if only.is(xml::CALDAV, "text-match") => {
            let collation = match only.attr("collation").unwrap_or("i;ascii-casemap") {
                "i;octet" => Collation::Octet,
                "i;ascii-casemap" => Collation::AsciiCasemap,
                "i;unicode-casemap" => Collation::UnicodeCasemap,
                _ => {
                    return Err(dav_error(StatusCode::FORBIDDEN, "<C:supported-collation/>"));
                }
            };
            let negate = match only.attr("negate-condition").unwrap_or("no") {
                "yes" => true,
                "no" => false,
                _ => return Err(malformed("negate-condition must be yes or no")),
            };
            PropTest::Text {
                needle: only.pcdata().map_err(|m| malformed(&m))?.to_string(),
                collation,
                negate,
            }
        }
        children => {
            let well_formed = children.iter().enumerate().all(|(i, c)| {
                c.is(xml::CALDAV, "param-filter")
                    || (i == 0
                        && (c.is(xml::CALDAV, "time-range") || c.is(xml::CALDAV, "text-match")))
            });
            // A property time-range or any param-filter is valid
            // grammar the mock does not evaluate.
            return Err(if well_formed {
                unsupported_filter()
            } else {
                malformed("prop-filter children out of grammar")
            });
        }
    };
    Ok(PropFilter {
        name: name.to_ascii_uppercase(),
        test,
    })
}

fn parse_selection(root: &xml::Element) -> Result<Selection, Response> {
    let filter = match root.sole_child(xml::CALDAV, "filter") {
        Ok(Some(f)) => f,
        // RFC 4791 requires the filter; a body without one asks for
        // every member, which is what it got before filters were read.
        Ok(None) => return Ok(Selection::All),
        Err(m) => return Err(malformed(&m)),
    };
    let [vcal] = filter.children.as_slice() else {
        return Err(malformed("filter holds exactly one comp-filter"));
    };
    if !vcal.is(xml::CALDAV, "comp-filter") {
        return Err(malformed("filter holds exactly one comp-filter"));
    }
    let top = comp_children(vcal)?;
    if !named(vcal, "VCALENDAR") || top.not_defined {
        return Ok(Selection::Nothing);
    }
    // Conditions on the VCALENDAR itself, or on several components at
    // once, are not modelled.
    if top.range.is_some() || !top.props.is_empty() || top.comps.len() > 1 {
        return Err(unsupported_filter());
    }
    let [comp] = top.comps.as_slice() else {
        return Ok(Selection::All);
    };
    let inner = comp_children(comp)?;
    if !named(comp, "VEVENT") || inner.not_defined {
        return Ok(Selection::Nothing);
    }
    if !inner.comps.is_empty() {
        return Err(unsupported_filter());
    }
    Ok(Selection::Vevent {
        range: inner.range.map(parse_range).transpose()?,
        props: inner
            .props
            .into_iter()
            .map(parse_prop_filter)
            .collect::<Result<_, _>>()?,
    })
}

/// The zone DATE values are read in for this REPORT (RFC 4791 7.3, 9.9):
/// the request's `C:timezone` ([`vtimezone_zone`]), else the collection
/// default (`Calendar::time_zone`, the zone RFC 4791 5.2.2
/// `calendar-timezone` stands for), else UTC. The client's REPORTs name no
/// `C:timezone`, so the collection default is what frames them. An
/// unusable `C:timezone` is 403 `CALDAV:valid-calendar-data`.
fn report_frame(
    root: &xml::Element,
    cal: &crate::fixture::Calendar,
) -> Result<jiff::tz::TimeZone, Response> {
    let el = match root.sole_child(xml::CALDAV, "timezone") {
        Ok(Some(el)) => el,
        Ok(None) => return Ok(cal.zone()),
        Err(m) => return Err(malformed(&m)),
    };
    let text = el.pcdata().map_err(|m| malformed(&m))?;
    vtimezone_zone(text)
        .map(|(_, zone)| zone)
        .ok_or_else(|| dav_error(StatusCode::FORBIDDEN, "<C:valid-calendar-data/>"))
}

/// Read a `C:timezone` / `C:calendar-timezone` value: a well-formed
/// VTIMEZONE definition (`ical::vtimezone_tzid`) whose TZID the bundled
/// tzdb holds. Returns the TZID and that tzdb zone: the definition's own
/// observances are checked for shape, never evaluated (the rule CalDAV
/// PUT applies to a body VTIMEZONE). `None` for a malformed definition
/// or an unknown TZID.
pub(super) fn vtimezone_zone(text: &str) -> Option<(String, jiff::tz::TimeZone)> {
    let tzid = ical::vtimezone_tzid(text)?;
    let zone = crate::timeutil::resolve_zone(&tzid, crate::timeutil::ZoneIds::IanaAndWindows)?;
    Some((tzid, zone))
}

/// Whether any instance of the series overlaps the range (RFC 4791 9.9,
/// the zero-length point rule included), skipping excluded occurrences
/// and those an override claims. All-day dates are made concrete in
/// `frame` ([`report_frame`]).
fn series_hits(
    series: &crate::recurrence::Series<'_>,
    claimed: &[&ical::RecurrenceId],
    frame: &jiff::tz::TimeZone,
    (lo, hi): TimeRange,
) -> bool {
    let day = jiff::SignedDuration::from_hours(48);
    let from = lo.and_then(|l| l.checked_sub(day).ok());
    let series = series.clone().in_frame(frame);
    for occ in series.occurrences(from) {
        if let Some(h) = hi
            && occ.start.checked_sub(day).is_ok_and(|s| s >= h)
        {
            return false;
        }
        // Claims compare identities, never framed instants: a civil key
        // with the slot's generated readings, a UTC or DATE key with the
        // slot of a zoned / all-day series.
        let taken = claimed.iter().any(|id| match id {
            ical::RecurrenceId::Instant(t) | ical::RecurrenceId::Date(t) => {
                !series.floating && *t == occ.slot
            }
            _ => id
                .civil_key(series.floating)
                .is_some_and(|c| occ.civil.contains(&c)),
        });
        let span = crate::recurrence::framed(&occ, series.all_day, frame);
        if !occ.excluded
            && !occ.overridden
            && !taken
            && crate::recurrence::overlaps_caldav(span, lo, hi)
        {
            return true;
        }
    }
    false
}

/// Judge a resource component by component: one VEVENT must satisfy the
/// time-range AND every prop-filter. Every resource, structured or
/// `raw_ical`, is timed by the body it serves (so a second-side fold
/// instant, served as the earlier reading, matches there too): the
/// master's occurrences minus those its
/// `RECURRENCE-ID` overrides claim, each override by its own interval
/// (its `STATUS` is not consulted - the time-range tests instances).
/// A raw body the evaluator cannot read (malformed, or a construct it
/// does not model: an unstorable RDATE, EXRULE, a `RANGE` override, several RRULEs,
/// two overrides claiming one occurrence) is timed by the event's
/// structured series slots instead (its edited occurrences ignored: the
/// served bytes are the raw ones), the documented fixture contract for
/// such bodies.
fn selects(selection: &Selection, frame: &jiff::tz::TimeZone, ev: &crate::fixture::Event) -> bool {
    let (range, props) = match selection {
        Selection::All => return true,
        Selection::Nothing => return false,
        Selection::Vevent { range, props } => (range, props),
    };
    let body = event_body(ev);
    let all_props = ical::vevent_properties(&body);
    let props_hold = |i: usize| {
        props.is_empty()
            || all_props
                .get(i)
                .is_some_and(|vevent| props.iter().all(|p| p.holds(vevent)))
    };
    let fallback = || {
        let series = crate::recurrence::Series::of(ev).slots_only();
        (0..all_props.len().max(1))
            .any(|i| props_hold(i) && range.is_none_or(|r| series_hits(&series, &[], frame, r)))
    };
    // Every resource, structured or raw, is timed by the bytes it serves,
    // so a REPORT match never disagrees with the body a client reads: a
    // detached VEVENT by its own DTSTART / DTEND, the master by its
    // series. The structured projection always parses (an authored rule
    // the expander does not model is the one construct it can carry that
    // the evaluator refuses); only an authored raw body can be malformed.
    let timings = match ical::vevent_timings(&body) {
        Ok(t) => t,
        Err(e) => {
            debug_assert!(
                ev.raw_ical.is_some() || matches!(e, ical::TimingError::Unsupported(_)),
                "the structured projection of {} does not reparse: {e:?}",
                ev.id
            );
            return fallback();
        }
    };
    let claimed: Vec<&ical::RecurrenceId> = timings
        .iter()
        .filter_map(|t| t.recurrence_id.as_ref())
        .collect();
    if let Some(master) = timings.iter().find(|t| t.recurrence_id.is_none())
        && claims_collide(master, &claimed)
    {
        return fallback();
    }
    timings.iter().enumerate().any(|(i, t)| {
        props_hold(i)
            && range.is_none_or(|r| match t.recurrence_id {
                Some(_) => {
                    let (start, end) = t.own_interval(frame);
                    let own = crate::recurrence::Occurrence {
                        start,
                        end,
                        slot: start,
                        civil: Vec::new(),
                        excluded: false,
                        overridden: false,
                        key: crate::recurrence::Stamp::Utc(start),
                    };
                    let span = crate::recurrence::framed(&own, t.all_day, frame);
                    crate::recurrence::overlaps_caldav(span, r.0, r.1)
                }
                None => series_hits(&t.series(), &claimed, frame, r),
            })
    })
}

/// Whether two overrides claim the same occurrence of the master (two
/// civil keys a DST gap collapsed into one instant, say): which one
/// wins is not modelled.
fn claims_collide(master: &ical::VeventTiming, claimed: &[&ical::RecurrenceId]) -> bool {
    if claimed.len() < 2 {
        return false;
    }
    let series = master.series();
    let mut seen: Vec<jiff::Timestamp> = Vec::new();
    for id in claimed {
        // Identities in the label domain (the series is unframed).
        let key = match id {
            ical::RecurrenceId::Instant(t) | ical::RecurrenceId::Date(t) => Some(*t),
            _ => id
                .civil_key(series.floating)
                .and_then(|c| series.slot_at_civil(c))
                .map(|o| o.slot),
        };
        if let Some(k) = key {
            if seen.contains(&k) {
                return true;
            }
            seen.push(k);
        }
    }
    false
}

/// Serve `calendar-query` on `{user}`'s calendar `cal`. Rows carry only
/// the properties the body's `<D:prop>` asks for (a body naming none
/// gets the etag and the iCalendar body).
pub(super) fn report(
    fixture: &crate::fixture::Fixture,
    user: &str,
    cal: &crate::fixture::Calendar,
    root: &xml::Element,
) -> Response {
    let selection = match parse_selection(root) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let frame = match report_frame(root, cal) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let props = match ReportProps::from_root(root) {
        Ok(p) => p.unwrap_or_else(ReportProps::etag_and_data),
        Err(m) => return malformed(&m),
    };
    let mut ms = Multistatus::new(xml::CALDAV);
    // Empty-207 mode: a calendar flagged `caldav_empty_report` returns
    // an empty-but-successful multistatus (zero `<D:response>` rows)
    // regardless of the events it holds, exercising the consumer's
    // empty-pull deletion guard (a populated previous snapshot diffed
    // against an empty current one must not mass-delete).
    if !cal.caldav_empty_report {
        for ev in
            calendar_events(fixture, user, &cal.id).filter(|ev| selects(&selection, &frame, ev))
        {
            props.write_row(&mut ms, fixture, &event_href(user, &cal.id, &ev.id), ev);
        }
    }
    ms.respond()
}
