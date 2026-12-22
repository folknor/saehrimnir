//! iCalendar (RFC 5545) projection + parsing for CalDAV.
//!
//! The VEVENT subset the mock models, in both directions: `UID`,
//! `SUMMARY`, `DESCRIPTION`, `LOCATION`, `DTSTART`, `DTEND` / `DURATION`,
//! `STATUS`, `TRANSP`, `CLASS`, `ORGANIZER`, `ATTENDEE`, `RRULE`, `RDATE`,
//! `EXDATE`, `VALARM` and, for edited occurrences, detached VEVENTs keyed
//! by `RECURRENCE-ID`. `EXRULE`, a second
//! `RRULE`, both `DTEND` and `DURATION`, and a malformed modelled value are
//! refused. Unmodelled properties (attachments, `X-` properties, ...)
//! survive as unfolded lines in [`Residue`] beside the structured event.
//! A PUT clears any authored `Event::raw_ical`. Raw bodies come only
//! from fixtures. See the wire rules in `docs/protocols/caldav.md`
//! ("iCalendar projection", "What a PUT stores", "Edited instances").
//!
//! Emit: one VCALENDAR with the master VEVENT, then one detached VEVENT
//! per edited occurrence in slot order. An authored raw body, when the
//! record has one, is served in place of the projection until a PUT
//! replaces it. No `VTIMEZONE` is emitted; readers resolve a TZID by name.
//! `UNTIL` is lowered to the kind of the emitted DTSTART, so the served
//! rule and the expander's occurrences agree to the whole second.
//!
//! Parse: the body's line grammar is validated first (unfolding,
//! quote-aware content lines, parameter grammar), then components must
//! nest, then the VEVENTs are read. Zones come from the bundled tzdb
//! (IANA and Windows ids); a body's own `VTIMEZONE` is never consulted.
//! TEXT and RFC 6868 parameter escaping are applied both ways. A
//! `VALARM` is stored as its content lines and served back verbatim; the
//! fields JMAP projects are read from it. A separate lenient reader (used
//! by the calendar-query evaluator) reads raw bodies the strict PUT path
//! would refuse.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;

use crate::fixture::{
    CalendarAddress, Event, EventAvailability, EventParticipant, EventPrivacy, EventStatus,
    ParticipationStatus,
};
use crate::recurrence::EndpointSpelling::{self, Floating, Inherited, Named, Utc};
use crate::recurrence::Stamp;

/// Unmodelled properties in input order, unfolded and CRLF terminated.
/// A detached component can differ from its master only in these lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Residue {
    pub(super) calendar: String,
    pub(super) master: String,
    pub(crate) detached: BTreeMap<Stamp, String>,
}

/// Format `dt` as an RFC 5545 UTC date-time:
/// `YYYYMMDDTHHMMSSZ`.
pub(crate) fn format_dt(dt: Timestamp) -> String {
    // The RFC 3339 rendering is `2026-01-15T09:00:00Z`; iCal wants
    // `20260115T090000Z`. Build from the components rather than
    // munging the rfc3339 string so daylight rounding stays honest.
    dt.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// Parse an iCalendar UTC date-time as emitted by `format_dt`.
/// Tolerates both UTC (`Z` suffix) and floating-local times by
/// treating the latter as UTC. Returns None for any other shape.
pub(crate) fn parse_dt(s: &str) -> Option<Timestamp> {
    // RFC 5545 form: `YYYYMMDDTHHMMSS[Z]`. Try the Z form first.
    if let Ok(dt) = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", s.trim_end_matches('Z')) {
        return crate::timeutil::utc(dt);
    }
    // Strict RFC 3339 fallback with an offset (some clients send full
    // timestamps), not jiff's superset; the fraction is kept.
    if let Ok(dt) = crate::timeutil::parse_wire_instant(s) {
        return Some(dt);
    }
    // Date-only form (`YYYYMMDD`), as emitted for an all-day
    // `DTSTART;VALUE=DATE` / `DTEND;VALUE=DATE`: midnight UTC.
    if let Ok(d) = jiff::civil::Date::strptime("%Y%m%d", s) {
        return crate::timeutil::utc_midnight(d);
    }
    None
}

/// Project an [`Event`] into a VCALENDAR text body: its VEVENT, then one
/// detached `RECURRENCE-ID` VEVENT per edited occurrence
/// (including edits to unmodelled lines alone), in slot order, each the
/// occurrence materialized from the master ([`Event::materialize`]). The
/// calendar-query evaluator pairs filters with VEVENTs in this order.
pub(crate) fn event_to_ical(event: &Event, owner_address: &str, residue: &Residue) -> String {
    let mut out = String::new();
    out.push_str("BEGIN:VCALENDAR\r\n");
    out.push_str("VERSION:2.0\r\n");
    out.push_str("PRODID:-//saehrimnir//mock CalDAV//EN\r\n");
    out.push_str(&residue.calendar);
    write_vevent(&mut out, event, None, owner_address, &residue.master);
    let series = crate::recurrence::Series::of(event);
    let stamps: BTreeSet<_> = event
        .overrides
        .keys()
        .chain(residue.detached.keys())
        .collect();
    for stamp in stamps {
        let Some(occ) = series.occurrence_at(stamp).filter(|o| !o.excluded) else {
            continue;
        };
        let mut instance = event.materialize(&occ);
        if let Some(crate::recurrence::OverrideEnd::Duration(duration)) = event
            .overrides
            .get(&occ.stamp())
            .and_then(|edit| edit.end.as_ref())
        {
            instance.duration = Some(*duration);
        }
        let lines = residue.detached.get(stamp).map_or("", String::as_str);
        write_vevent(
            &mut out,
            &instance,
            Some((event, &occ)),
            owner_address,
            lines,
        );
    }
    out.push_str("END:VCALENDAR\r\n");
    out
}

/// The `RECURRENCE-ID` of the slot `occ` of `master`: a DATE for an
/// all-day series, the slot's generated wall clock in a zoned series
/// (its first civil reading, so a gap slot keeps the clock the rule
/// generated), the UTC instant otherwise.
fn write_recurrence_id(out: &mut String, master: &Event, occ: &crate::recurrence::Occurrence) {
    if master.is_all_day {
        out.push_str("RECURRENCE-ID;VALUE=DATE:");
        out.push_str(&occ.slot.strftime("%Y%m%d").to_string());
    } else if let crate::recurrence::Stamp::Floating(civil) = occ.stamp() {
        out.push_str("RECURRENCE-ID:");
        out.push_str(&civil.strftime("%Y%m%dT%H%M%S").to_string());
    } else if let Some(tz) = endpoint_zone(master, &master.start_spelling) {
        let civil = occ
            .civil
            .first()
            .copied()
            .unwrap_or_else(|| master.local(occ.slot));
        out.push_str("RECURRENCE-ID;TZID=");
        out.push_str(&tzid_param(tz));
        out.push(':');
        out.push_str(&civil.strftime("%Y%m%dT%H%M%S").to_string());
    } else {
        out.push_str("RECURRENCE-ID:");
        out.push_str(&format_dt(occ.slot));
    }
    out.push_str("\r\n");
}

/// One VEVENT. `detached` names the master and slot of an edited
/// occurrence, which takes the master's UID and a `RECURRENCE-ID`.
fn write_vevent(
    out: &mut String,
    event: &Event,
    detached: Option<(&Event, &crate::recurrence::Occurrence)>,
    owner_address: &str,
    residue: &str,
) {
    out.push_str("BEGIN:VEVENT\r\n");
    write_line(out, "UID", &event.id);
    if let Some((master, occ)) = detached {
        write_recurrence_id(out, master, occ);
    }
    write_line(out, "SUMMARY", &event.subject);
    if let Some(status) = event.status {
        write_line(out, "STATUS", &status.as_str().to_ascii_uppercase());
    }
    if let Some(desc) = &event.body_text {
        write_line(out, "DESCRIPTION", desc);
    }
    if let Some(loc) = &event.location {
        write_line(out, "LOCATION", loc);
    }
    if let Some(availability) = event.availability {
        write_line(
            out,
            "TRANSP",
            if availability.is_free() {
                "TRANSPARENT"
            } else {
                "OPAQUE"
            },
        );
    }
    if detached.is_none()
        && let Some(privacy) = event.privacy
    {
        write_line(
            out,
            "CLASS",
            match privacy {
                EventPrivacy::Public => "PUBLIC",
                EventPrivacy::Private | EventPrivacy::Personal => "PRIVATE",
                EventPrivacy::Secret => "CONFIDENTIAL",
            },
        );
    }
    let zone = event.zone();
    write_datetime(out, "DTSTART", event, event.start);
    // The end as it was written: a DURATION stays one (its days are
    // nominal, so a recurring series ends each occurrence by it), an
    // instant a DTEND. RFC 5545 durations have no fraction, so a JMAP
    // duration with one is served as the DTEND it reaches.
    match event.duration {
        Some(d) if d.exact.subsec_nanos() == 0 => write_line(out, "DURATION", &d.to_string()),
        _ => write_datetime(out, "DTEND", event, event.end),
    }
    if let Some(rrule) = &event.recurrence_rule {
        // RRULE values are emitted unescaped: RFC 5545 §3.3.10 says
        // the value is a structured RECUR (semicolon-separated
        // pairs), not TEXT. Escaping `;` here would corrupt the
        // wire form. Sanitize CR/LF to keep an authored rule from
        // injecting a second property line.
        // Its UNTIL is lowered to the kind of the DTSTART written above
        // (`recurrence::lower_rrule`); the stored rule keeps the kind
        // the client authored.
        let lowered = if event.start_spelling == Floating {
            rrule.clone()
        } else {
            crate::recurrence::lower_rrule(rrule, event.is_all_day, zone.as_ref())
        };
        let safe = lowered
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .collect::<String>();
        out.push_str("RRULE:");
        out.push_str(&safe);
        out.push_str("\r\n");
    }
    let named_zone = endpoint_zone(event, &event.start_spelling).zip(zone.as_ref());
    // Inclusions, then exclusions, each one line per date in the spelling
    // its DTSTART takes (a floating label bare, a zoned instant as the
    // TZID wall clock, a date as VALUE=DATE).
    for (prop, dates) in [
        ("RDATE", &event.recurrence_rdates),
        ("EXDATE", &event.recurrence_exdates),
    ] {
        for at in dates {
            if event.start_spelling == Floating && !event.is_all_day {
                write_line(out, prop, &at.strftime("%Y%m%dT%H%M%S").to_string());
            } else {
                out.push_str(&crate::recurrence::date_line(
                    prop,
                    *at,
                    event.is_all_day,
                    named_zone,
                ));
                out.push_str("\r\n");
            }
        }
    }
    if let Some(org) = event.organizer() {
        write_address_line(
            out,
            "ORGANIZER",
            org.dav_organizer.as_ref().unwrap_or(&org.address),
        );
    }
    for attendee in event.participants.iter().filter(|row| row.attends()) {
        write_attendee_line(out, attendee);
    }
    out.push_str(residue);
    for reminder in &event.reminders {
        write_valarm(out, reminder, owner_address);
    }
    out.push_str("END:VEVENT\r\n");
}

/// Emit a `DTSTART` / `DTEND` property.
///
/// - All-day: `NAME;VALUE=DATE:YYYYMMDD`. The stored `end` is already
///   the exclusive day-after per `EventTime`'s all-day contract, so the
///   date serializes verbatim (no decrement). This is the shape a
///   consumer needs to detect an all-day event (a `VALUE=DATE` DTSTART),
///   not a bare `X-MICROSOFT-CDO-ALLDAYEVENT` hint.
/// - Zoned timed: `NAME;TZID=<zone>:YYYYMMDDTHHMMSS`, the wall clock the
///   zone shows at the stored instant (no trailing `Z`), so the reader
///   resolves it against `<zone>` and expands a recurrence there.
/// - Plain timed: `NAME:YYYYMMDDTHHMMSSZ` (UTC).
fn write_datetime(out: &mut String, name: &str, event: &Event, dt: Timestamp) {
    if event.is_all_day {
        out.push_str(name);
        out.push_str(";VALUE=DATE:");
        out.push_str(&dt.strftime("%Y%m%d").to_string());
        out.push_str("\r\n");
        return;
    }
    let is_start = name == "DTSTART";
    let spelling = if is_start {
        &event.start_spelling
    } else {
        &event.end_spelling
    };
    let floating = if is_start {
        event.start_is_floating()
    } else {
        event.end_is_floating()
    };
    let zone_name = endpoint_zone(event, spelling).filter(|_| !floating);
    if let Some((tzid, zone)) = zone_name.and_then(|name| {
        crate::timeutil::resolve_zone(name, crate::timeutil::ZoneIds::Iana).map(|zone| (name, zone))
    }) {
        // An instant on the second side of a fold in this zone reads back
        // early by the fold: a TZID local time cannot name the side, and RFC
        // 5545 resolves it to the first. Accepted as a wire limitation,
        // not fixed by a UTC spelling: that would change the endpoint's
        // written zone (and a series' expansion frame), which the mock
        // keeps. See the CalDAV surface doc, "DST folds".
        // The gap clock belongs to DTSTART even if DTEND is the same instant.
        let civil = is_start
            .then_some(event.written_start)
            .flatten()
            .unwrap_or_else(|| crate::timeutil::instant_to_local(dt, &zone));
        out.push_str(name);
        out.push_str(";TZID=");
        out.push_str(&tzid_param(tzid));
        out.push(':');
        out.push_str(&civil.strftime("%Y%m%dT%H%M%S").to_string());
        out.push_str("\r\n");
    } else if floating {
        write_line(out, name, &dt.strftime("%Y%m%dT%H%M%S").to_string());
    } else {
        write_line(out, name, &format_dt(dt));
    }
}

