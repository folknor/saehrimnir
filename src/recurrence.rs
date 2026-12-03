//! Recurrence-rule parsing + cross-protocol translators.
//!
//! The fixture authors recurrence as a raw RRULE string (RFC 5545
//! `RRULE` value, without the leading `RRULE:` prefix - e.g.
//! `"FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=10"`). CalDAV and Google
//! Calendar v3 carry that string verbatim on the wire; JMAP
//! (JSCalendar) and Microsoft Graph want structured shapes, so we
//! parse the RRULE into a [`ParsedRule`] and project each layer
//! accordingly.
//!
//! Scope of the parser is limited to what ratatoskr's recurrence
//! sync code actually exercises: FREQ (DAILY/WEEKLY/MONTHLY/YEARLY),
//! INTERVAL, COUNT, UNTIL, BYDAY, BYMONTHDAY, BYMONTH. Anything else
//! (BYSETPOS, BYHOUR, BYMINUTE, BYWEEKNO, WKST, ...) is parsed but
//! silently dropped from the structured translations; the raw
//! string keeps the data on CalDAV / gcal so a fixture can still
//! author them for those paths. Stage 2 of CalDAV recurrence (when
//! a fixture forces it) extends the structured translators.

use jiff::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl Frequency {
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "DAILY" => Some(Self::Daily),
            "WEEKLY" => Some(Self::Weekly),
            "MONTHLY" => Some(Self::Monthly),
            "YEARLY" => Some(Self::Yearly),
            _ => None,
        }
    }

    pub fn jscalendar(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
        }
    }

    /// RRULE token: uppercase ASCII, e.g. `"WEEKLY"`. Inverse of
    /// [`Self::parse`], used by [`format_rrule`].
    pub fn rrule_token(self) -> &'static str {
        match self {
            Self::Daily => "DAILY",
            Self::Weekly => "WEEKLY",
            Self::Monthly => "MONTHLY",
            Self::Yearly => "YEARLY",
        }
    }
}

/// One BYDAY entry. RFC 5545 allows an optional ordinal prefix
/// (e.g. `2MO` = "the second Monday"); we keep it as a parsed
/// `(ordinal, weekday)` pair so the structured translators can
/// surface it where the target schema supports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByDay {
    pub ordinal: Option<i32>,
    pub weekday: Weekday,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weekday {
    Mo,
    Tu,
    We,
    Th,
    Fr,
    Sa,
    Su,
}

impl Weekday {
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "MO" => Some(Self::Mo),
            "TU" => Some(Self::Tu),
            "WE" => Some(Self::We),
            "TH" => Some(Self::Th),
            "FR" => Some(Self::Fr),
            "SA" => Some(Self::Sa),
            "SU" => Some(Self::Su),
            _ => None,
        }
    }

    /// Graph schema: full English lowercase ("monday", ...).
    pub fn graph(self) -> &'static str {
        match self {
            Self::Mo => "monday",
            Self::Tu => "tuesday",
            Self::We => "wednesday",
            Self::Th => "thursday",
            Self::Fr => "friday",
            Self::Sa => "saturday",
            Self::Su => "sunday",
        }
    }

    /// JSCalendar / RFC 8984: two-letter lowercase ("mo", ...).
    pub fn jscalendar(self) -> &'static str {
        match self {
            Self::Mo => "mo",
            Self::Tu => "tu",
            Self::We => "we",
            Self::Th => "th",
            Self::Fr => "fr",
            Self::Sa => "sa",
            Self::Su => "su",
        }
    }

    /// RRULE token: two-letter uppercase ASCII ("MO", ...).
    pub fn rrule_token(self) -> &'static str {
        match self {
            Self::Mo => "MO",
            Self::Tu => "TU",
            Self::We => "WE",
            Self::Th => "TH",
            Self::Fr => "FR",
            Self::Sa => "SA",
            Self::Su => "SU",
        }
    }

    /// Case-insensitive parse of the two-letter RRULE token.
    /// Used by the write paths that synthesise an RRULE from a
    /// protocol-specific structured form (Graph's `daysOfWeek`
    /// in `"monday"` form goes through `from_long` first; the
    /// short tokens land here).
    pub fn parse_short(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "MO" => Some(Self::Mo),
            "TU" => Some(Self::Tu),
            "WE" => Some(Self::We),
            "TH" => Some(Self::Th),
            "FR" => Some(Self::Fr),
            "SA" => Some(Self::Sa),
            "SU" => Some(Self::Su),
            _ => None,
        }
    }

    /// Case-insensitive parse of Graph's full-word day token
    /// (`"monday"`, `"tuesday"`, ...). Returns None for any
    /// other string.
    pub fn parse_long(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "monday" => Some(Self::Mo),
            "tuesday" => Some(Self::Tu),
            "wednesday" => Some(Self::We),
            "thursday" => Some(Self::Th),
            "friday" => Some(Self::Fr),
            "saturday" => Some(Self::Sa),
            "sunday" => Some(Self::Su),
            _ => None,
        }
    }
}

