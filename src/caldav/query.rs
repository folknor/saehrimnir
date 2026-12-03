//! `REPORT calendar-query` (RFC 4791 7.8): the filter grammar the mock
//! evaluates, read from the strictly parsed request body.
//!
//! What is modelled, under `VCALENDAR` > `VEVENT`:
//! - `time-range` on the VEVENT, judged per resource against the
//!   fixture's structured event (`Event::real_span` plus the
//!   recurrence approximation in `recurrence::event_matches_range`);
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
//! mapping. That last one deliberately is not RFC 5051's titlecase +
//! decomposition: it is exactly the fold the consuming client's local
//! search applies (bifrost re-runs its own match over what this report
//! returns), so a positive server match covers every resource the
//! client would have matched. An unknown collation is 403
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

/// Recurrence-aware time-range overlap test. A non-recurring event
/// overlaps `[range_start, range_end)` iff `ev.start < range_end &&
/// ev.end > range_start`; a recurring event (one carrying a structured
/// `recurrence_rule`) matches iff its DTSTART falls before the window
/// closes and its RRULE `UNTIL` (when present) does not end the series
/// before the window opens. See [`crate::recurrence::event_matches_range`].
/// The time-range is in real instants, so the event is compared by
/// `Event::real_span` (a TZID event's digits read in its zone), not by
/// its stored digits.
fn overlaps(ev: &crate::fixture::Event, (range_start, range_end): TimeRange) -> bool {
    let (start, end) = ev.real_span();
    crate::recurrence::event_matches_range(
        start,
        end,
        ev.recurrence_rule.as_deref(),
        range_start,
        range_end,
    )
}

fn selects(selection: &Selection, ev: &crate::fixture::Event) -> bool {
    match selection {
        Selection::All => true,
        Selection::Nothing => false,
        Selection::Vevent { range, props } => {
            range.is_none_or(|r| overlaps(ev, r))
                && (props.is_empty()
                    || ical::vevent_properties(&event_body(ev))
                        .iter()
                        .any(|vevent| props.iter().all(|p| p.holds(vevent))))
        }
    }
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
    let props = match ReportProps::from_root(root) {
        Ok(p) => p.unwrap_or_else(ReportProps::etag_and_data),
        Err(m) => return malformed(&m),
    };
    let mut ms = Multistatus::new();
    // Empty-207 mode: a calendar flagged `caldav_empty_report` returns
    // an empty-but-successful multistatus (zero `<D:response>` rows)
    // regardless of the events it holds, exercising the consumer's
    // empty-pull deletion guard (a populated previous snapshot diffed
    // against an empty current one must not mass-delete).
    if !cal.caldav_empty_report {
        for ev in calendar_events(fixture, user, &cal.id).filter(|ev| selects(&selection, ev)) {
            props.write_row(&mut ms, fixture, &event_href(user, &cal.id, &ev.id), ev);
        }
    }
    ms.respond()
}