fn endpoint_zone<'a>(event: &'a Event, spelling: &'a EndpointSpelling) -> Option<&'a str> {
    match spelling {
        Inherited => event.time_zone.as_deref(),
        Named(name) => Some(name),
        Utc | Floating => None,
    }
}

/// An inherited spelling can echo as an explicit one on the wire.
fn same_spelling(event: &Event, stored: &EndpointSpelling, incoming: &EndpointSpelling) -> bool {
    event.is_all_day
        || stored == incoming
        || match (stored, incoming) {
            (Inherited, Named(name)) => event.time_zone.as_deref() == Some(name),
            (Inherited, Utc) => event.time_zone.is_none(),
            _ => false,
        }
}

fn end_spelling_matches(event: &Event, incoming: &EndpointSpelling) -> bool {
    same_spelling(event, &event.end_spelling, incoming)
}

/// Frame a TZID parameter value. RFC 5545 param values carrying `:`,
/// `;`, or `,` must be double-quoted; CR/LF are stripped defensively so
/// an authored zone string cannot inject a second property line.
fn tzid_param(tz: &str) -> String {
    let clean: String = tz.chars().filter(|c| *c != '\r' && *c != '\n').collect();
    if clean.contains([':', ';', ',']) {
        format!("\"{clean}\"")
    } else {
        clean
    }
}

/// Emit a `VALARM` sub-component for a reminder. The consumer reads the
/// `TRIGGER` (default value type DURATION, relative to start; `RELATED=END`
/// for end-relative; `VALUE=DATE-TIME` or a bare UTC date-time for an
/// absolute trigger) and the optional `ACTION`.
/// An alarm a CalDAV PUT wrote is served as its stored lines, unfolded
/// like every line this emitter writes.
fn write_valarm(out: &mut String, reminder: &crate::fixture::Reminder, owner_address: &str) {
    out.push_str("BEGIN:VALARM\r\n");
    if let Some(lines) = &reminder.ical {
        for line in lines {
            out.push_str(line);
            out.push_str("\r\n");
        }
        out.push_str("END:VALARM\r\n");
        return;
    }
    let action = reminder.action.as_deref().unwrap_or("DISPLAY");
    write_line(out, "ACTION", action);
    // DISPLAY alarms require a DESCRIPTION per RFC 5545; emit a stable
    // one so a strict client accepts the component.
    if action.eq_ignore_ascii_case("DISPLAY") {
        write_line(out, "DESCRIPTION", "Reminder");
    } else if action.eq_ignore_ascii_case("EMAIL") {
        if let Some(email) = &reminder.email {
            write_line(out, "DESCRIPTION", &email.body);
            write_line(out, "SUMMARY", &email.subject);
            for recipient in &email.recipients {
                let address = crate::fixture::mailto_address(recipient);
                out.push_str(&format!("ATTENDEE:{address}\r\n"));
            }
        } else {
            // The JSCalendar email action addresses the user. Fixed text
            // lets a detached VEVENT inherit the alarm across title edits.
            write_line(out, "DESCRIPTION", "Reminder");
            write_line(out, "SUMMARY", "Reminder");
            out.push_str(&format!("ATTENDEE:{owner_address}\r\n"));
        }
    }
    let trigger = sanitize_line_value(&reminder.trigger);
    if reminder.absolute {
        out.push_str("TRIGGER;VALUE=DATE-TIME:");
        out.push_str(&trigger);
        out.push_str("\r\n");
    } else if reminder.related_end {
        out.push_str("TRIGGER;RELATED=END:");
        out.push_str(&trigger);
        out.push_str("\r\n");
    } else {
        write_line(out, "TRIGGER", &reminder.trigger);
    }
    out.push_str("END:VALARM\r\n");
}

/// A PUT echo of a synthesized alarm has raw lines only on the incoming side.
/// The served bytes are the same and the slot should keep inheriting.
fn same_served_alarms(
    left: &[crate::fixture::Reminder],
    right: &[crate::fixture::Reminder],
    owner_address: &str,
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            if left == right {
                return true;
            }
            let mut left_wire = String::new();
            let mut right_wire = String::new();
            write_valarm(&mut left_wire, left, owner_address);
            write_valarm(&mut right_wire, right, owner_address);
            left_wire == right_wire
        })
}

/// Strip CR/LF from a structured (non-TEXT) property value so an
/// authored value cannot inject a second property line. Used for
/// TRIGGER durations / date-times, which are not TEXT-escaped.
fn sanitize_line_value(value: &str) -> String {
    value.chars().filter(|c| *c != '\r' && *c != '\n').collect()
}

fn write_line(out: &mut String, name: &str, value: &str) {
    out.push_str(name);
    out.push(':');
    out.push_str(&escape_text(value));
    out.push_str("\r\n");
}

/// Encode a parameter value (RFC 5545 3.2 with RFC 6868 caret escapes):
/// `^` -> `^^`, `"` -> `^'`, a line break -> `^n`, and the value quoted
/// when it holds `:`, `;` or `,`, which would otherwise end the
/// parameter or the property name. Parameter values are not TEXT; the
/// TEXT backslash escapes would reach the client as literal bytes.
fn param_value(s: &str) -> String {
    let mut v = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '^' => v.push_str("^^"),
            '"' => v.push_str("^'"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                v.push_str("^n");
            }
            '\n' => v.push_str("^n"),
            _ => v.push(c),
        }
    }
    if v.contains([':', ';', ',']) {
        format!("\"{v}\"")
    } else {
        v
    }
}

/// Inverse of [`param_value`] for an unquoted value: RFC 6868 caret
/// escapes; an undefined one is kept as written.
fn unescape_param(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '^' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('^') => out.push('^'),
            Some('\'') => out.push('"'),
            Some('n' | 'N') => out.push('\n'),
            Some(other) => {
                out.push('^');
                out.push(other);
            }
            None => out.push('^'),
        }
    }
    out
}

fn write_address_line(out: &mut String, name: &str, addr: &CalendarAddress) {
    out.push_str(name);
    if let Some(n) = &addr.name {
        out.push_str(";CN=");
        out.push_str(&param_value(n));
    }
    out.push(':');
    out.push_str(&addr.dav_uri());
    out.push_str("\r\n");
}

/// Emit an `ATTENDEE` property. Same `CN` framing as
/// [`write_address_line`], plus a `PARTSTAT` parameter carrying the
/// attendee's RSVP participation status - the observable the CalDAV client's
/// CalDAV RSVP round-trip reads (it GETs the event, patches the self
/// attendee's PARTSTAT, and PUTs it back). Shape:
/// `ATTENDEE;CN=<name>;PARTSTAT=<status>:mailto:<email>`.
fn write_attendee_line(out: &mut String, attendee: &EventParticipant) {
    out.push_str("ATTENDEE");
    if let Some(n) = &attendee.address.name {
        out.push_str(";CN=");
        out.push_str(&param_value(n));
    }
    if attendee.dav_role() != "REQ-PARTICIPANT" {
        out.push_str(";ROLE=");
        out.push_str(attendee.dav_role());
    }
    if let Some(kind) = attendee.dav_kind() {
        out.push_str(";CUTYPE=");
        out.push_str(kind);
    }
    if let Some(expect_reply) = attendee.expect_reply {
        out.push_str(if expect_reply {
            ";RSVP=TRUE"
        } else {
            ";RSVP=FALSE"
        });
    }
    out.push_str(";PARTSTAT=");
    out.push_str(attendee.status.as_partstat());
    out.push(':');
    out.push_str(&attendee.address.dav_uri());
    out.push_str("\r\n");
}

/// Escape RFC 5545 TEXT values: backslash, semicolon, comma, and line
/// breaks. A CRLF pair and a lone CR are each one line break, emitted
/// as `\n` (dropping a lone CR would merge the two halves it
/// separated). Unescaped runs are copied as slices, so a value with
/// nothing to escape costs one copy. Long lines are emitted on a
/// single line; clients unfold either way.
fn escape_text(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut run = 0;
    let mut i = 0;
    while i < bytes.len() {
        let (rep, skip) = match bytes[i] {
            b'\\' => ("\\\\", 1),
            b';' => ("\\;", 1),
            b',' => ("\\,", 1),
            b'\n' => ("\\n", 1),
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => ("\\n", 2),
            b'\r' => ("\\n", 1),
            _ => {
                i += 1;
                continue;
            }
        };
        out.push_str(&s[run..i]);
        out.push_str(rep);
        i += skip;
        run = i;
    }
    out.push_str(&s[run..]);
    out
}

/// Inverse of `escape_text`. Used by the PUT path when reading the
/// VEVENT body the client sent, and by the calendar-query text filter.
/// An escape RFC 5545 does not define keeps its backslash, the way the
/// consuming client decodes it: the filter must read a value exactly as
/// the client's local search will, or a server-side prefilter could
/// drop a resource the client would have matched.
pub(crate) fn unescape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(';') => out.push(';'),
            Some(',') => out.push(','),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// One unfolded content line split into its parts (RFC 5545 3.1):
/// upper-cased name, `(NAME, value)` parameters with surrounding quotes
/// removed, and the raw value. The split is quote-aware: a `:` or `;`
/// inside a quoted parameter value (`CN="Ops: Europe"`) belongs to the
/// parameter, not to the line structure.
pub(crate) struct ContentLine<'a> {
    pub name: String,
    pub params: Vec<(String, &'a str)>,
    pub value: &'a str,
}

pub(crate) fn split_content_line(line: &str) -> Option<ContentLine<'_>> {
    let bytes = line.as_bytes();
    let mut quoted = false;
    let mut cuts = Vec::new();
    let mut colon = None;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b';' if !quoted => cuts.push(i),
            b':' if !quoted => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let name_end = cuts.first().copied().unwrap_or(colon);
    let mut params = Vec::new();
    for (k, &start) in cuts.iter().enumerate() {
        let end = cuts.get(k + 1).copied().unwrap_or(colon);
        let param = &line[start + 1..end];
        let (pname, pvalue) = param.split_once('=').unwrap_or((param, ""));
        let pvalue = pvalue
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(pvalue);
        params.push((pname.to_ascii_uppercase(), pvalue));
    }
    Some(ContentLine {
        name: line[..name_end].to_ascii_uppercase(),
        params,
        value: &line[colon + 1..],
    })
}

/// Whether a property's value is TEXT (RFC 5545 3.3.11), the only type
/// whose backslash escapes are decoded: an explicit `VALUE=` parameter
/// decides, else the property's default type. An `X-` property defaults
/// to TEXT. A CAL-ADDRESS (ATTENDEE, ORGANIZER), URI or date value is
/// read as written, the way the client reads it.
fn is_text_valued(cl: &ContentLine<'_>) -> bool {
    if let Some((_, value_type)) = cl.params.iter().find(|(p, _)| p == "VALUE") {
        return value_type.eq_ignore_ascii_case("TEXT");
    }
    matches!(
        cl.name.as_str(),
        "SUMMARY"
            | "DESCRIPTION"
            | "LOCATION"
            | "COMMENT"
            | "CATEGORIES"
            | "CONTACT"
            | "RESOURCES"
            | "RELATED-TO"
            | "UID"
            | "STATUS"
            | "CLASS"
            | "TRANSP"
    ) || cl.name.starts_with("X-")
}

/// Every top-level VEVENT of an iCalendar body, each as its own list of
/// `(NAME, value)` properties. Properties of a nested component (a
/// VALARM's DESCRIPTION) are not the event's and are left out; a
/// resource holding several VEVENTs (a raw multi-VEVENT override)
/// yields one list per VEVENT. TEXT values go through
/// [`unescape_text`]; any other value is kept as written.
pub(crate) fn vevent_properties(body: &str) -> Vec<Vec<(String, String)>> {
    let mut out = Vec::new();
    // Component stack below VCALENDAR; `Some` while inside a VEVENT
    // whose own (depth-1) properties are being collected.
    let mut depth = 0usize;
    let mut current: Option<Vec<(String, String)>> = None;
    for line in unfold_lines(body) {
        let Some(cl) = split_content_line(&line) else {
            continue;
        };
        match cl.name.as_str() {
            "BEGIN" => {
                depth += 1;
                if cl.value.eq_ignore_ascii_case("VEVENT") && current.is_none() {
                    current = Some(Vec::new());
                    depth = 1;
                }
            }
            "END" => {
                if current.is_some() {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        out.extend(current.take());
                    }
                }
            }
            _ => {
                if depth == 1
                    && let Some(props) = current.as_mut()
                {
                    let value = if is_text_valued(&cl) {
                        unescape_text(cl.value)
                    } else {
                        cl.value.to_string()
                    };
                    props.push((cl.name, value));
                }
            }
        }
    }
    out
}