/// An RRULE `UNTIL` in the value kind it was written in. RFC 5545 lets
/// the bound be a DATE, a floating (zone-less) DATE-TIME or a UTC
/// DATE-TIME, and each means something different for a zoned series: a
/// DATE bounds a local calendar day, a floating time a local clock
/// reading, a UTC time an instant. The stored rule keeps the AUTHORED
/// kind (Graph `range.endDate` is a date, a JMAP timed `until` a local
/// date-time), so a later zone or all-day edit reinterprets the bound in
/// the event's current shape instead of holding an instant the edit
/// made wrong. Every iCalendar emitter lowers it to the kind RFC 5545
/// requires beside the DTSTART it emits ([`lower_rrule`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    Date(jiff::civil::Date),
    Floating(jiff::civil::DateTime),
    Utc(Timestamp),
}

/// The value kind of an emitted or received DTSTART, which RFC 5545
/// requires the `UNTIL` beside it to match: DATE for an all-day start,
/// UTC for a UTC or `TZID=` start, floating for a floating start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartKind {
    Date,
    Utc,
    Floating,
}

impl Until {
    /// Parse an RRULE `UNTIL` value: `YYYYMMDD`, `YYYYMMDDTHHMMSS` or
    /// `YYYYMMDDTHHMMSSZ`. `None` for any other shape.
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() == 8 {
            return jiff::civil::Date::strptime("%Y%m%d", s)
                .ok()
                .map(Self::Date);
        }
        let (digits, utc) = match s.strip_suffix('Z') {
            Some(d) => (d, true),
            None => (s, false),
        };
        let dt = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", digits).ok()?;
        if utc {
            crate::timeutil::utc(dt).map(Self::Utc)
        } else {
            Some(Self::Floating(dt))
        }
    }

    /// The RRULE token for this bound, in its own kind.
    pub fn token(&self) -> String {
        match self {
            Self::Date(d) => d.strftime("%Y%m%d").to_string(),
            Self::Floating(dt) => dt.strftime("%Y%m%dT%H%M%S").to_string(),
            Self::Utc(t) => t.strftime("%Y%m%dT%H%M%SZ").to_string(),
        }
    }

    pub fn kind(&self) -> StartKind {
        match self {
            Self::Date(_) => StartKind::Date,
            Self::Floating(_) => StartKind::Floating,
            Self::Utc(_) => StartKind::Utc,
        }
    }

    /// This bound lowered to the kind RFC 5545 requires beside a DTSTART
    /// of an event that is `all_day`, or timed in `zone` (`None` = UTC).
    /// An all-day event takes a DATE (a timed bound's date in UTC, the
    /// all-day storage frame, so a later flip reinterprets the authored
    /// bound rather than discarding it); a timed one takes UTC: a DATE
    /// its day's [`Self::last_instant`] floored to a whole second, a
    /// floating reading its instant in the zone by the compatible rule
    /// every wire write uses (a fold reading the earlier side, a gap
    /// reading past the gap). RFC 5545 has no fractional `UNTIL`, so a
    /// final start inside a DATE's last second is cut on the iCalendar
    /// wire; Graph, JMAP and the range matcher read the stored kind and
    /// do not see that loss.
    pub fn lowered(&self, all_day: bool, zone: Option<&jiff::tz::TimeZone>) -> Option<Self> {
        if all_day {
            return Some(Self::Date(match *self {
                Self::Date(d) => d,
                Self::Floating(dt) => dt.date(),
                Self::Utc(t) => crate::timeutil::civil_utc(t).date(),
            }));
        }
        let at = match *self {
            Self::Utc(t) => t,
            Self::Floating(dt) => match zone {
                Some(tz) => crate::timeutil::local_to_instant(dt, tz)?,
                None => crate::timeutil::utc(dt)?,
            },
            Self::Date(_) => self.last_instant(zone)?,
        };
        Some(Self::Utc(Timestamp::from_second(at.as_second()).ok()?))
    }

    /// The last instant whose start the bound admits, for an event timed
    /// in `zone` (`None`: UTC or all-day): a UTC bound itself; a floating
    /// reading or a DATE (its day's last nanosecond) the LAST instant whose
    /// wall clock in the zone reads at or before it. Wall clocks are not
    /// monotone - a fold repeats readings, a gap skips them, and a date
    /// can end twice (`America/Goose_Bay` 1987-10-25 went from 00:00:59
    /// back to 23:01 the previous day) - so no single local-to-instant
    /// resolution finds it. [`last_at_or_before_local`] searches for it.
    pub fn last_instant(&self, zone: Option<&jiff::tz::TimeZone>) -> Option<Timestamp> {
        let local = match *self {
            Self::Utc(t) => return Some(t),
            Self::Floating(dt) => dt,
            Self::Date(d) => d.at(23, 59, 59, 999_999_999),
        };
        match zone {
            Some(tz) => last_at_or_before_local(local, tz),
            None => crate::timeutil::utc(local),
        }
    }
}

