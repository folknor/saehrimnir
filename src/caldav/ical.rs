//! iCalendar (RFC 5545) projection + parsing for CalDAV.
//!
//! Emits the VCALENDAR / VEVENT shape the CalDAV client reads: `UID`,
//! `SUMMARY`, `DESCRIPTION`, `LOCATION`, `DTSTART`, `DTEND`, `RRULE`,
//! `EXDATE`, `ORGANIZER`, `ATTENDEE`, plus a `VALARM` per fixture
//! reminder. Parses the PUT body back (alarms and attachments are not
//! read), and reads content lines for the calendar-query text filter.

use jiff::Timestamp;

use crate::fixture::{Address, Event, EventAttendee, ParticipationStatus};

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

/// Project an [`Event`] into a single-VEVENT VCALENDAR text body.
pub(crate) fn event_to_ical(event: &Event) -> String {
    let mut out = String::new();
    out.push_str("BEGIN:VCALENDAR\r\n");
    out.push_str("VERSION:2.0\r\n");
    out.push_str("PRODID:-//saehrimnir//mock CalDAV//EN\r\n");
    out.push_str("BEGIN:VEVENT\r\n");
    write_line(&mut out, "UID", &event.id);
    write_line(&mut out, "SUMMARY", &event.subject);
    if let Some(desc) = &event.body_text {
        write_line(&mut out, "DESCRIPTION", desc);
    }
    if let Some(loc) = &event.location {
        write_line(&mut out, "LOCATION", loc);
    }
    write_datetime(&mut out, "DTSTART", event, event.start);
    write_datetime(&mut out, "DTEND", event, event.end);
    if let Some(rrule) = &event.recurrence_rule {
        // RRULE values are emitted unescaped: RFC 5545 §3.3.10 says
        // the value is a structured RECUR (semicolon-separated
        // pairs), not TEXT. Escaping `;` here would corrupt the
        // wire form. Sanitize CR/LF to keep an authored rule from
        // injecting a second property line.
        let safe = rrule
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .collect::<String>();
        out.push_str("RRULE:");
        out.push_str(&safe);
        out.push_str("\r\n");
    }
    for ex in &event.recurrence_exdates {
        write_line(&mut out, "EXDATE", &format_dt(*ex));
    }
    if let Some(org) = &event.organizer {
        write_address_line(&mut out, "ORGANIZER", org);
    }
    for attendee in &event.attendees {
        write_attendee_line(&mut out, attendee);
    }
    for reminder in &event.reminders {
        write_valarm(&mut out, reminder);
    }
    out.push_str("END:VEVENT\r\n");
    out.push_str("END:VCALENDAR\r\n");
    out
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
    } else if let (Some(tz), Some(_)) = (event.time_zone.as_deref(), event.zone()) {
        out.push_str(name);
        out.push_str(";TZID=");
        out.push_str(&tzid_param(tz));
        out.push(':');
        out.push_str(&event.local(dt).strftime("%Y%m%dT%H%M%S").to_string());
        out.push_str("\r\n");
    } else {
        write_line(out, name, &format_dt(dt));
    }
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
fn write_valarm(out: &mut String, reminder: &crate::fixture::Reminder) {
    out.push_str("BEGIN:VALARM\r\n");
    let action = reminder.action.as_deref().unwrap_or("DISPLAY");
    write_line(out, "ACTION", action);
    // DISPLAY alarms require a DESCRIPTION per RFC 5545; emit a stable
    // one so a strict client accepts the component.
    if action.eq_ignore_ascii_case("DISPLAY") {
        write_line(out, "DESCRIPTION", "Reminder");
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

fn write_address_line(out: &mut String, name: &str, addr: &Address) {
    out.push_str(name);
    if let Some(n) = &addr.name {
        out.push_str(";CN=");
        out.push_str(&param_value(n));
    }
    out.push_str(":mailto:");
    out.push_str(&sanitize_address(&addr.email));
    out.push_str("\r\n");
}

/// Emit an `ATTENDEE` property. Same `CN` framing as
/// [`write_address_line`], plus a `PARTSTAT` parameter carrying the
/// attendee's RSVP participation status - the observable bifrost's
/// CalDAV RSVP round-trip reads (it GETs the event, patches the self
/// attendee's PARTSTAT, and PUTs it back). Shape:
/// `ATTENDEE;CN=<name>;PARTSTAT=<status>:mailto:<email>`.
fn write_attendee_line(out: &mut String, attendee: &EventAttendee) {
    out.push_str("ATTENDEE");
    if let Some(n) = &attendee.address.name {
        out.push_str(";CN=");
        out.push_str(&param_value(n));
    }
    out.push_str(";PARTSTAT=");
    out.push_str(attendee.status.as_partstat());
    out.push_str(":mailto:");
    out.push_str(&sanitize_address(&attendee.address.email));
    out.push_str("\r\n");
}

/// Strip CR/LF/control bytes from an address before it lands in an
/// iCal property line. Real email addresses (per RFC 5321) cannot
/// contain those characters, but a hostile fixture could embed
/// `\r\nDESCRIPTION:injected` and inject a new property line into
/// every CalDAV GET / REPORT. Defensive sanitisation here keeps the
/// emit path infallible without forcing every caller to validate.
fn sanitize_address(email: &str) -> String {
    email
        .chars()
        .filter(|c| !c.is_control() && *c != '\r' && *c != '\n')
        .collect()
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

/// Parsed fields from an inbound VEVENT. Anything we don't care
/// about gets dropped; the v0 fixture doesn't carry alarms or
/// per-event timezones.
#[derive(Debug, Default)]
pub(crate) struct ParsedEvent {
    pub uid: Option<String>,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub is_all_day: bool,
    pub organizer: Option<Address>,
    pub attendees: Vec<EventAttendee>,
    pub recurrence_rule: Option<String>,
    pub recurrence_exdates: Vec<Timestamp>,
}

/// Parse a VCALENDAR body, returning the first VEVENT's fields.
/// Returns `Err` if no VEVENT is present, or if more than one is
/// present. v0 only models one event per body; silently dropping
/// the second VEVENT would let a hostile / broken client supply
/// two with different UIDs and we'd take whichever the parser saw
/// first - particularly bad given the URL/UID divergence concern
/// where the URL says one id but the body could ship another.
pub(crate) fn parse_vevent(body: &str) -> Result<ParsedEvent, &'static str> {
    let mut in_event = false;
    let mut parsed = ParsedEvent::default();
    let mut found = 0usize;
    for raw_line in unfold_lines(body) {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line == "BEGIN:VEVENT" {
            found += 1;
            if found > 1 {
                return Err("body contains multiple VEVENTs; v0 accepts at most one");
            }
            in_event = true;
            continue;
        }
        if line == "END:VEVENT" {
            in_event = false;
            // Don't break: keep scanning so a second BEGIN:VEVENT
            // later in the body trips the multi-VEVENT guard above.
            continue;
        }
        if !in_event {
            continue;
        }
        let (name, value) = match split_property(line) {
            Some(nv) => nv,
            None => continue,
        };
        match name.as_str() {
            "UID" => parsed.uid = Some(unescape_text(value)),
            "SUMMARY" => parsed.summary = Some(unescape_text(value)),
            "DESCRIPTION" => parsed.description = Some(unescape_text(value)),
            "LOCATION" => parsed.location = Some(unescape_text(value)),
            "DTSTART" => {
                parsed.start = parse_dt(value);
                // A date-only DTSTART (`YYYYMMDD`, emitted under
                // `VALUE=DATE`) marks the event all-day. The param is
                // dropped by `split_property`, so infer from the value
                // length rather than the `VALUE=DATE` parameter.
                if value.trim().len() == 8 {
                    parsed.is_all_day = true;
                }
            }
            "DTEND" => parsed.end = parse_dt(value),
            "ORGANIZER" => parsed.organizer = parse_address(line),
            "ATTENDEE" => {
                if let Some(a) = parse_attendee_line(line) {
                    parsed.attendees.push(a);
                }
            }
            "X-MICROSOFT-CDO-ALLDAYEVENT" if value.eq_ignore_ascii_case("TRUE") => {
                parsed.is_all_day = true;
            }
            // RRULE values are not TEXT-escaped (see emit), so keep
            // the raw value. A client that round-trips through us
            // gets the same bytes back even for rules we don't
            // structurally model.
            "RRULE" => parsed.recurrence_rule = Some(value.to_string()),
            "EXDATE" => {
                // RFC 5545 lets a single EXDATE line carry a
                // comma-separated list of dates. Split and parse
                // each independently; unparseable entries are
                // dropped (a strict server would reject; v0 is
                // permissive to avoid masking client bugs as 400s).
                for part in value.split(',') {
                    if let Some(dt) = parse_dt(part.trim()) {
                        parsed.recurrence_exdates.push(dt);
                    }
                }
            }
            _ => {}
        }
    }
    if found == 0 {
        Err("body must contain a VEVENT")
    } else {
        Ok(parsed)
    }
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

/// Split `NAME[;PARAM=VAL...]:VALUE`. Returns `(name, value)`. The
/// parameter portion is dropped here - the only callers that need
/// it (`parse_address`) handle the full line themselves.
fn split_property(line: &str) -> Option<(String, &str)> {
    let cl = split_content_line(line)?;
    Some((cl.name, cl.value))
}

/// Parse an `ORGANIZER` / `ATTENDEE` line: `NAME[;CN="..."]:mailto:address`.
/// `mailto:` strip is case-insensitive: RFC 5545 examples and Apple
/// Calendar emit `MAILTO:` uppercase, lowercase clients emit
/// `mailto:`, both must round-trip without leaving the prefix
/// embedded in `address.email`.
fn parse_address(line: &str) -> Option<Address> {
    let cl = split_content_line(line)?;
    let email = strip_mailto_prefix(cl.value).to_string();
    let name = cl
        .params
        .iter()
        .find(|(p, v)| p == "CN" && !v.is_empty())
        .map(|(_, v)| unescape_param(v));
    Some(Address { email, name })
}

/// Parse an `ATTENDEE` line into an [`EventAttendee`]: the address
/// (via [`parse_address`]) plus the `PARTSTAT` parameter carrying the
/// RSVP status (`NEEDS-ACTION` / `ACCEPTED` / `DECLINED` /
/// `TENTATIVE`). An absent / unrecognised PARTSTAT defaults to
/// needs-action. This is the read half of the CalDAV RSVP round trip;
/// a PUT with the self attendee's PARTSTAT patched lands here.
fn parse_attendee_line(line: &str) -> Option<EventAttendee> {
    let address = parse_address(line)?;
    let cl = split_content_line(line)?;
    let status = cl
        .params
        .iter()
        .filter(|(p, _)| p == "PARTSTAT")
        .find_map(|(_, v)| ParticipationStatus::parse(v))
        .unwrap_or_default();
    Some(EventAttendee { address, status })
}

/// Case-insensitive `mailto:` prefix strip. Apple Calendar emits
/// `MAILTO:` uppercase per the RFC 5545 examples; lowercase clients
/// emit `mailto:`. Both must produce the same `address.email` so a
/// PUT round-trip doesn't surface `mailto:MAILTO:bob@x` (the
/// re-emit unconditionally adds the lowercase prefix).
fn strip_mailto_prefix(value: &str) -> &str {
    if value.len() >= 7 && value[..7].eq_ignore_ascii_case("mailto:") {
        &value[7..]
    } else {
        value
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
            subject: "Sync".into(),
            body_preview: None,
            body_text: None,
            start: dt(2026, 6, 2, 12, 0, 0),
            end: dt(2026, 6, 2, 13, 0, 0),
            location: None,
            organizer: None,
            attendees: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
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
        let ical = event_to_ical(&event);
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
        let ical = event_to_ical(&event);
        assert!(ical.contains("DTSTART;VALUE=DATE:20260602\r\n"), "{ical}");
        assert!(ical.contains("DTEND;VALUE=DATE:20260603\r\n"), "{ical}");
        // Round-trips back to all-day via the value-length inference.
        let parsed = parse_vevent(&ical).expect("parse");
        assert!(parsed.is_all_day);
        assert_eq!(parsed.start, Some(dt(2026, 6, 2, 0, 0, 0)));
        assert_eq!(parsed.end, Some(dt(2026, 6, 3, 0, 0, 0)));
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
                },
                crate::fixture::Reminder {
                    trigger: "-PT5M".into(),
                    absolute: false,
                    related_end: true,
                    action: Some("EMAIL".into()),
                },
                crate::fixture::Reminder {
                    trigger: "20260602T113000Z".into(),
                    absolute: true,
                    related_end: false,
                    action: Some("DISPLAY".into()),
                },
            ],
            ..base_event()
        };
        let ical = event_to_ical(&event);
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
            subject: "Standup".into(),
            body_preview: None,
            body_text: Some("Daily; 15 minutes".into()),
            start: dt(2026, 1, 15, 9, 0, 0),
            end: dt(2026, 1, 15, 9, 15, 0),
            location: Some("Room A".into()),
            organizer: Some(Address {
                email: "alice@example.com".into(),
                name: Some("Alice".into()),
            }),
            attendees: vec![EventAttendee::new(Address {
                email: "bob@example.com".into(),
                name: None,
            })],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
        };
        let ical = event_to_ical(&event);
        let parsed = parse_vevent(&ical).expect("parse");
        assert_eq!(parsed.uid.as_deref(), Some("ev-1"));
        assert_eq!(parsed.summary.as_deref(), Some("Standup"));
        assert_eq!(parsed.description.as_deref(), Some("Daily; 15 minutes"));
        assert_eq!(parsed.location.as_deref(), Some("Room A"));
        assert_eq!(parsed.start, Some(dt(2026, 1, 15, 9, 0, 0)));
        assert_eq!(parsed.end, Some(dt(2026, 1, 15, 9, 15, 0)));
        let org = parsed.organizer.as_ref().expect("organizer");
        assert_eq!(org.email, "alice@example.com");
        assert_eq!(org.name.as_deref(), Some("Alice"));
        assert_eq!(parsed.attendees.len(), 1);
        assert_eq!(parsed.attendees[0].email(), "bob@example.com");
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
            subject: "Q1; budget review".into(),
            body_preview: None,
            body_text: None,
            start: dt(2026, 2, 1, 14, 0, 0),
            end: dt(2026, 2, 1, 15, 0, 0),
            location: None,
            organizer: None,
            attendees: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
        };
        let ical = event_to_ical(&event);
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
                org.email, "alice@example.com",
                "{mailto} prefix not stripped"
            );
        }
    }

    #[test]
    fn parse_vevent_rejects_multi_vevent_body() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
                    BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:X\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\n\
                    BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Y\r\nDTSTART:20260115T100000Z\r\nDTEND:20260115T110000Z\r\nEND:VEVENT\r\n\
                    END:VCALENDAR\r\n";
        let err = parse_vevent(body).unwrap_err();
        assert!(err.contains("multiple VEVENT"), "wrong error: {err}");
    }

    #[test]
    fn parse_vevent_rejects_empty_body() {
        let err = parse_vevent("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").unwrap_err();
        assert!(err.contains("must contain a VEVENT"), "wrong error: {err}");
    }

    #[test]
    fn address_email_with_crlf_is_sanitised_no_property_injection() {
        // A hostile email value containing \r\n followed by a fake
        // iCal property would, without sanitisation, inject a new
        // line into every CalDAV GET. Sanitisation strips CR/LF/
        // control bytes; the result is the original email with the
        // dangerous bytes removed (no escaping, since email
        // addresses per RFC 5321 cannot contain those characters
        // legitimately).
        let event = Event {
            id: "ev".into(),
            account_id: "acct".into(),
            calendar_id: "cal".into(),
            subject: "x".into(),
            body_preview: None,
            body_text: None,
            start: dt(2026, 2, 1, 14, 0, 0),
            end: dt(2026, 2, 1, 15, 0, 0),
            location: None,
            organizer: Some(Address {
                email: "evil@x\r\nDESCRIPTION:injected".into(),
                name: None,
            }),
            attendees: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            time_zone: None,
            reminders: vec![],
            raw_ical: None,
        };
        let ical = event_to_ical(&event);
        // The injected payload is concatenated into the ORGANIZER
        // line as a single contiguous value (which a parser will
        // reject as a malformed address) rather than appearing on
        // its own line. The defence is "no new line emitted", not
        // "the malformed address is hidden".
        let line_starts_with_description = ical
            .split("\r\n")
            .any(|l| l.starts_with("DESCRIPTION:injected"));
        assert!(
            !line_starts_with_description,
            "DESCRIPTION:injected appeared as its own property line: {ical}"
        );
        let organizer_line = ical
            .split("\r\n")
            .find(|l| l.starts_with("ORGANIZER"))
            .expect("ORGANIZER line");
        assert!(!organizer_line.contains('\r'));
        assert!(!organizer_line.contains('\n'));
        assert_eq!(
            organizer_line,
            "ORGANIZER:mailto:evil@xDESCRIPTION:injected"
        );
    }
}