/// Parsed fields from an inbound VEVENT, resolved to what the fixture
/// `Event` stores, plus the unmodelled lines for this component alone.
#[derive(Debug)]
pub(crate) struct ParsedEvent {
    pub residue: String,
    pub uid: Option<String>,
    pub recurrence_id: Option<RecurrenceId>,
    pub status: Option<EventStatus>,
    pub availability: Option<EventAvailability>,
    pub privacy: Option<EventPrivacy>,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub start: Timestamp,
    pub end: Timestamp,
    pub is_all_day: bool,
    /// The DTSTART `TZID`'s stored IANA name (`None`: UTC, floating or
    /// all-day).
    pub time_zone: Option<String>,
    /// The `DURATION` as written; `None` for a `DTEND` (or no end).
    pub duration: Option<crate::recurrence::Nominal>,
    /// The DTSTART wall clock when it resolved elsewhere (a gap).
    pub written_start: Option<jiff::civil::DateTime>,
    pub start_spelling: EndpointSpelling,
    pub end_spelling: EndpointSpelling,
    pub organizer: Option<CalendarAddress>,
    pub attendees: Vec<EventParticipant>,
    pub recurrence_rule: Option<String>,
    pub recurrence_exdates: Vec<Timestamp>,
    pub recurrence_rdates: Vec<Timestamp>,
    pub reminders: Vec<crate::fixture::Reminder>,
}

/// A DTSTART / DTEND value resolved against its own parameters.
struct DateTimeValue {
    at: Timestamp,
    kind: crate::recurrence::StartKind,
    /// The resolved `TZID` zone and its name, if written.
    zone: Option<jiff::tz::TimeZone>,
    tzid: Option<String>,
    /// The written `TZID` wall clock when it resolved elsewhere (a gap).
    written: Option<jiff::civil::DateTime>,
}

impl DateTimeValue {
    fn spelling(&self, is_all_day: bool) -> EndpointSpelling {
        if is_all_day {
            Inherited
        } else if let Some(tzid) = &self.tzid {
            Named(tzid.clone())
        } else if self.kind == crate::recurrence::StartKind::Floating {
            Floating
        } else {
            Utc
        }
    }

    /// The value's wall clock in its own zone, as written.
    fn civil(&self) -> jiff::civil::DateTime {
        self.written.unwrap_or_else(|| match &self.zone {
            Some(tz) => crate::timeutil::instant_to_local(self.at, tz),
            None => crate::timeutil::civil_utc(self.at),
        })
    }
}

/// Read a DTSTART / DTEND / RECURRENCE-ID style value: `VALUE=DATE` (or
/// a bare `YYYYMMDD`) is a date at midnight UTC; `TZID=<zone>` is that
/// zone's wall clock, the zone named by IANA or Windows id and read from
/// the bundled tzdb, so a VTIMEZONE the body carries is not consulted
/// (an unknown TZID is refused, defined in the body or not); a `Z`
/// value, or a strict RFC 3339 value with an offset some clients send,
/// is UTC; a floating value is kept as its civil label (its digits as a
/// UTC timestamp, kind `Floating`), which readers frame.
fn parse_date_time(name: &str, cl: &ContentLine<'_>) -> Result<DateTimeValue, String> {
    use crate::recurrence::StartKind;
    let value = cl.value.trim();
    let bad = || format!("{name} value {value:?} does not parse");
    let date_valued = cl
        .params
        .iter()
        .any(|(p, v)| p == "VALUE" && v.eq_ignore_ascii_case("DATE"));
    let plain = |at: Timestamp, kind: StartKind| DateTimeValue {
        at,
        kind,
        zone: None,
        tzid: None,
        written: None,
    };
    if date_valued || value.len() == 8 {
        let d = jiff::civil::Date::strptime("%Y%m%d", value).map_err(|_| bad())?;
        return Ok(plain(
            crate::timeutil::utc_midnight(d).ok_or_else(bad)?,
            StartKind::Date,
        ));
    }
    if let Some((_, z)) = cl.params.iter().find(|(p, _)| p == "TZID") {
        let tz = crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::IanaAndWindows)
            .ok_or_else(|| format!("{name} TZID {z:?} is not a known time zone"))?;
        let dt = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", value).map_err(|_| bad())?;
        let (at, written) = crate::timeutil::written_instant(dt, Some(&tz)).ok_or_else(bad)?;
        // Resolve Windows aliases before comparing endpoints, but keep
        // the named UTC form the client used (the resolver maps both to UTC).
        let name = match *z {
            "UTC" | "Etc/UTC" => *z,
            _ => tz.iana_name().unwrap_or(z),
        };
        let tzid = Some(name.to_string());
        return Ok(DateTimeValue {
            at,
            kind: StartKind::Utc,
            zone: Some(tz),
            tzid,
            written,
        });
    }
    if let Some(digits) = value.strip_suffix('Z')
        && let Ok(dt) = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", digits)
    {
        return Ok(plain(
            crate::timeutil::utc(dt).ok_or_else(bad)?,
            StartKind::Utc,
        ));
    }
    if let Ok(dt) = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", value) {
        return Ok(plain(
            crate::timeutil::utc(dt).ok_or_else(bad)?,
            StartKind::Floating,
        ));
    }
    let at = crate::timeutil::parse_wire_instant(value).map_err(|_| bad())?;
    Ok(plain(at, StartKind::Utc))
}

/// An RFC 5545 DURATION (`[+]P[nW][nD][T[nH][nM][nS]]`) as its nominal
/// days and exact seconds. Negative durations are refused: an event
/// ends at or after its start.
fn parse_ical_duration(s: &str) -> Option<(i64, i64)> {
    let s = s.trim();
    let s = s.strip_prefix('+').unwrap_or(s);
    let body = s.strip_prefix('P')?;
    let (date, time) = match body.split_once('T') {
        Some((d, t)) if !t.is_empty() => (d, t),
        Some(_) => return None,
        None => (body, ""),
    };
    let mut days = 0i64;
    let mut num = String::new();
    // RFC 5545 3.3.6 grammar: a week stands alone; otherwise days, then
    // `T` with hours [minutes [seconds]], minutes [seconds], or seconds.
    // `PT1H2H`, `PT5M1H`, `P1W1D` and `PT1H1S` are not durations, so no
    // value is silently summed. Ranks: W 1, D 2, H 3, M 4, S 5.
    let mut rank = 0u8;
    let mut advance = |next: u8| {
        let ok = next > rank && rank != 1 && !(rank == 3 && next == 5);
        rank = next;
        ok
    };
    for c in date.chars() {
        match c {
            '0'..='9' => num.push(c),
            'W' if advance(1) => {
                days = days.checked_add(num.parse::<i64>().ok()?.checked_mul(7)?)?;
            }
            'D' if advance(2) => days = days.checked_add(num.parse::<i64>().ok()?)?,
            _ => return None,
        }
        if !c.is_ascii_digit() {
            num.clear();
        }
    }
    let mut secs = 0i64;
    for c in time.chars() {
        let (unit, r) = match c {
            '0'..='9' => {
                num.push(c);
                continue;
            }
            'H' => (3600, 3),
            'M' => (60, 4),
            'S' => (1, 5),
            _ => return None,
        };
        if !advance(r) {
            return None;
        }
        secs = secs.checked_add(num.parse::<i64>().ok()?.checked_mul(unit)?)?;
        num.clear();
    }
    if !num.is_empty() || (date.is_empty() && time.is_empty()) {
        return None;
    }
    Some((days, secs))
}

/// A `DURATION` property value as the event stores it.
fn ical_nominal(s: &str) -> Option<crate::recurrence::Nominal> {
    let (days, secs) = parse_ical_duration(s)?;
    Some(crate::recurrence::Nominal {
        days,
        exact: jiff::SignedDuration::from_secs(secs),
    })
}

/// One content line kept past its source line: name, parameters, value.
type OwnedProperty = (String, Vec<(String, String)>, String);

/// One VALARM as a CalDAV PUT wrote it ([`crate::fixture::Reminder`]):
/// the content lines are stored whole (`Reminder::ical`) and served back
/// verbatim, so an alarm a client splices back from an authored body
/// passes whatever else it carries. The modelled fields JMAP projects are
/// derived from the one TRIGGER and the optional ACTION, so those two
/// must be unambiguous and well formed; nothing else is judged. RFC 5545
/// per-action completeness (DESCRIPTION on DISPLAY, ATTENDEE on EMAIL,
/// REPEAT with DURATION) is deliberately not enforced: clients write
/// TRIGGER-only alarms, and the mock stores what the client wrote.
fn parse_valarm(lines: &[(OwnedProperty, String)]) -> Result<crate::fixture::Reminder, String> {
    let mut action: Option<String> = None;
    let mut trigger: Option<(String, bool, bool)> = None;
    for ((name, params, value), _) in lines {
        let once = |set: bool| {
            if set {
                Err(format!("VALARM carries more than one {name}"))
            } else {
                Ok(())
            }
        };
        match name.as_str() {
            "ACTION" => {
                once(action.is_some())?;
                if !is_ical_token(value) {
                    return Err(format!("VALARM ACTION {value:?} is not an action name"));
                }
                action = Some(value.clone());
            }
            "TRIGGER" => {
                once(trigger.is_some())?;
                for (i, (p, _)) in params.iter().enumerate() {
                    if params[..i].iter().any(|(q, _)| q == p) {
                        return Err(format!("VALARM TRIGGER carries {p} twice"));
                    }
                }
                let param = |n: &str| params.iter().find(|(p, _)| p == n).map(|(_, v)| v.as_str());
                let absolute = match param("VALUE") {
                    None => false,
                    Some(v) if v.eq_ignore_ascii_case("DURATION") => false,
                    Some(v) if v.eq_ignore_ascii_case("DATE-TIME") => true,
                    Some(v) => {
                        return Err(format!(
                            "VALARM TRIGGER VALUE={v} is not DURATION or DATE-TIME"
                        ));
                    }
                };
                let related_end = match param("RELATED") {
                    None => false,
                    Some(r) if r.eq_ignore_ascii_case("START") => false,
                    Some(r) if r.eq_ignore_ascii_case("END") => true,
                    Some(r) => {
                        return Err(format!("VALARM TRIGGER RELATED={r} is not START or END"));
                    }
                };
                if absolute {
                    if param("RELATED").is_some() {
                        return Err("VALARM TRIGGER RELATED applies only to a duration".into());
                    }
                    let utc = value.strip_suffix('Z').is_some_and(|d| {
                        jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", d).is_ok()
                    });
                    if !utc {
                        return Err("an absolute VALARM TRIGGER must be a UTC date-time".into());
                    }
                } else {
                    let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
                    if !unsigned.starts_with('P') || parse_ical_duration(unsigned).is_none() {
                        return Err(format!("VALARM TRIGGER {value:?} is not a duration"));
                    }
                }
                trigger = Some((value.clone(), absolute, related_end));
            }
            _ => {}
        }
    }
    let (trigger, absolute, related_end) = trigger.ok_or("a VALARM needs a TRIGGER")?;
    Ok(crate::fixture::Reminder {
        trigger,
        absolute,
        related_end,
        action,
        email: None,
        ical: Some(lines.iter().map(|(_, raw)| raw.clone()).collect()),
    })
}

/// Whether every parameter of a content line carries `=` in its own
/// segment (the splitter reads `;NAME` alone as an empty value). Quote
/// aware, and stops at the colon that starts the value.
fn params_have_values(line: &str) -> bool {
    let mut quoted = false;
    let mut in_param = false;
    let mut has_eq = true;
    for b in line.bytes() {
        match b {
            b'"' => quoted = !quoted,
            b';' | b':' if !quoted => {
                if in_param && !has_eq {
                    return false;
                }
                if b == b':' {
                    return true;
                }
                in_param = true;
                has_eq = false;
            }
            b'=' if !quoted && in_param => has_eq = true,
            _ => {}
        }
    }
    true
}

/// An RFC 5545 `iana-token` / `x-name`: letters, digits and `-`.
fn is_ical_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
fn parse_vevent(body: &str) -> Result<ParsedEvent, String> {
    let ParsedResource {
        master, detached, ..
    } = parse_resource(body, super::Quirks::default())?;
    if !detached.is_empty() {
        return Err("expected a single master VEVENT".into());
    }
    Ok(master)
}

pub(super) struct ParsedResource {
    pub calendar: String,
    pub master: ParsedEvent,
    pub detached: Vec<ParsedEvent>,
}