/// The last instant whose wall clock in `tz` reads at or before `local`.
/// Between two offset transitions the reading is the instant plus one
/// fixed offset, so within each such interval the admitted instants are
/// those up to `local` taken at that offset; the answer is the latest of
/// those over the intervals near `local`. Transitions move the clock by
/// less than a day, so intervals within a day either side of any
/// resolution of `local` are enough.
pub fn last_at_or_before_local(
    local: jiff::civil::DateTime,
    tz: &jiff::tz::TimeZone,
) -> Option<Timestamp> {
    let day = jiff::SignedDuration::from_hours(26);
    let guess = crate::timeutil::local_to_instant(local, tz)?;
    let (low, high) = (guess.checked_sub(day).ok()?, guess.checked_add(day).ok()?);
    // `local` read as if UTC: an instant `t` at offset `o` is admitted iff
    // `t + o <= local`, that is `t <= as_utc - o`.
    let as_utc = crate::timeutil::utc(local)?;
    let mut bounds = vec![low];
    bounds.extend(
        tz.following(low)
            .map(|t| t.timestamp())
            .take_while(|t| *t < high),
    );
    bounds.push(high);
    let mut best: Option<Timestamp> = None;
    for pair in bounds.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let offset = jiff::SignedDuration::from_secs(i64::from(tz.to_offset(start).seconds()));
        let Ok(admitted) = as_utc.checked_sub(offset) else {
            continue;
        };
        let last_in = end.checked_sub(jiff::SignedDuration::from_nanos(1)).ok()?;
        let candidate = admitted.min(last_in);
        if candidate >= start {
            best = Some(best.map_or(candidate, |b| b.max(candidate)));
        }
    }
    best
}