/// Read one master and its detached VEVENTs from a calendar resource.
pub(super) fn parse_resource(body: &str, quirks: super::Quirks) -> Result<ParsedResource, String> {
    let mut calendar = String::new();
    let lines = checked_lines(body)?;
    let mut master = None;
    let mut detached = Vec::new();
    // Every open component, outermost first. Each END must close the
    // innermost one by name, and nothing may be left open.
    let mut stack: Vec<String> = Vec::new();
    // An open alarm's properties, each with its unfolded line as written.
    let mut alarm: Option<Vec<(OwnedProperty, String)>> = None;
    let mut props = Vec::new();
    let mut reminders = Vec::new();
    for line in &lines {
        let cl = split_content_line(line)
            .ok_or_else(|| format!("line {line:?} is not a content line"))?;
        if alarm.is_some() {
            if !is_ical_token(&cl.name) {
                return Err(format!("VALARM property name {:?} is malformed", cl.name));
            }
            if let Some((p, _)) = cl.params.iter().find(|(p, _)| !is_ical_token(p)) {
                return Err(format!("VALARM {} parameter {p:?} is malformed", cl.name));
            }
            if !params_have_values(line) {
                return Err(format!("VALARM {} has a parameter with no value", cl.name));
            }
        }
        fn inside(stack: &[String], name: &str) -> bool {
            stack.last().is_some_and(|c| c == name)
        }
        match cl.name.as_str() {
            "BEGIN" => {
                let component = cl.value.trim().to_ascii_uppercase();
                match (stack.last().map(String::as_str), component.as_str()) {
                    (None, "VCALENDAR") | (None | Some("VCALENDAR"), "VEVENT" | "VTIMEZONE") => {}
                    (Some("VTIMEZONE"), "STANDARD" | "DAYLIGHT") => {}
                    (Some("VEVENT"), "VALARM") => alarm = Some(Vec::new()),
                    _ => return Err(format!("unsupported or misplaced component {component}")),
                }
                stack.push(component);
            }
            "END" => {
                let component = cl.value.trim().to_ascii_uppercase();
                if stack.last() != Some(&component) {
                    return Err(format!(
                        "END:{component} does not close {}",
                        stack.last().map_or("anything", String::as_str)
                    ));
                }
                stack.pop();
                if component == "VALARM"
                    && inside(&stack, "VEVENT")
                    && let Some(a) = alarm.take()
                {
                    reminders.push(parse_valarm(&a)?);
                } else if component == "VEVENT" {
                    let event = parse_component(&props, std::mem::take(&mut reminders), quirks)?;
                    props.clear();
                    if event.recurrence_id.is_some() {
                        detached.push(event);
                    } else if master.replace(event).is_some() {
                        return Err("body contains more than one master VEVENT".into());
                    }
                }
            }
            _ if inside(&stack, "VEVENT") => props.push((cl, line.as_str())),
            _ if inside(&stack, "VALARM") => {
                let entry = (
                    cl.name,
                    cl.params
                        .into_iter()
                        .map(|(p, v)| (p, v.to_owned()))
                        .collect(),
                    cl.value.to_owned(),
                );
                alarm
                    .as_mut()
                    .expect("open VALARM")
                    .push((entry, line.clone()));
            }
            _ if inside(&stack, "VCALENDAR") => {
                if !quirks.drop_unmodelled_properties
                    && !matches!(cl.name.as_str(), "VERSION" | "PRODID")
                {
                    calendar.push_str(line);
                    calendar.push_str("\r\n");
                }
            }
            _ if stack.is_empty() => return Err(format!("{} outside a component", cl.name)),
            // VTIMEZONE observances are resolved through the bundled tzdb.
            _ => {}
        }
    }
    if let Some(open) = stack.last() {
        return Err(format!("BEGIN:{open} is never closed"));
    }
    Ok(ParsedResource {
        calendar,
        master: master.ok_or("body must contain a master VEVENT")?,
        detached,
    })
}

/// Reject parameters the structured VEVENT projection would discard.
/// Unmodelled properties keep their whole content line in residue.
fn check_event_params(cl: &ContentLine<'_>) -> Result<(), String> {
    let supported: &[&str] = match cl.name.as_str() {
        "DTSTART" | "DTEND" | "EXDATE" | "RDATE" => &["VALUE", "TZID"],
        "RECURRENCE-ID" => &["VALUE", "TZID", "RANGE"],
        "ORGANIZER" => &["CN"],
        "ATTENDEE" => &["CN", "PARTSTAT", "ROLE", "CUTYPE", "RSVP"],
        "UID" | "TRANSP" | "CLASS" | "STATUS" | "SUMMARY" | "DESCRIPTION" | "LOCATION"
        | "DURATION" | "RRULE" => &[],
        "X-MICROSOFT-CDO-ALLDAYEVENT" if cl.value.eq_ignore_ascii_case("TRUE") => &[],
        _ => return Ok(()),
    };
    for (name, _) in &cl.params {
        if !supported.contains(&name.as_str()) {
            return Err(format!(
                "VEVENT {} parameter {name} is not supported",
                cl.name
            ));
        }
    }
    Ok(())
}

fn parse_component(
    props: &[(ContentLine<'_>, &str)],
    reminders: Vec<crate::fixture::Reminder>,
    quirks: super::Quirks,
) -> Result<ParsedEvent, String> {
    let mut recurrence_id = None;
    let mut status = None;
    let mut availability = None;
    let mut privacy = None;
    let mut uid = None;
    let mut summary = None;
    let mut description = None;
    let mut location = None;
    let mut start = None;
    let mut end = None;
    let mut duration = None;
    let mut all_day_hint = false;
    let mut organizer = None;
    let mut attendees = Vec::new();
    let mut rrule = None;
    let mut exdates = Vec::new();
    let mut rdates = Vec::new();
    let mut residue = String::new();
    for (cl, line) in props {
        // checked_lines has already validated the syntax. Structured
        // parsers only consume parameters they understand.
        if !quirks.drop_unsupported_parameters {
            check_event_params(cl)?;
        }
        let value = cl.value;
        match cl.name.as_str() {
            "UID" => uid = Some(unescape_text(value)),
            "TRANSP" => {
                availability = Some(match value.to_ascii_uppercase().as_str() {
                    "TRANSPARENT" => EventAvailability::Free,
                    "OPAQUE" => EventAvailability::Busy,
                    _ => return Err("invalid VEVENT TRANSP".into()),
                });
            }
            "CLASS" => {
                privacy = Some(match value.to_ascii_uppercase().as_str() {
                    "PUBLIC" => EventPrivacy::Public,
                    "PRIVATE" => EventPrivacy::Private,
                    "CONFIDENTIAL" => EventPrivacy::Secret,
                    _ => return Err("invalid VEVENT CLASS".into()),
                });
            }
            "STATUS" => {
                status = Some(
                    EventStatus::parse(&value.to_ascii_lowercase())
                        .ok_or("invalid VEVENT STATUS")?,
                );
            }
            "SUMMARY" => summary = Some(unescape_text(value)),
            "DESCRIPTION" => description = Some(unescape_text(value)),
            "LOCATION" => location = Some(unescape_text(value)),
            "DTSTART" => start = Some(parse_date_time("DTSTART", cl)?),
            "DTEND" => end = Some(parse_date_time("DTEND", cl)?),
            "DURATION" => {
                duration = Some(
                    ical_nominal(value)
                        .ok_or_else(|| format!("DURATION {value:?} does not parse"))?,
                );
            }
            "ORGANIZER" => organizer = Some(parse_address_cl(cl)?),
            "ATTENDEE" => attendees.push(parse_attendee_cl(cl)?),
            "X-MICROSOFT-CDO-ALLDAYEVENT" if value.eq_ignore_ascii_case("TRUE") => {
                all_day_hint = true;
            }
            // RRULE values are not TEXT-escaped (see emit), so keep
            // the raw value. A client that round-trips through us
            // gets the same bytes back even for rules we don't
            // structurally model.
            "RRULE" => {
                if rrule.replace(value.to_owned()).is_some() {
                    return Err("VEVENT carries more than one RRULE".into());
                }
            }
            "EXDATE" => exdates.push(cl),
            "RDATE" => rdates.push(cl),
            // The model holds one rule, its inclusions and its exclusions;
            // an exclusion rule has no slot and would be lost on GET.
            "EXRULE" => {
                return Err("EXRULE is not stored by this server".into());
            }
            "RECURRENCE-ID" => {
                if recurrence_id.replace(parse_recurrence_id(cl)?).is_some() {
                    return Err("VEVENT has more than one RECURRENCE-ID".into());
                }
            }
            _ if quirks.drop_unmodelled_properties => {}
            _ => {
                residue.push_str(line);
                residue.push_str("\r\n");
            }
        }
    }
    let start = start.ok_or("VEVENT missing DTSTART")?;
    let is_all_day = start.kind == crate::recurrence::StartKind::Date || all_day_hint;
    let date_start = start.kind == crate::recurrence::StartKind::Date;
    // A DURATION is stored as written (`Event::duration`): its days are
    // nominal, counted from the WRITTEN start clock in its zone.
    let start_spelling = start.spelling(is_all_day);
    let end_spelling = match &end {
        Some(e) => e.spelling(is_all_day),
        None if duration.is_none() => start_spelling.clone(),
        None => Inherited,
    };
    let (end_at, duration) = match (end, duration) {
        (Some(_), Some(_)) => return Err("VEVENT carries both DTEND and DURATION".into()),
        // RFC 5545 3.8.2.2: DTEND has DTSTART's value type.
        (Some(e), None) if (e.kind == crate::recurrence::StartKind::Date) != date_start => {
            return Err("DTEND is not the value type of DTSTART".into());
        }
        (Some(e), None) => (e.at, None),
        (None, Some(d)) => {
            if date_start && !d.is_whole_days() {
                return Err("a DATE event's DURATION must be whole days".into());
            }
            let zone = start.zone.as_ref().filter(|_| !date_start);
            let end = d
                .end_from(start.at, start.civil(), zone)
                .ok_or("DURATION reaches out of range")?;
            (end, Some(d))
        }
        (None, None) if is_all_day => (
            start
                .at
                .checked_add(jiff::SignedDuration::from_hours(24))
                .map_err(|e| e.to_string())?,
            None,
        ),
        (None, None) => (start.at, None),
    };
    // A floating endpoint beside one with an instant has no order until a
    // reader frames it (a CalDAV client writes such a pair unchecked, and a
    // floating PUT is stored, never refused); two labels or two instants
    // compare as stored.
    let mixed = !is_all_day
        && duration.is_none()
        && (start_spelling == Floating) != (end_spelling == Floating);
    if !mixed && end_at < start.at {
        return Err("VEVENT ends before it starts".into());
    }
    if let Some(r) = &rrule {
        crate::recurrence::check_written_rule(r, start.kind)?;
    }
    let floating_start = !is_all_day && start_spelling == Floating;
    let read = |prop: &str, lines: &[&ContentLine<'_>]| {
        let mut out = Vec::new();
        for line in lines {
            out.extend(date_values(
                prop,
                &line.params,
                line.value,
                is_all_day,
                floating_start,
                start.zone.as_ref(),
            )?);
        }
        Ok::<_, String>(out)
    };
    let recurrence_exdates = read("EXDATE", &exdates)?;
    let mut recurrence_rdates = read("RDATE", &rdates)?;
    recurrence_rdates.sort_unstable();
    recurrence_rdates.dedup();
    // An exclusion with nothing to exclude from would be dropped on store
    // (a single event keeps none), so it is refused instead. A detached
    // VEVENT carries neither (refused in `apply_detached`), so only a
    // master is judged.
    if recurrence_id.is_none()
        && rrule.is_none()
        && recurrence_rdates.is_empty()
        && !recurrence_exdates.is_empty()
    {
        return Err("EXDATE needs an RRULE or RDATE to exclude from".into());
    }
    let time_zone = start
        .zone
        .as_ref()
        .filter(|_| !is_all_day)
        .and_then(crate::timeutil::stored_zone_name);
    Ok(ParsedEvent {
        residue,
        uid,
        recurrence_id,
        status,
        availability,
        privacy,
        summary,
        description,
        location,
        start: start.at,
        end: end_at,
        start_spelling,
        end_spelling,
        is_all_day,
        written_start: start.written.filter(|_| !is_all_day && time_zone.is_some()),
        time_zone,
        duration,
        organizer,
        attendees,
        recurrence_rule: rrule,
        recurrence_exdates,
        recurrence_rdates,
        reminders,
    })
}

/// The timing of one top-level VEVENT of a served (raw) body, as the
/// calendar-query time-range reads it.
#[derive(Debug, Clone)]
pub(crate) struct VeventTiming {
    pub start: Timestamp,
    pub end: Timestamp,
    pub all_day: bool,
    pub zone: Option<jiff::tz::TimeZone>,
    pub rrule: Option<String>,
    pub exdates: Vec<Timestamp>,
    /// RDATE inclusions (sorted, distinct), as `parse_component` stores them.
    pub rdates: Vec<Timestamp>,
    /// `Some` on an override: which occurrence of the master it replaces.
    pub recurrence_id: Option<RecurrenceId>,
    /// A written `DURATION` (see `Event::duration`).
    pub duration: Option<crate::recurrence::Nominal>,
    /// The DTSTART wall clock when it resolved elsewhere (a gap).
    pub written: Option<jiff::civil::DateTime>,
    /// DTSTART is floating (`start` a civil label).
    pub floating: bool,
    /// DTEND is floating (`end` a civil label; never with `duration`).
    pub end_floating: bool,
}

/// A `RECURRENCE-ID` value: a TZID reading (`Civil`) or a bare one
/// (`Floating`) claims the master occurrence by its civil key, a UTC one
/// by instant, a DATE by date label. A floating master's slots are
/// claimed by bare values only: a TZID or UTC key names an instant, and
/// a floating slot has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecurrenceId {
    Civil(jiff::civil::DateTime),
    Floating(jiff::civil::DateTime),
    Instant(Timestamp),
    Date(Timestamp),
}

impl RecurrenceId {
    /// The civil key this id claims a slot of a master that is
    /// `floating` (or zoned) by, if it claims one by civil key at all.
    pub(crate) fn civil_key(&self, floating: bool) -> Option<jiff::civil::DateTime> {
        match self {
            Self::Floating(c) => Some(*c),
            Self::Civil(c) if !floating => Some(*c),
            _ => None,
        }
    }
}

pub(crate) fn apply_detached(
    master: &mut Event,
    prior: Option<&Event>,
    detached: Vec<ParsedEvent>,
    owner_address: &str,
) -> Result<BTreeMap<Stamp, String>, String> {
    use crate::recurrence::{EventOverride, OverrideEnd, Series};
    let mut residue = BTreeMap::new();
    let series = Series::of(master).slots_only();
    let mut seen = BTreeSet::new();
    let mut overrides = BTreeMap::new();
    for edit in detached {
        if edit.uid.as_deref() != Some(master.id.as_str())
            || edit.is_all_day != master.is_all_day
            || edit.recurrence_rule.is_some()
            || !edit.recurrence_exdates.is_empty()
            || !edit.recurrence_rdates.is_empty()
            || edit.organizer.as_ref().is_some_and(|organizer| {
                master
                    .organizer()
                    .is_none_or(|owner| owner.address.key() != organizer.key())
            })
        {
            return Err("detached VEVENT must share the master's UID, time kind and organizer and carry no recurrence rule or exclusions".into());
        }
        if edit.is_all_day
            && [edit.start, edit.end]
                .iter()
                .any(|at| at.subsec_nanosecond() != 0 || at.as_second().rem_euclid(86_400) != 0)
        {
            return Err("all-day detached VEVENT times must be midnight labels".into());
        }
        if !series.recurs() {
            return Err("detached VEVENT requires a recurring master".into());
        }
        let id = edit.recurrence_id.ok_or("missing RECURRENCE-ID")?;
        let slot = match id {
            RecurrenceId::Instant(at) => series.slot_at(&Stamp::Utc(at)),
            RecurrenceId::Date(at) => {
                series.slot_at(&Stamp::Date(crate::timeutil::civil_utc(at).date()))
            }
            _ if master.is_all_day => None,
            _ => id
                .civil_key(series.floating)
                .and_then(|civil| series.slot_at_civil(civil)),
        }
        .filter(|slot| !slot.excluded)
        .ok_or("RECURRENCE-ID must name a generated, non-excluded slot")?;
        let stamp = slot.stamp();
        if !seen.insert(stamp) {
            return Err("two detached VEVENTs claim the same slot".into());
        }
        if !edit.residue.is_empty() {
            residue.insert(stamp, edit.residue);
        }
        let base = master.materialize(&slot);
        let previous = prior.and_then(|event| {
            let occurrence = Series::of(event).occurrence_at(&stamp)?;
            (!occurrence.excluded).then(|| event.materialize(&occurrence))
        });
        let stored = prior.and_then(|event| event.overrides.get(&stamp));
        let empty = EventOverride::default();
        let stored = stored.unwrap_or(&empty);
        let mut result = stored.clone();
        macro_rules! diff {
            ($field:ident, $incoming:expr) => {
                if !previous
                    .as_ref()
                    .is_some_and(|event| event.$field == $incoming)
                {
                    result.$field =
                        (stored.$field.is_some() || $incoming != base.$field).then_some($incoming);
                }
            };
        }
        let subject = edit.summary.unwrap_or_default();
        diff!(subject, subject);
        let status = edit.status.or(master.status);
        if !previous
            .as_ref()
            .is_some_and(|event| event.status == status)
        {
            result.status = (stored.status.is_some() || status != base.status)
                .then_some(status)
                .flatten();
        }
        let availability = edit
            .availability
            .map(|incoming| {
                EventAvailability::from_free(
                    incoming.is_free(),
                    previous
                        .as_ref()
                        .and_then(|event| event.availability)
                        .or(master.availability),
                )
            })
            .or(master.availability);
        if !previous
            .as_ref()
            .is_some_and(|event| event.availability == availability)
        {
            result.availability = (stored.availability.is_some()
                || availability != base.availability)
                .then_some(availability)
                .flatten();
        }
        if edit.privacy.is_some() && edit.privacy != master.privacy {
            return Err("a detached VEVENT cannot change its series' CLASS".into());
        }
        diff!(body_text, edit.description);
        diff!(location, edit.location);
        let prior_reminders = previous.as_ref().map(|event| event.reminders.as_slice());
        if !prior_reminders
            .is_some_and(|prior| same_served_alarms(prior, &edit.reminders, owner_address))
        {
            result.reminders = (stored.reminders.is_some()
                || !same_served_alarms(&base.reminders, &edit.reminders, owner_address))
            .then_some(edit.reminders);
        }
        let mut participants = crate::fixture::join_organizer(
            edit.attendees,
            edit.organizer
                .map(EventParticipant::organizer)
                .or_else(|| master.organizer().cloned()),
        );
        carry_participants(
            &mut participants,
            &previous.as_ref().unwrap_or(&base).participants,
        );
        if !previous
            .as_ref()
            .is_some_and(|event| same_dav_roster(&event.participants, &participants))
        {
            result.statuses.clear();
            let mut layout = participants.clone();
            for (row, old) in layout.iter_mut().zip(&base.participants) {
                row.status = old.status;
            }
            let mut identities = std::collections::BTreeSet::new();
            let unique = participants
                .iter()
                .all(|row| identities.insert(row.address.key()));
            if unique
                && stored.participants.is_none()
                && same_dav_roster(&layout, &base.participants)
            {
                result.participants = None;
                for (incoming, inherited) in participants.iter().zip(&base.participants) {
                    let key = incoming.address.key();
                    let carried = previous.as_ref().is_some_and(|event| {
                        event
                            .participants
                            .iter()
                            .any(|row| row.address.key() == key && row.status == incoming.status)
                    });
                    if stored.statuses.contains_key(&key)
                        || (!carried && incoming.status != inherited.status)
                    {
                        result.statuses.insert(key, incoming.status);
                    }
                }
            } else {
                result.participants = Some(participants);
            }
        }
        let edit_start_floating = edit.start_spelling == Floating;
        let written = edit
            .written_start
            .filter(|_| edit.time_zone == master.time_zone);
        let slot_clock = slot
            .civil
            .first()
            .copied()
            .filter(|c| *c != master.local(slot.start));
        if !previous.as_ref().is_some_and(|event| {
            event.start == edit.start
                && event.written_start == written
                && same_spelling(event, &event.start_spelling, &edit.start_spelling)
        }) {
            result.start = (stored.start.is_some()
                || (edit.start, written) != (slot.start, slot_clock)
                || !same_spelling(&base, &base.start_spelling, &edit.start_spelling))
            .then_some(edit.start);
            result.written_start = result.start.and(written);
            result.start_spelling = if result.start.is_some() {
                edit.start_spelling
            } else {
                Inherited
            };
        }
        let prior_end = result.end.take();
        let (_, inherited_end) = series.override_interval(&slot, &result);
        result.end = prior_end;
        if !previous.as_ref().is_some_and(|event| {
            event.end == edit.end
                && (stored.end.is_some() || event.start == edit.start)
                && match (&stored.end, edit.duration) {
                    (Some(OverrideEnd::Duration(old)), Some(new)) => *old == new,
                    (Some(OverrideEnd::Duration(_)), None) => false,
                    (_, None) => end_spelling_matches(event, &edit.end_spelling),
                    (_, Some(_)) => false,
                }
        }) {
            // A DURATION counts from the detached start in that start's
            // own frame: kept when the start is floating (the read frame)
            // or in the master zone; a start named in another zone pins
            // the end it reaches. On a mixed master every end is pinned:
            // an inherited one would last a frame-dependent span, which
            // no single served DTEND reproduces in every frame.
            result.end = match edit.duration {
                Some(duration) if edit.time_zone == master.time_zone || edit_start_floating => {
                    Some(OverrideEnd::Duration(duration))
                }
                _ if master.mixed_endpoints()
                    || stored.end.is_some()
                    || slot.end != edit.end
                    || inherited_end != Some(edit.end)
                    || !end_spelling_matches(&base, &edit.end_spelling) =>
                {
                    Some(OverrideEnd::Instant(edit.end, edit.end_spelling.clone()))
                }
                _ => None,
            };
        }
        if master.mixed_endpoints() && result.end.is_none() && !result.is_empty() {
            result.end = Some(match edit.duration {
                Some(duration) => OverrideEnd::Duration(duration),
                None => OverrideEnd::Instant(edit.end, edit.end_spelling),
            });
        }
        if !result.is_empty() {
            overrides.insert(stamp, result);
        }
    }
    master.overrides = overrides;
    let snapshot = master.clone();
    master.settle_overrides(&snapshot)?;
    Ok(residue)
}

/// One EXDATE or RDATE property's values for a master whose DTSTART is
/// `floating` or zoned in `zone`. A floating master's dates are civil
/// keys: bare values only, kept as labels; a `Z` or `TZID` value names an
/// instant no floating slot has, and is refused. A zoned master reads a
/// bare value as its own zone's wall clock (the frame its slots are
/// generated in, as a bare `RECURRENCE-ID` is read).
fn date_values(
    prop: &str,
    params: &[(String, &str)],
    value: &str,
    all_day: bool,
    floating: bool,
    zone: Option<&jiff::tz::TimeZone>,
) -> Result<Vec<Timestamp>, String> {
    if floating
        && (params.iter().any(|(p, _)| p == "TZID")
            || value.split(',').any(|v| v.trim().ends_with('Z')))
    {
        return Err(format!("a floating series takes floating {prop} values"));
    }
    let bare = zone.filter(|_| !floating && !all_day);
    crate::recurrence::parse_date_list(prop, params, value, all_day, bare)
}

fn parse_recurrence_id(cl: &ContentLine<'_>) -> Result<RecurrenceId, String> {
    use crate::recurrence::StartKind;
    if cl.params.iter().any(|(k, _)| k == "RANGE") {
        return Err("RECURRENCE-ID with RANGE is not supported".into());
    }
    let value = parse_date_time("RECURRENCE-ID", cl)?;
    Ok(match value.kind {
        StartKind::Date => RecurrenceId::Date(value.at),
        _ if cl.params.iter().any(|(k, _)| k == "TZID") => RecurrenceId::Civil(value.civil()),
        StartKind::Floating => RecurrenceId::Floating(crate::timeutil::civil_utc(value.at)),
        StartKind::Utc => RecurrenceId::Instant(value.at),
    })
}

impl VeventTiming {
    pub fn series(&self) -> crate::recurrence::Series<'_> {
        crate::recurrence::Series {
            start: self.start,
            end: self.end,
            all_day: self.all_day,
            zone: self.zone.clone(),
            rule: self.rrule.as_deref(),
            exdates: &self.exdates,
            rdates: &self.rdates,
            duration: self.duration,
            written: self.written,
            overrides: &crate::recurrence::NO_OVERRIDES,
            floating: self.floating,
            end_floating: self.end_floating,
            frame: None,
        }
    }

    /// This VEVENT's own `[start, end)` in `frame` (a detached override,
    /// timed by its own properties): each endpoint by its kind, a
    /// DURATION from the framed start, clamped to a point when the frame
    /// inverts it.
    pub fn own_interval(&self, frame: &jiff::tz::TimeZone) -> (Timestamp, Timestamp) {
        let label = |ts: Timestamp| {
            crate::timeutil::local_to_instant(crate::timeutil::civil_utc(ts), frame).unwrap_or(ts)
        };
        if self.all_day {
            return (self.start, self.end);
        }
        let start = if self.floating {
            label(self.start)
        } else {
            self.start
        };
        let end = match self.duration {
            Some(d) => {
                let civil = self.written.unwrap_or_else(|| match &self.zone {
                    Some(tz) => crate::timeutil::instant_to_local(self.start, tz),
                    None => crate::timeutil::civil_utc(self.start),
                });
                let zone = if self.floating {
                    Some(frame)
                } else {
                    self.zone.as_ref()
                };
                d.end_from(start, civil, zone).unwrap_or(start)
            }
            None if self.end_floating => label(self.end),
            None => self.end,
        };
        (start, end.max(start))
    }
}