/// Rewrite the `UNTIL` part of a raw RRULE value to the kind RFC 5545
/// requires beside the DTSTART an iCalendar emitter writes for this
/// event ([`Until::lowered`]); every other part is kept byte for byte,
/// including the ones [`ParsedRule`] does not model. CalDAV and the
/// Google `recurrence` array go through this.
pub fn lower_rrule(raw: &str, all_day: bool, zone: Option<&jiff::tz::TimeZone>) -> String {
    raw.split(';')
        .map(|part| {
            let Some((key, val)) = part.split_once('=') else {
                return part.to_string();
            };
            if !key.trim().eq_ignore_ascii_case("UNTIL") {
                return part.to_string();
            }
            match Until::parse(val.trim()).and_then(|u| u.lowered(all_day, zone)) {
                Some(u) => format!("{key}={}", u.token()),
                None => part.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// One `EXDATE` content line (no CRLF) for an excluded occurrence of an
/// event that is `all_day`, or timed in `zone` (`Event::time_zone` and
/// its resolved rules). An all-day exclusion is a DATE; a zoned one the
/// zone's wall clock under `TZID`, the frame the series expands in; a
/// UTC one, or a zoned one whose wall clock names two instants (a fold,
/// where the digits cannot say which side), a UTC date-time. Shared by
/// CalDAV and the Google `recurrence` array.
pub fn exdate_line(
    ex: Timestamp,
    all_day: bool,
    zone: Option<(&str, &jiff::tz::TimeZone)>,
) -> String {
    if all_day {
        return format!("EXDATE;VALUE=DATE:{}", ex.strftime("%Y%m%d"));
    }
    if let Some((name, tz)) = zone {
        let local = crate::timeutil::instant_to_local(ex, tz);
        let unambiguous = matches!(
            tz.to_ambiguous_timestamp(local).offset(),
            jiff::tz::AmbiguousOffset::Unambiguous { .. }
        );
        if unambiguous && ex.subsec_nanosecond() == 0 {
            let name: String = name.chars().filter(|c| *c != '\r' && *c != '\n').collect();
            let name = if name.contains([':', ';', ',']) {
                format!("\"{name}\"")
            } else {
                name
            };
            return format!("EXDATE;TZID={name}:{}", local.strftime("%Y%m%dT%H%M%S"));
        }
    }
    format!("EXDATE:{}", ex.strftime("%Y%m%dT%H%M%SZ"))
}

/// Read one `EXDATE` property's value list (its parameters already
/// split off) for an event that is `all_day`. A DATE value is an all-day
/// exclusion (midnight UTC, the all-day storage frame) and is refused on
/// a timed series, where it names no occurrence start, as a DATE-TIME is
/// on an all-day series (serving it back as a date would invent a
/// different exclusion); a value is a DATE when `VALUE=DATE` says so, or
/// with no `VALUE` when it is eight digits; a `TZID` value is
/// that zone's wall clock (IANA or Windows id); a `Z` value is UTC; a
/// floating value is read as UTC, as a floating DTSTART is. Any value
/// that does not parse refuses the whole write.
pub fn parse_exdate(
    params: &[(String, &str)],
    value: &str,
    all_day: bool,
) -> Result<Vec<Timestamp>, String> {
    // An explicit VALUE decides the kind; with none, a bare eight-digit
    // value is a DATE (the form bifrost's Google writer sends).
    let value_param = params.iter().find(|(p, _)| p == "VALUE").map(|(_, v)| *v);
    let date_valued = match value_param {
        None => None,
        Some(v) if v.eq_ignore_ascii_case("DATE") => Some(true),
        Some(v) if v.eq_ignore_ascii_case("DATE-TIME") => Some(false),
        Some(v) => return Err(format!("EXDATE VALUE={v} is not DATE or DATE-TIME")),
    };
    if date_valued == Some(true) && params.iter().any(|(p, _)| p == "TZID") {
        return Err("a DATE EXDATE takes no TZID".into());
    }
    let tz = match params.iter().find(|(p, _)| p == "TZID") {
        Some((_, z)) => Some(
            crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::IanaAndWindows)
                .ok_or_else(|| format!("EXDATE TZID {z:?} is not a known time zone"))?,
        ),
        None => None,
    };
    let mut out = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        let bad = || format!("EXDATE value {part:?} does not parse");
        if date_valued.unwrap_or(part.len() == 8) {
            if !all_day {
                return Err("a DATE EXDATE names no occurrence of a timed series".into());
            }
            let d = jiff::civil::Date::strptime("%Y%m%d", part).map_err(|_| bad())?;
            out.push(crate::timeutil::utc_midnight(d).ok_or_else(bad)?);
            continue;
        }
        if all_day {
            return Err("a DATE-TIME EXDATE names no occurrence of an all-day series".into());
        }
        let (digits, utc) = match part.strip_suffix('Z') {
            Some(d) => (d, true),
            None => (part, false),
        };
        let dt = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", digits).map_err(|_| bad())?;
        let at = match (&tz, utc) {
            (Some(_), true) => return Err(bad()),
            (Some(tz), false) => crate::timeutil::local_to_instant(dt, tz),
            (None, _) => crate::timeutil::utc(dt),
        };
        out.push(at.ok_or_else(bad)?);
    }
    Ok(out)
}

/// Refuse a raw RRULE a client wrote beside a DTSTART of kind `start`:
/// an `UNTIL` that does not parse or whose kind differs from the
/// DTSTART's (RFC 5545 3.3.10 MUST), and `COUNT` together with `UNTIL`
/// (MUST NOT). A malformed bound read as absent would store an endless
/// series.
pub fn check_written_rule(raw: &str, start: StartKind) -> Result<(), String> {
    let mut until = None;
    let mut count = false;
    for part in raw.split(';') {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_uppercase().as_str() {
            "UNTIL" => {
                until =
                    Some(Until::parse(val.trim()).ok_or_else(|| {
                        format!("RRULE UNTIL {val:?} is not a DATE or DATE-TIME")
                    })?);
            }
            "COUNT" => count = true,
            _ => {}
        }
    }
    if let Some(u) = until {
        if count {
            return Err("RRULE carries both COUNT and UNTIL".into());
        }
        if u.kind() != start {
            return Err(format!(
                "RRULE UNTIL {} is not the value kind of its DTSTART",
                u.token()
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedRule {
    pub freq: Option<Frequency>,
    pub interval: Option<u32>,
    pub count: Option<u32>,
    pub until: Option<Until>,
    pub by_day: Vec<ByDay>,
    pub by_month_day: Vec<i8>,
    pub by_month: Vec<u8>,
}

impl ParsedRule {
    /// Parse an RRULE value (without the leading `RRULE:`).
    /// Tolerant: unknown keys are dropped, malformed values for a
    /// known key drop just that key. Returns the empty parse if
    /// `value` is empty or wholly unparseable.
    pub fn parse(value: &str) -> Self {
        let mut out = Self::default();
        for part in value.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((key, val)) = part.split_once('=') else {
                continue;
            };
            match key.trim().to_ascii_uppercase().as_str() {
                "FREQ" => out.freq = Frequency::parse(val.trim()),
                "INTERVAL" => out.interval = val.trim().parse().ok(),
                "COUNT" => out.count = val.trim().parse().ok(),
                "UNTIL" => out.until = Until::parse(val.trim()),
                "BYDAY" => {
                    out.by_day = val
                        .split(',')
                        .filter_map(|d| parse_by_day(d.trim()))
                        .collect();
                }
                "BYMONTHDAY" => {
                    out.by_month_day = val
                        .split(',')
                        .filter_map(|d| d.trim().parse::<i8>().ok())
                        .filter(|n| (-31..=31).contains(n) && *n != 0)
                        .collect();
                }
                "BYMONTH" => {
                    out.by_month = val
                        .split(',')
                        .filter_map(|d| d.trim().parse::<u8>().ok())
                        .filter(|n| (1..=12).contains(n))
                        .collect();
                }
                _ => {}
            }
        }
        out
    }
}

/// Emit an RFC 5545 RRULE value (without the `RRULE:` prefix) from
/// a parsed rule. Returns None when `freq` is unset - a recurrence
/// with no FREQ isn't a valid wire form and the caller should leave
/// the event single-instance instead of writing a malformed rule.
///
/// Used by the create / patch paths on gcal, Graph, and JMAP to
/// turn their protocol-specific structured forms (parsed into
/// `ParsedRule`) back into the canonical RRULE string the fixture
/// stores. `INTERVAL` is omitted when 1 (the default) so the emitted
/// rule round-trips through [`ParsedRule::parse`] with the same
/// minimal field set the fixture loader produces.
pub fn format_rrule(rule: &ParsedRule) -> Option<String> {
    let freq = rule.freq?;
    let mut parts: Vec<String> = vec![format!("FREQ={}", freq.rrule_token())];
    if let Some(n) = rule.interval
        && n > 1
    {
        parts.push(format!("INTERVAL={n}"));
    }
    if !rule.by_day.is_empty() {
        let tokens: Vec<String> = rule
            .by_day
            .iter()
            .map(|d| match d.ordinal {
                Some(n) => format!("{n}{}", d.weekday.rrule_token()),
                None => d.weekday.rrule_token().to_string(),
            })
            .collect();
        parts.push(format!("BYDAY={}", tokens.join(",")));
    }
    if !rule.by_month_day.is_empty() {
        let tokens: Vec<String> = rule.by_month_day.iter().map(i8::to_string).collect();
        parts.push(format!("BYMONTHDAY={}", tokens.join(",")));
    }
    if !rule.by_month.is_empty() {
        let tokens: Vec<String> = rule.by_month.iter().map(u8::to_string).collect();
        parts.push(format!("BYMONTH={}", tokens.join(",")));
    }
    if let Some(c) = rule.count {
        parts.push(format!("COUNT={c}"));
    }
    if let Some(u) = rule.until {
        parts.push(format!("UNTIL={}", u.token()));
    }
    Some(parts.join(";"))
}

fn parse_by_day(s: &str) -> Option<ByDay> {
    // RFC 5545: `[+/-]<N><DAY>` where N is optional. Examples: `MO`,
    // `2MO`, `-1FR` ("last Friday").
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b'+' | b'-' | b'0'..=b'9') {
        i += 1;
    }
    let (ord, day) = s.split_at(i);
    let ordinal = if ord.is_empty() {
        None
    } else {
        ord.parse::<i32>().ok()
    };
    let weekday = Weekday::parse(day)?;
    Some(ByDay { ordinal, weekday })
}

/// Recurrence-aware time-range match, shared by all three calendar
/// read surfaces: the CalDAV `time-range` REPORT filter, the JMAP
/// `CalendarEvent/query` `after` / `before` filter, and the Graph
/// `calendarView` range read. Real servers (JMAP, CalDAV RFC 4791,
/// Graph) expand a recurring event's occurrences before testing a
/// range; we approximate that expansion without materialising every
/// instance:
///
/// - A NON-recurring event matches iff its own `[start, end)` interval
///   overlaps `[range_start, range_end)` (half-open): `start < range_end
///   && end > range_start`.
/// - A RECURRING event (any non-`None` `recurrence_rule`) matches iff
///   `start < range_end` (the series' DTSTART falls before the window
///   closes) AND the recurrence is not terminated before `range_start`.
///   Termination is read from the RRULE `UNTIL` (the series spans
///   `[DTSTART, UNTIL]`): a rule with `UNTIL < range_start` has ended
///   and does not match. COUNT-bounded and unbounded rules are treated
///   as not-terminated (a documented approximation - we do not expand
///   COUNT to find its true last occurrence).
///
/// An absent bound is open on that side. `zone` is the event's zone
/// (`Event::zone`), the frame a DATE or floating `UNTIL` is read in.
pub fn event_matches_range(
    start: Timestamp,
    end: Timestamp,
    recurrence_rule: Option<&str>,
    zone: Option<&jiff::tz::TimeZone>,
    range_start: Option<Timestamp>,
    range_end: Option<Timestamp>,
) -> bool {
    // DTSTART must fall before the window closes, for both recurring and
    // non-recurring events (a series' first occurrence is its DTSTART).
    if let Some(re) = range_end
        && start >= re
    {
        return false;
    }
    match recurrence_rule {
        // Single instance: its own interval must reach past the window's
        // start.
        None => {
            if let Some(rs) = range_start
                && end <= rs
            {
                return false;
            }
            true
        }
        // Recurring: matches unless an explicit UNTIL ends the series
        // before the window opens. COUNT / unbounded rules never
        // terminate for this test.
        Some(rule) => {
            if let Some(rs) = range_start
                && let Some(until) = ParsedRule::parse(rule).until
                && let Some(until) = until.last_instant(zone)
                && until < rs
            {
                return false;
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-local stand-in for the old `Utc.with_ymd_and_hms`: an
    /// `Option<Timestamp>` the call sites unwrap, same as before.
    fn utc_ymd_hms(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Option<Timestamp> {
        crate::timeutil::ymd_hms(y, mo, d, h, mi, s)
    }

    #[test]
    fn parses_weekly_with_byday_and_count() {
        let r = ParsedRule::parse("FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=10");
        assert_eq!(r.freq, Some(Frequency::Weekly));
        assert_eq!(r.count, Some(10));
        assert_eq!(r.interval, None);
        assert_eq!(r.until, None);
        assert_eq!(r.by_day.len(), 3);
        assert_eq!(r.by_day[0].weekday, Weekday::Mo);
        assert_eq!(r.by_day[2].weekday, Weekday::Fr);
        assert!(r.by_day.iter().all(|d| d.ordinal.is_none()));
    }

    #[test]
    fn parses_monthly_with_byday_ordinal() {
        let r = ParsedRule::parse("FREQ=MONTHLY;BYDAY=2MO,-1FR");
        assert_eq!(r.freq, Some(Frequency::Monthly));
        assert_eq!(
            r.by_day[0],
            ByDay {
                ordinal: Some(2),
                weekday: Weekday::Mo
            }
        );
        assert_eq!(
            r.by_day[1],
            ByDay {
                ordinal: Some(-1),
                weekday: Weekday::Fr
            }
        );
    }

    #[test]
    fn parses_until_in_utc_form() {
        let r = ParsedRule::parse("FREQ=DAILY;UNTIL=20260315T100000Z");
        assert_eq!(
            r.until,
            Some(Until::Utc(utc_ymd_hms(2026, 3, 15, 10, 0, 0).unwrap()))
        );
    }

    #[test]
    fn parses_until_date_only_form() {
        let r = ParsedRule::parse("FREQ=DAILY;UNTIL=20260315");
        assert_eq!(r.until, Some(Until::Date(jiff::civil::date(2026, 3, 15))));
    }

    #[test]
    fn until_keeps_its_kind_through_format() {
        for raw in [
            "FREQ=DAILY;UNTIL=20260315",
            "FREQ=DAILY;UNTIL=20260315T100000",
            "FREQ=DAILY;UNTIL=20260315T100000Z",
        ] {
            assert_eq!(format_rrule(&ParsedRule::parse(raw)).unwrap(), raw);
        }
    }

    fn oslo() -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::get("Europe/Oslo").unwrap()
    }

    #[test]
    fn lowering_matches_the_emitted_dtstart_kind() {
        let tz = oslo();
        // A DATE bound on a zoned timed series: the last whole second of
        // that Oslo day (CEST, +02:00).
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20260615;BYDAY=MO", false, Some(&tz)),
            "FREQ=DAILY;UNTIL=20260615T215959Z;BYDAY=MO"
        );
        // A floating bound is read in the zone.
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20260115T090000", false, Some(&tz)),
            "FREQ=DAILY;UNTIL=20260115T080000Z"
        );
        // On the wire a floating bound in a fold takes the earlier side
        // and one in a gap resolves past it (the compatible rule) ...
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20261025T023000", false, Some(&tz)),
            "FREQ=DAILY;UNTIL=20261025T003000Z"
        );
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20260329T023000", false, Some(&tz)),
            "FREQ=DAILY;UNTIL=20260329T013000Z"
        );
        // ... while the range matcher admits every instant reading at or
        // before it: the fold's second 02:30, and up to the gap.
        let fold = jiff::civil::date(2026, 10, 25).at(2, 30, 0, 0);
        assert_eq!(
            Until::Floating(fold).last_instant(Some(&tz)),
            crate::timeutil::ymd_hms(2026, 10, 25, 1, 30, 0)
        );
        let gap = jiff::civil::date(2026, 3, 29).at(2, 30, 0, 0);
        assert_eq!(
            Until::Floating(gap).last_instant(Some(&tz)),
            Timestamp::new(
                crate::timeutil::ymd_hms(2026, 3, 29, 1, 0, 0)
                    .unwrap()
                    .as_second()
                    - 1,
                999_999_999
            )
            .ok()
        );
        // An all-day event takes a DATE.
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20260115T090000Z", true, None),
            "FREQ=DAILY;UNTIL=20260115"
        );
        // Untouched parts survive byte for byte, unmodelled keys included.
        assert_eq!(
            lower_rrule("FREQ=MONTHLY;BYSETPOS=-1;BYDAY=MO,TU", false, None),
            "FREQ=MONTHLY;BYSETPOS=-1;BYDAY=MO,TU"
        );
    }

    /// A date's last instant is found where its wall clock last reads that
    /// date, through a fold that ends the date twice and a gap that
    /// swallows its midnight, and every later instant reads a later date.
    #[test]
    fn a_date_bound_ends_where_the_local_date_last_ends() {
        for (zone, date) in [
            ("America/Goose_Bay", jiff::civil::date(1987, 10, 24)),
            // Samoa skipped 2011-12-30 entirely.
            ("Pacific/Apia", jiff::civil::date(2011, 12, 29)),
            ("Europe/Oslo", jiff::civil::date(2026, 3, 28)),
            ("Europe/Oslo", jiff::civil::date(2026, 10, 25)),
        ] {
            let tz = jiff::tz::TimeZone::get(zone).unwrap();
            let last = Until::Date(date).last_instant(Some(&tz)).unwrap();
            assert_eq!(tz.to_datetime(last).date(), date, "{zone}");
            assert_eq!(
                last.subsec_nanosecond(),
                999_999_999,
                "{zone}: the day ends on its last nanosecond"
            );
            for s in 1..(48 * 3600) {
                let later = Timestamp::from_second(last.as_second() + s).unwrap();
                assert!(tz.to_datetime(later).date() > date, "{zone} +{s}s");
            }
        }
    }

    #[test]
    fn written_rules_are_checked_against_their_dtstart() {
        assert!(check_written_rule("FREQ=DAILY;UNTIL=20260115T090000Z", StartKind::Utc).is_ok());
        assert!(check_written_rule("FREQ=DAILY;UNTIL=20260115", StartKind::Date).is_ok());
        assert!(check_written_rule("FREQ=DAILY;UNTIL=20260115", StartKind::Utc).is_err());
        assert!(check_written_rule("FREQ=DAILY;UNTIL=banana", StartKind::Utc).is_err());
        assert!(
            check_written_rule("FREQ=DAILY;COUNT=3;UNTIL=20260115T090000Z", StartKind::Utc)
                .is_err()
        );
    }

    #[test]
    fn parses_interval_and_bymonthday() {
        let r = ParsedRule::parse("FREQ=MONTHLY;INTERVAL=2;BYMONTHDAY=15,-1");
        assert_eq!(r.interval, Some(2));
        assert_eq!(r.by_month_day, vec![15, -1]);
    }

    #[test]
    fn drops_unknown_keys_quietly() {
        // BYSETPOS / WKST not modeled; rule still parses the rest.
        let r = ParsedRule::parse("FREQ=WEEKLY;BYSETPOS=2;WKST=MO;COUNT=5");
        assert_eq!(r.freq, Some(Frequency::Weekly));
        assert_eq!(r.count, Some(5));
    }

    #[test]
    fn drops_malformed_count_but_keeps_rest() {
        let r = ParsedRule::parse("FREQ=DAILY;COUNT=banana");
        assert_eq!(r.freq, Some(Frequency::Daily));
        assert_eq!(r.count, None);
    }

    #[test]
    fn format_rrule_round_trips_weekly_byday_count() {
        let r = ParsedRule::parse("FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=10");
        let s = format_rrule(&r).unwrap();
        assert_eq!(s, "FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=10");
        // Round-trip: parse the emitted string back; the parsed
        // shape matches the original.
        assert_eq!(ParsedRule::parse(&s), r);
    }

    #[test]
    fn format_rrule_omits_default_interval() {
        let r = ParsedRule {
            freq: Some(Frequency::Daily),
            interval: Some(1),
            count: Some(5),
            ..Default::default()
        };
        assert_eq!(format_rrule(&r).unwrap(), "FREQ=DAILY;COUNT=5");
    }

    #[test]
    fn format_rrule_emits_explicit_interval_when_greater_than_one() {
        let r = ParsedRule {
            freq: Some(Frequency::Monthly),
            interval: Some(3),
            by_month_day: vec![15],
            ..Default::default()
        };
        assert_eq!(
            format_rrule(&r).unwrap(),
            "FREQ=MONTHLY;INTERVAL=3;BYMONTHDAY=15"
        );
    }

    #[test]
    fn format_rrule_keeps_a_utc_until_utc() {
        let r = ParsedRule::parse("FREQ=DAILY;UNTIL=20261215T170000Z");
        let s = format_rrule(&r).unwrap();
        assert!(s.ends_with("UNTIL=20261215T170000Z"), "got {s}");
    }

    #[test]
    fn format_rrule_emits_ordinal_byday() {
        let r = ParsedRule::parse("FREQ=MONTHLY;BYDAY=2MO,-1FR");
        let s = format_rrule(&r).unwrap();
        assert_eq!(s, "FREQ=MONTHLY;BYDAY=2MO,-1FR");
    }

    #[test]
    fn format_rrule_returns_none_without_freq() {
        let r = ParsedRule {
            freq: None,
            count: Some(5),
            ..Default::default()
        };
        assert_eq!(format_rrule(&r), None);
    }

    /// [`event_matches_range`] for a UTC event.
    fn matches(
        s: Timestamp,
        e: Timestamp,
        rule: Option<&str>,
        rs: Option<Timestamp>,
        re: Option<Timestamp>,
    ) -> bool {
        event_matches_range(s, e, rule, None, rs, re)
    }

    fn dt(y: i16, mo: i8, d: i8) -> Timestamp {
        utc_ymd_hms(y, mo, d, 0, 0, 0).unwrap()
    }

    #[test]
    fn non_recurring_uses_exact_half_open_overlap() {
        // Event [Jan 15 09:00, Jan 15 09:30) vs a January window.
        let s = utc_ymd_hms(2026, 1, 15, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2026, 1, 15, 9, 30, 0).unwrap();
        assert!(matches(
            s,
            e,
            None,
            Some(dt(2026, 1, 1)),
            Some(dt(2026, 2, 1))
        ));
        // A February window does not overlap the single January instance.
        assert!(!matches(
            s,
            e,
            None,
            Some(dt(2026, 2, 1)),
            Some(dt(2026, 3, 1))
        ));
        // Touching at the exclusive end (event.end == range_start) is no
        // overlap.
        assert!(!matches(s, e, None, Some(e), Some(dt(2026, 2, 1))));
    }

    #[test]
    fn recurring_unbounded_matches_window_after_dtstart() {
        // Weekly series starting Jan 2024, unbounded: matches a 2026
        // window even though its own [start, end) is years earlier.
        let s = utc_ymd_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2024, 1, 1, 9, 30, 0).unwrap();
        assert!(matches(
            s,
            e,
            Some("FREQ=WEEKLY;BYDAY=MO"),
            Some(dt(2026, 6, 1)),
            Some(dt(2026, 7, 1))
        ));
    }

    #[test]
    fn recurring_count_bounded_treated_as_not_terminated() {
        let s = utc_ymd_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2024, 1, 1, 9, 30, 0).unwrap();
        assert!(matches(
            s,
            e,
            Some("FREQ=WEEKLY;BYDAY=MO;COUNT=10"),
            Some(dt(2026, 6, 1)),
            Some(dt(2026, 7, 1))
        ));
    }

    #[test]
    fn recurring_until_in_past_drops_out() {
        // Series ends 2025-06; a 2026 window must not match it.
        let s = utc_ymd_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2024, 1, 1, 9, 30, 0).unwrap();
        assert!(!matches(
            s,
            e,
            Some("FREQ=WEEKLY;BYDAY=MO;UNTIL=20250601T090000Z"),
            Some(dt(2026, 6, 1)),
            Some(dt(2026, 7, 1))
        ));
    }

    #[test]
    fn recurring_until_after_window_start_matches() {
        let s = utc_ymd_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2024, 1, 1, 9, 30, 0).unwrap();
        assert!(matches(
            s,
            e,
            Some("FREQ=MONTHLY;BYMONTHDAY=15;UNTIL=20261215T170000Z"),
            Some(dt(2026, 11, 1)),
            Some(dt(2026, 12, 1))
        ));
    }

    #[test]
    fn recurring_dtstart_after_window_end_drops_out() {
        // A series that does not begin until after the window closes
        // cannot have an in-window occurrence.
        let s = utc_ymd_hms(2027, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2027, 1, 1, 9, 30, 0).unwrap();
        assert!(!matches(
            s,
            e,
            Some("FREQ=WEEKLY;BYDAY=MO"),
            Some(dt(2026, 6, 1)),
            Some(dt(2026, 7, 1))
        ));
    }

    #[test]
    fn open_bounds_are_permissive() {
        let s = utc_ymd_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2024, 1, 1, 9, 30, 0).unwrap();
        // No bounds at all: everything matches.
        assert!(matches(s, e, None, None, None));
        assert!(matches(
            s,
            e,
            Some("FREQ=WEEKLY;BYDAY=MO;UNTIL=20250101T000000Z"),
            None,
            None
        ));
    }
}