/// Why [`vevent_timings`] cannot evaluate a body: it does not parse, or
/// it parses but uses a construct the evaluator does not model. The
/// caller falls back to the structured fields either way; the message
/// is kept for `Debug` output when a test or a reader asks why.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "the messages are diagnostic, read only through Debug"
)]
pub(crate) enum TimingError {
    Malformed(String),
    Unsupported(String),
}

/// Read every top-level VEVENT's timing from an iCalendar body, in
/// order (the order [`vevent_properties`] lists them). The evaluator
/// models one master (DTSTART, DTEND or DURATION, one RRULE, RDATEs,
/// EXDATEs) plus single-instance `RECURRENCE-ID` overrides; EXRULE, an
/// RDATE a PUT would refuse, a `RANGE` override, several RRULEs or
/// masters, and a rule the expander does not model (even beside an
/// RDATE) are [`TimingError::Unsupported`].
pub(crate) fn vevent_timings(body: &str) -> Result<Vec<VeventTiming>, TimingError> {
    use TimingError::{Malformed, Unsupported};
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut current: Option<Vec<OwnedProperty>> = None;
    for line in unfold_lines(body) {
        let line = line.trim_end_matches(['\r', '\n']);
        let Some(cl) = split_content_line(line) else {
            continue;
        };
        match cl.name.as_str() {
            "BEGIN" => {
                depth += 1;
                if cl.value.trim().eq_ignore_ascii_case("VEVENT") && current.is_none() {
                    current = Some(Vec::new());
                    depth = 1;
                }
            }
            "END" => {
                if current.is_some() {
                    depth = depth.saturating_sub(1);
                    if depth == 0
                        && let Some(props) = current.take()
                    {
                        out.push(timing_of(&props)?);
                    }
                }
            }
            _ => {
                if depth == 1
                    && let Some(props) = current.as_mut()
                {
                    props.push((
                        cl.name.clone(),
                        cl.params
                            .iter()
                            .map(|(p, v)| (p.clone(), (*v).to_string()))
                            .collect(),
                        cl.value.to_string(),
                    ));
                }
            }
        }
    }
    if out.is_empty() {
        return Err(Malformed("no VEVENT".into()));
    }
    if out.iter().filter(|t| t.recurrence_id.is_none()).count() > 1 {
        return Err(Unsupported("more than one master VEVENT".into()));
    }
    // A floating master's slots have no instant, so an override keyed by
    // one (UTC or TZID) claims nothing the evaluator can name.
    if out.iter().any(|t| t.recurrence_id.is_none() && t.floating)
        && out.iter().any(|t| {
            matches!(
                t.recurrence_id,
                Some(RecurrenceId::Civil(_) | RecurrenceId::Instant(_))
            )
        })
    {
        return Err(Unsupported(
            "a floating master's override keyed by an instant".into(),
        ));
    }
    return Ok(out);

    fn view(p: &OwnedProperty) -> ContentLine<'_> {
        ContentLine {
            name: p.0.clone(),
            params: p.1.iter().map(|(k, v)| (k.clone(), v.as_str())).collect(),
            value: &p.2,
        }
    }

    fn timing_of(props: &[OwnedProperty]) -> Result<VeventTiming, TimingError> {
        let mut start = None;
        let mut end = None;
        let mut duration = None;
        let mut rrule: Option<String> = None;
        let mut exdates = Vec::new();
        let mut rdate_props = Vec::new();
        let mut recurrence_id = None;
        for p in props {
            let cl = view(p);
            match p.0.as_str() {
                "DTSTART" => {
                    start = Some(parse_date_time("DTSTART", &cl).map_err(Malformed)?);
                }
                "DTEND" => end = Some(parse_date_time("DTEND", &cl).map_err(Malformed)?),
                "DURATION" => {
                    duration = Some(
                        ical_nominal(&p.2)
                            .ok_or_else(|| Malformed(format!("DURATION {:?}", p.2)))?,
                    );
                }
                "RRULE" => {
                    if rrule.is_some() {
                        return Err(Unsupported("more than one RRULE".into()));
                    }
                    rrule = Some(p.2.trim().to_string());
                }
                "EXDATE" => exdates.push(p),
                "RDATE" => rdate_props.push(p),
                "EXRULE" => return Err(Unsupported(p.0.clone())),
                "RECURRENCE-ID" => {
                    if cl.params.iter().any(|(k, _)| k == "RANGE") {
                        return Err(Unsupported("RECURRENCE-ID with RANGE".into()));
                    }
                    recurrence_id = Some(parse_recurrence_id(&cl).map_err(Malformed)?);
                }
                _ => {}
            }
        }
        let start = start.ok_or_else(|| Malformed("VEVENT missing DTSTART".into()))?;
        let all_day = start.kind == crate::recurrence::StartKind::Date;
        let floating = start.kind == crate::recurrence::StartKind::Floating;
        let end_floating = match (&end, &duration) {
            (Some(e), None) => e.kind == crate::recurrence::StartKind::Floating,
            (None, None) => floating,
            _ => false,
        };
        // The same end rule `parse_vevent` stores: a DURATION ends every
        // occurrence by itself, counted from the written start clock.
        let zone = start.zone.clone().filter(|_| !all_day);
        // The shapes `parse_vevent` refuses are malformed here too, so the
        // REPORT falls back to the structured fields rather than reading
        // a half-day DATE span as a zero-length one.
        let (end_at, duration) = match (end, duration) {
            (Some(e), None) if (e.kind == crate::recurrence::StartKind::Date) != all_day => {
                return Err(Malformed("DTEND is not the value type of DTSTART".into()));
            }
            (None, Some(d)) if all_day && !d.is_whole_days() => {
                return Err(Malformed(
                    "a DATE event's DURATION must be whole days".into(),
                ));
            }
            (Some(e), None) => (e.at, None),
            (None, Some(d)) => (
                d.end_from(start.at, start.civil(), zone.as_ref())
                    .ok_or_else(|| Malformed("DURATION out of range".into()))?,
                Some(d),
            ),
            (None, None) if all_day => (
                start
                    .at
                    .checked_add(jiff::SignedDuration::from_hours(24))
                    .map_err(|e| Malformed(e.to_string()))?,
                None,
            ),
            (None, None) => (start.at, None),
            (Some(_), Some(_)) => return Err(Malformed("DTEND and DURATION".into())),
        };
        // A mixed floating / zoned pair is ordered only by a frame (the
        // reader clamps an inverted one); the PUT stored it unchecked.
        if floating == end_floating && end_at < start.at {
            return Err(Malformed("VEVENT ends before it starts".into()));
        }
        if let Some(r) = &rrule {
            let parsed = crate::recurrence::ParsedRule::parse(r);
            if parsed.freq.is_none() || !parsed.unmodelled.is_empty() {
                return Err(Unsupported(format!("RRULE {r}")));
            }
        }
        let dates = |prop: &str, list: Vec<&OwnedProperty>| {
            let mut out = Vec::new();
            for p in list {
                let params: Vec<(String, &str)> =
                    p.1.iter().map(|(k, v)| (k.clone(), v.as_str())).collect();
                out.extend(
                    date_values(prop, &params, &p.2, all_day, floating, zone.as_ref())
                        .map_err(Unsupported)?,
                );
            }
            Ok::<_, TimingError>(out)
        };
        let ex = dates("EXDATE", exdates)?;
        let mut rdates = dates("RDATE", rdate_props)?;
        rdates.sort_unstable();
        rdates.dedup();
        // An override carries no schedule of its own; one that does is
        // not modelled (a PUT refuses it).
        if recurrence_id.is_some() && !rdates.is_empty() {
            return Err(Unsupported("RDATE on an override".into()));
        }
        // The stored-schedule checks a PUT applies (before DTSTART, fold
        // second side) make the body unsupported here, not misread.
        let probe = crate::recurrence::Series {
            start: start.at,
            end: start.at,
            all_day,
            zone: zone.clone(),
            rule: None,
            exdates: &[],
            rdates: &rdates,
            duration: None,
            written: None,
            overrides: &crate::recurrence::NO_OVERRIDES,
            floating,
            end_floating: false,
            frame: None,
        };
        crate::recurrence::check_series(&probe).map_err(Unsupported)?;
        Ok(VeventTiming {
            start: start.at,
            end: if floating == end_floating {
                end_at.max(start.at)
            } else {
                end_at
            },
            all_day,
            written: start.written.filter(|_| zone.is_some()),
            zone,
            rrule,
            exdates: ex,
            rdates,
            recurrence_id,
            duration,
            floating,
            end_floating,
        })
    }
}

/// The TZID of a `C:timezone` / `C:calendar-timezone` value (RFC 4791
/// 5.2.2): an iCalendar object holding exactly one VTIMEZONE and no
/// other component, the VTIMEZONE with exactly one TZID and at least one
/// STANDARD / DAYLIGHT observance, each observance closed by its own
/// name and carrying DTSTART, TZOFFSETFROM and TZOFFSETTO once (RFC 5545
/// 3.6.5). Lines are unfolded and names compared case-insensitively.
/// Checks shape only: the observances are never evaluated, the caller
/// resolves the TZID against the bundled tzdb. `None` when malformed.
pub(crate) fn vtimezone_tzid(text: &str) -> Option<String> {
    let lines = unfold_lines(text);
    let mut stack: Vec<String> = Vec::new();
    let mut vtimezones = 0;
    let mut tzid: Option<String> = None;
    let mut tzid_count = 0;
    let mut observances = 0;
    // Required properties seen in the open observance: DTSTART,
    // TZOFFSETFROM, TZOFFSETTO. A second one is refused on sight.
    let mut required = [false; 3];
    let see = |slot: usize, ok: bool, required: &mut [bool; 3]| {
        if !ok || required[slot] {
            return false;
        }
        required[slot] = true;
        true
    };
    let mut closed_calendar = false;
    for line in &lines {
        if closed_calendar {
            return None;
        }
        let cl = split_content_line(line)?;
        let value = cl.value.trim().to_ascii_uppercase();
        match cl.name.as_str() {
            "BEGIN" => {
                match (stack.len(), value.as_str()) {
                    (0, "VCALENDAR") => {}
                    (1, "VTIMEZONE") => vtimezones += 1,
                    (2, "STANDARD" | "DAYLIGHT") => {
                        observances += 1;
                        required = [false; 3];
                    }
                    _ => return None,
                }
                stack.push(value);
            }
            "END" => {
                if stack.pop()? != value {
                    return None;
                }
                if matches!(value.as_str(), "STANDARD" | "DAYLIGHT") && required != [true; 3] {
                    return None;
                }
                closed_calendar = stack.is_empty();
            }
            name => match (stack.last().map(String::as_str), name) {
                (Some("VTIMEZONE"), "TZID") => {
                    tzid_count += 1;
                    tzid = Some(cl.value.trim().to_string());
                }
                (Some("STANDARD" | "DAYLIGHT"), "DTSTART") => {
                    if !see(0, is_local_date_time(cl.value.trim()), &mut required) {
                        return None;
                    }
                }
                (Some("STANDARD" | "DAYLIGHT"), "TZOFFSETFROM") => {
                    if !see(1, is_utc_offset(cl.value.trim()), &mut required) {
                        return None;
                    }
                }
                (Some("STANDARD" | "DAYLIGHT"), "TZOFFSETTO") => {
                    if !see(2, is_utc_offset(cl.value.trim()), &mut required) {
                        return None;
                    }
                }
                (None, _) => return None,
                _ => {}
            },
        }
    }
    let tzid = tzid.filter(|t| !t.is_empty())?;
    (closed_calendar && vtimezones == 1 && tzid_count == 1 && observances > 0).then_some(tzid)
}

/// An observance DTSTART: a local DATE-TIME `YYYYMMDDTHHMMSS` naming a
/// real calendar date and clock (RFC 5545 3.6.5 requires local time, so
/// no `Z`).
fn is_local_date_time(v: &str) -> bool {
    let b = v.as_bytes();
    if b.len() != 15
        || b[8] != b'T'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
    {
        return false;
    }
    let num = |r: std::ops::Range<usize>| v[r].parse::<i16>().ok();
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) = (
        num(0..4),
        num(4..6),
        num(6..8),
        num(9..11),
        num(11..13),
        num(13..15),
    ) else {
        return false;
    };
    let date_ok = i8::try_from(mo)
        .ok()
        .zip(i8::try_from(d).ok())
        .is_some_and(|(mo, d)| jiff::civil::Date::new(y, mo, d).is_ok());
    date_ok && h < 24 && mi < 60 && s < 61
}

/// A UTC-OFFSET value (RFC 5545 3.3.14): `+` or `-`, then `HHMM` and
/// optional `SS`, with `-0000` forbidden.
fn is_utc_offset(v: &str) -> bool {
    let (sign, digits) = v.split_at(v.len().min(1));
    if !matches!(sign, "+" | "-")
        || !matches!(digits.len(), 4 | 6)
        || !digits.bytes().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    let part = |i: usize| digits[i..i + 2].parse::<u8>().unwrap_or(99);
    let ok = part(0) < 24 && part(2) < 60 && (digits.len() == 4 || part(4) < 60);
    ok && !(sign == "-" && digits.bytes().all(|c| c == b'0'))
}

/// The line grammar a stored body must meet (PUT ingress; the raw-body
/// REPORT reader stays lenient). Nothing malformed can be stored or
/// skipped, so a malformed line anywhere refuses the body: an empty
/// physical line other than the one a final line break leaves, a
/// continuation with no line before it, and any logical line that is not
/// `NAME *(;PARAM=VALUE *(,VALUE)) : value` with token names, each value
/// a closed quoted string or unquoted text, and no parameter on BEGIN /
/// END.
fn checked_lines(body: &str) -> Result<Vec<String>, String> {
    let physical: Vec<&str> = body.split('\n').collect();
    let last = physical.len().saturating_sub(1);
    let mut have_line = false;
    for (i, line) in physical.iter().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err("control character in content line".into());
        }
        if line.is_empty() {
            if i == last {
                continue;
            }
            return Err("the body holds an empty line".into());
        }
        if line.starts_with([' ', '\t']) {
            if !have_line {
                return Err("a continuation line follows no content line".into());
            }
            continue;
        }
        have_line = true;
    }
    let lines = unfold_lines(body);
    for line in &lines {
        check_content_line(line).map_err(|why| format!("line {line:?} {why}"))?;
    }
    Ok(lines)
}

/// One logical line against the content-line grammar (see
/// [`checked_lines`]).
pub(crate) fn check_content_line(line: &str) -> Result<(), &'static str> {
    let name_end = line.find([';', ':']).ok_or("is not a content line")?;
    let name = &line[..name_end];
    if !is_ical_token(name) {
        return Err("has a malformed property name");
    }
    let mut rest = &line[name_end..];
    while let Some(param) = rest.strip_prefix(';') {
        if matches!(name.to_ascii_uppercase().as_str(), "BEGIN" | "END") {
            return Err("puts a parameter on BEGIN or END");
        }
        let eq = param.find('=').ok_or("has a parameter with no value")?;
        if !is_ical_token(&param[..eq]) {
            return Err("has a malformed parameter name");
        }
        rest = &param[eq + 1..];
        loop {
            if let Some(quoted) = rest.strip_prefix('"') {
                let close = quoted.find('"').ok_or("has an unclosed quoted value")?;
                rest = &quoted[close + 1..];
            } else {
                let end = rest
                    .find(['"', ';', ':', ','])
                    .ok_or("is not a content line")?;
                if rest[end..].starts_with('"') {
                    return Err("has a quote inside an unquoted value");
                }
                rest = &rest[end..];
            }
            match rest.strip_prefix(',') {
                Some(next) => rest = next,
                None => break,
            }
        }
        if !rest.starts_with([';', ':']) {
            return Err("has text after a quoted parameter value");
        }
    }
    if !rest.starts_with(':') {
        return Err("is not a content line");
    }
    Ok(())
}

/// Unfold RFC 5545 line continuations: a line starting with a
/// space or tab is a continuation of the previous line. Returns
/// owned strings since the unfold may need to concatenate.
fn unfold_lines(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in body.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if matches!(line.chars().next(), Some(' ' | '\t'))
            && let Some(last) = out.last_mut()
        {
            last.push_str(&line[1..]);
            continue;
        }
        out.push(line.to_string());
    }
    out
}

fn parse_address_cl(cl: &ContentLine<'_>) -> Result<CalendarAddress, String> {
    let name = cl
        .params
        .iter()
        .find(|(p, v)| p == "CN" && !v.is_empty())
        .map(|(_, v)| unescape_param(v));
    CalendarAddress::from_dav(cl.value, name)
        .ok_or_else(|| format!("{} has an invalid calendar address", cl.name))
}

/// Parse an `ATTENDEE` line into an [`EventParticipant`]: the address
/// (via [`parse_address_cl`]) plus the `PARTSTAT` parameter carrying the
/// RSVP status (`NEEDS-ACTION` / `ACCEPTED` / `DECLINED` /
/// `TENTATIVE`). An absent / unrecognised PARTSTAT defaults to
/// needs-action. This is the read half of the CalDAV RSVP round trip;
/// a PUT with the self attendee's PARTSTAT patched lands here.
fn parse_attendee_cl(cl: &ContentLine<'_>) -> Result<EventParticipant, String> {
    let address = parse_address_cl(cl)?;
    let status = cl
        .params
        .iter()
        .filter(|(p, _)| p == "PARTSTAT")
        .find_map(|(_, v)| ParticipationStatus::parse(v))
        .unwrap_or_default();
    let mut row = EventParticipant {
        status,
        ..EventParticipant::new(address)
    };
    for (param, value) in &cl.params {
        let value = value.to_ascii_uppercase();
        match param.as_str() {
            "ROLE" => {
                let role = match value.as_str() {
                    "CHAIR" => "chair",
                    "OPT-PARTICIPANT" => "optional",
                    "NON-PARTICIPANT" => "informational",
                    _ => "attendee",
                };
                row.roles = std::collections::BTreeSet::from([role.to_owned()]);
            }
            "CUTYPE" => {
                row.kind = match value.as_str() {
                    "INDIVIDUAL" => Some("individual"),
                    "GROUP" => Some("group"),
                    "RESOURCE" => Some("resource"),
                    "ROOM" => Some("location"),
                    _ => None,
                }
                .map(str::to_owned);
            }
            "RSVP" if value == "TRUE" || value == "FALSE" => {
                row.expect_reply = Some(value == "TRUE");
            }
            _ => {}
        }
    }
    Ok(row)
}

/// Treat a canonical address read back through CalDAV as the same row,
/// including when the organizer and attendee had separate wire spellings.
fn same_dav_roster(left: &[EventParticipant], right: &[EventParticipant]) -> bool {
    let same_address = |left: &CalendarAddress, right: &CalendarAddress| {
        left.name == right.name && left.dav_uri() == right.dav_uri()
    };
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.owner == right.owner
                && left.roles == right.roles
                && left.kind == right.kind
                && left.expect_reply == right.expect_reply
                && left.status == right.status
                && same_address(&left.address, &right.address)
                && (!left.owner
                    || same_address(
                        left.dav_organizer.as_ref().unwrap_or(&left.address),
                        right.dav_organizer.as_ref().unwrap_or(&right.address),
                    ))
        })
}

pub(super) fn carry_participants(incoming: &mut [EventParticipant], prior: &[EventParticipant]) {
    let keys: Vec<_> = incoming.iter().map(|row| row.address.key()).collect();
    for (row, key) in incoming.iter_mut().zip(&keys) {
        let mut matches = prior.iter().filter(|old| old.address.key() == *key);
        let Some(old) = matches.next().filter(|_| matches.next().is_none()) else {
            continue;
        };
        if keys.iter().filter(|other| *other == key).count() != 1 {
            continue;
        }
        if row.attends() == old.attends() && row.dav_role() == old.dav_role() {
            row.roles.clone_from(&old.roles);
        }
        if row.dav_kind() == old.dav_kind() {
            row.kind.clone_from(&old.kind);
        }
        if row.owner && !row.attends() && old.owner {
            row.status = old.status;
            row.expect_reply = old.expect_reply;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dt(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
        crate::timeutil::ymd_hms(y, mo, d, h, mi, s).unwrap()
    }

    fn base_event() -> Event {
        Event {
            id: "ev".into(),
            account_id: "acct".into(),
            calendar_id: "cal".into(),
            status: None,
            availability: None,
            privacy: None,
            subject: "Sync".into(),
            body_preview: None,
            body_text: None,
            start: dt(2026, 6, 2, 12, 0, 0),
            end: dt(2026, 6, 2, 13, 0, 0),
            location: None,
            participants: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            recurrence_rdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
            overrides: Default::default(),
            duration: None,
            start_spelling: Default::default(),
            end_spelling: Default::default(),
            written_start: None,
        }
    }

    #[test]
    fn tzid_event_emits_tzid_wall_clock_not_utc() {
        let event = Event {
            time_zone: Some("Europe/Oslo".into()),
            // The base event's 12:00Z / 13:00Z, moved to the instants
            // 12:00 / 13:00 Oslo (CEST, UTC+2) name: stored times are
            // instants, the TZID line renders their wall clock.
            start: dt(2026, 6, 2, 10, 0, 0),
            end: dt(2026, 6, 2, 11, 0, 0),
            ..base_event()
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        assert!(
            ical.contains("DTSTART;TZID=Europe/Oslo:20260602T120000\r\n"),
            "{ical}"
        );
        assert!(
            ical.contains("DTEND;TZID=Europe/Oslo:20260602T130000\r\n"),
            "{ical}"
        );
        assert!(!ical.contains("DTSTART:20260602T120000Z"), "{ical}");
    }

    #[test]
    fn all_day_event_emits_value_date_with_exclusive_end() {
        let event = Event {
            start: dt(2026, 6, 2, 0, 0, 0),
            end: dt(2026, 6, 3, 0, 0, 0),
            is_all_day: true,
            ..base_event()
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        assert!(ical.contains("DTSTART;VALUE=DATE:20260602\r\n"), "{ical}");
        assert!(ical.contains("DTEND;VALUE=DATE:20260603\r\n"), "{ical}");
        // Round-trips back to all-day via the value-length inference.
        let parsed = parse_vevent(&ical).expect("parse");
        assert!(parsed.is_all_day);
        assert_eq!(parsed.start, dt(2026, 6, 2, 0, 0, 0));
        assert_eq!(parsed.end, dt(2026, 6, 3, 0, 0, 0));
    }

    fn vevent(lines: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ev-1\r\n{lines}END:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    }

    #[test]
    fn put_body_keeps_its_zone_and_alarms() {
        // The zoned GET bytes a client edits and PUTs back.
        let event = Event {
            time_zone: Some("Europe/Oslo".into()),
            recurrence_rule: Some("FREQ=WEEKLY;UNTIL=20260630".into()),
            recurrence_exdates: vec![dt(2026, 6, 9, 10, 0, 0)],
            recurrence_rdates: vec![],
            reminders: vec![
                crate::fixture::Reminder {
                    trigger: "-PT15M".into(),
                    absolute: false,
                    related_end: false,
                    action: None,
                    email: None,
                    ical: None,
                },
                crate::fixture::Reminder {
                    trigger: "-PT5M".into(),
                    absolute: false,
                    related_end: true,
                    action: Some("EMAIL".into()),
                    email: None,
                    ical: None,
                },
            ],
            ..base_event()
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        assert!(
            ical.contains("EXDATE;TZID=Europe/Oslo:20260609T120000\r\n"),
            "{ical}"
        );
        // A DATE UNTIL lowers to the last second of that Oslo day.
        assert!(ical.contains("UNTIL=20260630T215959Z"), "{ical}");
        let parsed = parse_vevent(&ical).expect("parse");
        assert_eq!(parsed.time_zone.as_deref(), Some("Europe/Oslo"));
        assert_eq!(parsed.start, event.start);
        assert_eq!(parsed.end, event.end);
        assert_eq!(parsed.recurrence_exdates, event.recurrence_exdates);
        assert_eq!(parsed.reminders.len(), 2);
        assert_eq!(parsed.reminders[0].trigger, "-PT15M");
        assert!(parsed.reminders[1].related_end);
    }

    #[test]
    fn put_body_reads_windows_tzid_and_duration() {
        let body =
            vevent("DTSTART;TZID=W. Europe Standard Time:20260328T120000\r\nDURATION:P1D\r\n");
        let parsed = parse_vevent(&body).expect("parse");
        assert_eq!(parsed.time_zone.as_deref(), Some("Europe/Berlin"));
        // 12:00 CET to 12:00 CEST the next day: one nominal day is 23 hours.
        assert_eq!(parsed.start, dt(2026, 3, 28, 11, 0, 0));
        assert_eq!(parsed.end, dt(2026, 3, 29, 10, 0, 0));
        // No end at all: zero for a DATE-TIME start, one day for a DATE.
        let parsed = parse_vevent(&vevent("DTSTART:20260101T090000Z\r\n")).expect("parse");
        assert_eq!(parsed.end, parsed.start);
        let parsed = parse_vevent(&vevent("DTSTART;VALUE=DATE:20260101\r\n")).expect("parse");
        assert_eq!(parsed.end, dt(2026, 1, 2, 0, 0, 0));
    }

    #[test]
    fn put_body_refusals() {
        for lines in [
            "DTSTART;TZID=Mars/Olympus:20260101T090000\r\n",
            "DTSTART:20260101T090000Z\r\nRRULE:FREQ=DAILY;UNTIL=20260110\r\n",
            "DTSTART:20260101T090000Z\r\nEXDATE;VALUE=DATE:20260102\r\n",
            "DTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\nDURATION:PT1H\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER;VALUE=DATE-TIME:20260101T080000\r\nEND:VALARM\r\n",
            // The fields JMAP projects must be unambiguous, and every
            // stored line a content line.
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nACTION:AUDIO\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nACTION:DIS PLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nnot a line\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nX FOO:1\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER;VALUE=DURATION;VALUE=DURATION:-PT5M\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:PT1H2H\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:PT5M1H\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-+PT5M\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nX-FOO;BROKEN:1\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nDURATION:PT1H1H\r\n",
            "DTSTART:20260101T090000Z\r\nDURATION:P1W1D\r\n",
            "DTSTART:20260101T090000Z\r\nDURATION:PT1H1S\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nX-FOO;BROKEN:v;BROKEN=1\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nX-FOO;A=\"x;y\";BROKEN:v\r\nEND:VALARM\r\n",
            // Mismatched and missing component ends, nesting in an alarm.
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:BOGUS\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nBEGIN:X-INNER\r\nEND:X-INNER\r\nEND:VALARM\r\n",
            // Duplicate singletons and unknown trigger parameters.
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nTRIGGER:-PT9M\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER;VALUE=BOGUS:-PT5M\r\nEND:VALARM\r\n",
            "DTSTART:20260101T090000Z\r\nBEGIN:VALARM\r\nTRIGGER;RELATED=END;RELATED=START:-PT5M\r\nEND:VALARM\r\n",
            "DTSTART;VALUE=DATE:20260101\r\nRRULE:FREQ=DAILY\r\nEXDATE;VALUE=DATE;TZID=Europe/Oslo:20260102\r\n",
            // Value kinds that disagree with the start.
            "DTSTART;VALUE=DATE:20260101\r\nDTEND:20260102T000000Z\r\n",
            "DTSTART;VALUE=DATE:20260101\r\nDURATION:PT12H\r\n",
            "DTSTART;VALUE=DATE:20260101\r\nRRULE:FREQ=DAILY\r\nEXDATE:20260102T000000Z\r\n",
            "DTSTART;VALUE=DATE:20260101\r\nRRULE:FREQ=DAILY\r\nEXDATE;VALUE=DATE-TIME:20260102\r\n",
        ] {
            assert!(parse_vevent(&vevent(lines)).is_err(), "{lines}");
        }
        // A VEVENT nested in another component is not the event.
        let nested = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nBEGIN:VEVENT\r\nDTSTART:20260101T090000Z\r\nEND:VEVENT\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n";
        assert!(parse_vevent(nested).is_err());
        // A sibling VTIMEZONE with its own nested observances is fine.
        let sibling = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Oslo\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:ev-1\r\nDTSTART;TZID=Europe/Oslo:20260101T090000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_vevent(sibling).expect("parse");
        assert_eq!(parsed.start, dt(2026, 1, 1, 8, 0, 0));
        // A VALARM's DESCRIPTION is not the event's.
        let parsed = parse_vevent(&vevent(
            "DTSTART:20260101T090000Z\r\nDESCRIPTION:Event\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:Reminder\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n",
        ))
        .expect("parse");
        assert_eq!(parsed.description.as_deref(), Some("Event"));
    }

    /// What a client puts in an alarm beyond the trigger and action is
    /// stored and served back line for line (unfolded), a bare
    /// TRIGGER-only alarm included, so the served body PUTs back to the
    /// same alarms; the JMAP fields are derived from it.
    #[test]
    fn alarm_content_is_stored_and_served_verbatim() {
        let alarms = "BEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n\
             BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION;LANGUAGE=fr:Ring\\, ring\r\n\
             TRIGGER;RELATED=END;X-FOO=1:PT10M\r\nREPEAT:2\r\nDURATION:PT5M\r\n\
             X-LONG:abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmn\r\n opqrstuvwxyz\r\n\
             END:VALARM\r\n";
        let parsed =
            parse_vevent(&vevent(&format!("DTSTART:20260101T090000Z\r\n{alarms}"))).expect("parse");
        assert_eq!(parsed.reminders.len(), 2);
        assert!(parsed.reminders[1].related_end);
        assert_eq!(parsed.reminders[1].trigger, "PT10M");
        let event = Event {
            reminders: parsed.reminders.clone(),
            ..base_event()
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        assert!(
            ical.contains("BEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n"),
            "{ical}"
        );
        assert!(
            ical.contains(
                "DESCRIPTION;LANGUAGE=fr:Ring\\, ring\r\nTRIGGER;RELATED=END;X-FOO=1:PT10M\r\n\
                 REPEAT:2\r\nDURATION:PT5M\r\nX-LONG:abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz\r\n"
            ),
            "{ical}"
        );
        let again = parse_vevent(&ical).expect("served bytes parse");
        assert_eq!(again.reminders, parsed.reminders);
    }

    #[test]
    fn reminders_emit_valarm_components() {
        let event = Event {
            reminders: vec![
                crate::fixture::Reminder {
                    trigger: "-PT15M".into(),
                    absolute: false,
                    related_end: false,
                    action: None,
                    email: None,
                    ical: None,
                },
                crate::fixture::Reminder {
                    trigger: "-PT5M".into(),
                    absolute: false,
                    related_end: true,
                    action: Some("EMAIL".into()),
                    email: None,
                    ical: None,
                },
                crate::fixture::Reminder {
                    trigger: "20260602T113000Z".into(),
                    absolute: true,
                    related_end: false,
                    action: Some("DISPLAY".into()),
                    email: None,
                    ical: None,
                },
            ],
            ..base_event()
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        assert_eq!(ical.matches("BEGIN:VALARM").count(), 3, "{ical}");
        assert!(ical.contains("TRIGGER:-PT15M\r\n"), "{ical}");
        assert!(ical.contains("TRIGGER;RELATED=END:-PT5M\r\n"), "{ical}");
        assert!(ical.contains("ACTION:EMAIL\r\n"), "{ical}");
        assert!(
            ical.contains("TRIGGER;VALUE=DATE-TIME:20260602T113000Z\r\n"),
            "{ical}"
        );
    }

    #[test]
    fn round_trip_minimal_event() {
        let event = Event {
            id: "ev-1".into(),
            account_id: "acct".into(),
            calendar_id: "cal".into(),
            status: None,
            availability: None,
            privacy: None,
            subject: "Standup".into(),
            body_preview: None,
            body_text: Some("Daily; 15 minutes".into()),
            start: dt(2026, 1, 15, 9, 0, 0),
            end: dt(2026, 1, 15, 9, 15, 0),
            location: Some("Room A".into()),
            participants: vec![
                EventParticipant::organizer(
                    CalendarAddress::from_mailbox("alice@example.com".into(), Some("Alice".into()))
                        .unwrap(),
                ),
                EventParticipant::new(
                    CalendarAddress::from_mailbox("bob@example.com".into(), None).unwrap(),
                ),
            ],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            recurrence_rdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
            overrides: Default::default(),
            duration: None,
            start_spelling: Default::default(),
            end_spelling: Default::default(),
            written_start: None,
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        let parsed = parse_vevent(&ical).expect("parse");
        assert_eq!(parsed.uid.as_deref(), Some("ev-1"));
        assert_eq!(parsed.summary.as_deref(), Some("Standup"));
        assert_eq!(parsed.description.as_deref(), Some("Daily; 15 minutes"));
        assert_eq!(parsed.location.as_deref(), Some("Room A"));
        assert_eq!(parsed.start, dt(2026, 1, 15, 9, 0, 0));
        assert_eq!(parsed.end, dt(2026, 1, 15, 9, 15, 0));
        let org = parsed.organizer.as_ref().expect("organizer");
        assert_eq!(org.mailbox(), Some("alice@example.com"));
        assert_eq!(org.name.as_deref(), Some("Alice"));
        assert_eq!(parsed.attendees.len(), 1);
        assert_eq!(
            parsed.attendees[0].address.mailbox(),
            Some("bob@example.com")
        );
    }

    #[test]
    fn vevent_properties_scope_to_each_top_level_vevent() {
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:One\\, two\r\nBEGIN:VALARM\r\nDESCRIPTION:alarm only\r\nEND:VALARM\r\nLOCATION:Hall\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nSUMMARY:Second\r\nATTENDEE;CN=\"Ops: Europe\":mailto:ops@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let vevents = vevent_properties(body);
        assert_eq!(vevents.len(), 2);
        let names = |v: &[(String, String)]| v.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        assert_eq!(names(&vevents[0]), ["SUMMARY", "LOCATION"], "VALARM leaked");
        assert_eq!(vevents[0][0].1, "One, two");
        assert_eq!(
            vevents[1][1],
            (
                "ATTENDEE".to_string(),
                "mailto:ops@example.test".to_string()
            )
        );
        // Only TEXT values are unescaped; a CAL-ADDRESS is read as written.
        let raw =
            "BEGIN:VEVENT\r\nATTENDEE:mailto:a\\,b@example.test\r\nX-NOTE:a\\,b\r\nEND:VEVENT\r\n";
        assert_eq!(vevent_properties(raw)[0][0].1, "mailto:a\\,b@example.test");
        assert_eq!(vevent_properties(raw)[0][1].1, "a,b");
    }

    #[test]
    fn text_escapes_match_the_client_codec() {
        // A lone CR is a line break, not dropped; a CRLF pair is one.
        assert_eq!(escape_text("a\rb\r\nc\nd"), "a\\nb\\nc\\nd");
        assert_eq!(escape_text("plain"), "plain");
        assert_eq!(escape_text("x;y,z\\"), "x\\;y\\,z\\\\");
        // An undefined escape keeps its backslash.
        assert_eq!(unescape_text("Plan\\q \\, \\N"), "Plan\\q , \n");
    }

    #[test]
    fn semicolons_in_summary_are_escaped_and_round_trip() {
        let event = Event {
            id: "ev".into(),
            account_id: "acct".into(),
            calendar_id: "cal".into(),
            status: None,
            availability: None,
            privacy: None,
            subject: "Q1; budget review".into(),
            body_preview: None,
            body_text: None,
            start: dt(2026, 2, 1, 14, 0, 0),
            end: dt(2026, 2, 1, 15, 0, 0),
            location: None,
            participants: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            recurrence_rdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
            overrides: Default::default(),
            duration: None,
            start_spelling: Default::default(),
            end_spelling: Default::default(),
            written_start: None,
        };
        let ical = event_to_ical(&event, "mailto:owner@example.test", &Residue::default());
        assert!(ical.contains("Q1\\; budget review"));
        let parsed = parse_vevent(&ical).expect("parse");
        assert_eq!(parsed.summary.as_deref(), Some("Q1; budget review"));
    }

    #[test]
    fn organizer_mailto_prefix_strip_is_case_insensitive() {
        // Apple Calendar emits MAILTO: uppercase; lowercase clients
        // emit mailto:. Both must produce email = "alice@example.com"
        // (without the prefix), so a round-trip doesn't surface
        // mailto:MAILTO:alice@example.com.
        for mailto in ["mailto:", "MAILTO:", "MailTo:"] {
            let body = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-1\r\nSUMMARY:X\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nORGANIZER:{mailto}alice@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            );
            let parsed = parse_vevent(&body).expect("parse");
            let org = parsed.organizer.expect("organizer");
            assert_eq!(
                org.mailbox(),
                Some("alice@example.com"),
                "{mailto} prefix not stripped"
            );
        }
    }

    #[test]
    fn calendar_address_put_accepts_absolute_uris_and_legacy_mailboxes() {
        for property in ["ORGANIZER", "ATTENDEE"] {
            let body = vevent(&format!(
                "DTSTART:20260101T090000Z\r\n{property}:urn:uuid:example\r\n"
            ));
            let parsed = parse_vevent(&body).unwrap();
            let address = if property == "ORGANIZER" {
                parsed.organizer.unwrap()
            } else {
                parsed.attendees[0].address.clone()
            };
            assert_eq!(address.uri(), "urn:uuid:example");
            assert_eq!(address.mailbox(), None);
        }
        let body = vevent("DTSTART:20260101T090000Z\r\nATTENDEE:abcdefé@example.test\r\n");
        let parsed = parse_vevent(&body).unwrap();
        assert_eq!(
            parsed.attendees[0].address.mailbox(),
            Some("abcdefé@example.test")
        );
    }

    #[test]
    fn parse_vevent_rejects_multi_vevent_body() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
                    BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:X\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\n\
                    BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Y\r\nDTSTART:20260115T100000Z\r\nDTEND:20260115T110000Z\r\nEND:VEVENT\r\n\
                    END:VCALENDAR\r\n";
        let err = parse_vevent(body).unwrap_err();
        assert!(
            err.contains("more than one master VEVENT"),
            "wrong error: {err}"
        );
    }

    #[test]
    fn parse_vevent_rejects_empty_body() {
        let err = parse_vevent("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").unwrap_err();
        assert!(
            err.contains("must contain a master VEVENT"),
            "wrong error: {err}"
        );
    }

    #[test]
    fn calendar_addresses_cannot_inject_content_lines() {
        assert!(
            CalendarAddress::from_mailbox("evil@x\r\nDESCRIPTION:injected".into(), None).is_none()
        );
        assert!(CalendarAddress::from_uri("urn:x\r\nDESCRIPTION:injected", None).is_none());
    }
}
