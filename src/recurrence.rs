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
//! The parser models the whole RFC 5545 RRULE vocabulary for the
//! DAILY / WEEKLY / MONTHLY / YEARLY frequencies (INTERVAL, COUNT,
//! UNTIL, BYMONTH, BYWEEKNO, BYYEARDAY, BYMONTHDAY, BYDAY with
//! ordinals, BYHOUR, BYMINUTE, BYSECOND, BYSETPOS, WKST). Anything else
//! (a sub-daily FREQ, RSCALE, an extension part, a malformed value) is
//! listed in [`ParsedRule::unmodelled`]: every write refuses such a rule
//! ([`check_written_rule`]) and the expander ([`Series::occurrences`])
//! serves it as its DTSTART alone. Each structured projection (Graph, JSCalendar)
//! emits a rule only where it can say the same series.
//!
//! A series is DTSTART, the rule's slots and every RDATE inclusion
//! (`Event::recurs`: a rule or an inclusion is what makes an event a
//! series); COUNT and UNTIL bound the rule alone. Fixtures author
//! `recurrence_rule`, `recurrence_exdates` and `recurrence_rdates` on a
//! TOML `[[event]]` and on the Lua change-script `event_create` op.
//!
//! Per-protocol projections, read and write:
//! - CalDAV: an `RRULE:` line plus one `EXDATE:` / `RDATE:` per date;
//!   PUT parses them back.
//! - Google Calendar: a `recurrence` array of `RRULE:` / `EXDATE:` /
//!   `RDATE:` lines on GET / POST / PATCH (read-side lines carry no
//!   parameters).
//! - Microsoft Graph: a structured `recurrence: { pattern, range }`
//!   (daily, weekly, absoluteMonthly, relativeMonthly, absoluteYearly
//!   patterns; noEnd, endDate, numbered ranges), translated back to an
//!   RRULE by the inverse translator; `recurrence: null` on PATCH clears
//!   the rule. A series whose inclusion is not one of the rule's slots
//!   omits the master pattern and serves its occurrences. A stored rule is
//!   projected only when a pattern says the same series.
//! - JMAP JSCalendar: a `recurrenceRules` array of `RecurrenceRule`
//!   objects (every RFC 5545 part the model holds; an unmodelled property
//!   is refused), with `recurrenceOverrides` carrying exclusions
//!   (`{"excluded": true}`), `{}` inclusions and patches for edited
//!   instances; `recurrenceRules: null` on update clears.
//!
//! Every write runs [`check_series`] on the merged record, and
//! [`format_rrule`] is the write-side inverse of the parser. Google and
//! Graph address an occurrence by the instance id
//! `{master}_{YYYYMMDDTHHMMSSZ}` of its generated slot (a reserved
//! namespace, see [`is_reserved_instance_id`]): GET serves it, DELETE adds
//! an exclusion to the master, and PATCH (for Graph also an RSVP) edits
//! that occurrence alone. Edited occurrences are described in
//! `overrides.rs` (they project as Graph `type: exception`, Google with
//! `originalStartTime`, a CalDAV detached `RECURRENCE-ID` VEVENT, a JMAP
//! `recurrenceOverrides` patch). When a write reshapes a series,
//! [`crate::fixture::Event::settle_overrides`] and its protocol-specific
//! variant drop edits and exclusions of slots it no longer generates.
//! `floating.rs` handles floating times on surfaces that cannot express
//! them. Every range read uses the occurrence expander in `expand.rs`.

mod expand;
pub mod floating;
mod overrides;
pub use expand::{
    NO_OVERRIDES, Occurrence, Occurrences, Series, Stamp, any_occurrence, framed, instance_id,
    is_reserved_instance_id, overlaps, overlaps_caldav, rule_generates_start, split_instance_id,
};
pub use overrides::{EndpointSpelling, EventOverride, OverrideEnd};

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

    pub fn to_jiff(self) -> jiff::civil::Weekday {
        use jiff::civil::Weekday as W;
        match self {
            Self::Mo => W::Monday,
            Self::Tu => W::Tuesday,
            Self::We => W::Wednesday,
            Self::Th => W::Thursday,
            Self::Fr => W::Friday,
            Self::Sa => W::Saturday,
            Self::Su => W::Sunday,
        }
    }

    pub fn from_jiff(w: jiff::civil::Weekday) -> Self {
        use jiff::civil::Weekday as W;
        match w {
            W::Monday => Self::Mo,
            W::Tuesday => Self::Tu,
            W::Wednesday => Self::We,
            W::Thursday => Self::Th,
            W::Friday => Self::Fr,
            W::Saturday => Self::Sa,
            W::Sunday => Self::Su,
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
    /// bound rather than discarding it); a timed one takes UTC: the
    /// bound's [`Self::last_instant`] floored to a whole second, for a
    /// DATE and a floating reading alike. That is the one cutoff the
    /// expander applies, so the iCalendar wire and the structured readers
    /// (Graph, Google, JMAP) agree on every occurrence: an Oslo autumn
    /// `UNTIL` of 02:30 lowers to the SECOND 02:30 (a first-side 02:45
    /// precedes it and is kept), and one inside a spring gap to the last
    /// second before the gap. The compatible rule wire writes use for a
    /// start would cut the fold's second hour and admit slots past the
    /// gap. RFC 5545 has no fractional `UNTIL`, so the agreement is at
    /// whole-second precision: a final start inside a DATE's last second
    /// is cut on the iCalendar wire. A floating DTSTART is not lowered at
    /// all (its `UNTIL` stays civil).
    pub fn lowered(&self, all_day: bool, zone: Option<&jiff::tz::TimeZone>) -> Option<Self> {
        if all_day {
            return Some(Self::Date(match *self {
                Self::Date(d) => d,
                Self::Floating(dt) => dt.date(),
                Self::Utc(t) => crate::timeutil::civil_utc(t).date(),
            }));
        }
        let at = self.last_instant(zone)?;
        let floor = crate::timeutil::floor_second(at);
        Some(Self::Utc(Timestamp::from_second(floor).ok()?))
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
    date_line("EXDATE", ex, all_day, zone)
}

/// [`exdate_line`] for any date-list property (`EXDATE`, `RDATE`).
pub fn date_line(
    prop: &str,
    ex: Timestamp,
    all_day: bool,
    zone: Option<(&str, &jiff::tz::TimeZone)>,
) -> String {
    if all_day {
        return format!("{prop};VALUE=DATE:{}", ex.strftime("%Y%m%d"));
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
            return format!("{prop};TZID={name}:{}", local.strftime("%Y%m%dT%H%M%S"));
        }
    }
    format!("{prop}:{}", ex.strftime("%Y%m%dT%H%M%SZ"))
}

/// Read one `EXDATE` property's value list (its parameters already
/// split off) for an event that is `all_day`. A DATE value is an all-day
/// exclusion (midnight UTC, the all-day storage frame) and is refused on
/// a timed series, where it names no occurrence start, as a DATE-TIME is
/// on an all-day series (serving it back as a date would invent a
/// different exclusion); a value is a DATE when `VALUE=DATE` says so, or
/// with no `VALUE` when it is eight digits; a `TZID` value is
/// that zone's wall clock (IANA or Windows id); a `Z` value is UTC; a
/// bare (floating) value is read in the caller's `bare` frame, and kept
/// as its digits (a civil label, UTC digits) without one: the caller
/// decides, since a floating series keys its exclusions civilly and a
/// zoned one reads a bare value in its own zone. Any value that does not
/// parse refuses the whole write.
pub fn parse_exdate(
    params: &[(String, &str)],
    value: &str,
    all_day: bool,
    bare: Option<&jiff::tz::TimeZone>,
) -> Result<Vec<Timestamp>, String> {
    parse_date_list("EXDATE", params, value, all_day, bare)
}

/// [`parse_exdate`] for any date-list property (`EXDATE`, `RDATE`). The
/// value kinds and frames are the same; `prop` names the property in
/// refusals. A parameter written twice (which one would decide the kind
/// or zone?), a `TZID` on a DATE value (explicit or by its eight digits)
/// and a `TZID` beside a `Z` value are refused. An `RDATE` also refuses
/// `VALUE=PERIOD` (an inclusion with its own span is not modelled) and a
/// wall clock that does not exist in its zone (a gap reading: the
/// inclusion's civil key would not name it); an `EXDATE` in a gap
/// resolves as a generated gap slot does, so it excludes that slot.
pub fn parse_date_list(
    prop: &str,
    params: &[(String, &str)],
    value: &str,
    all_day: bool,
    bare: Option<&jiff::tz::TimeZone>,
) -> Result<Vec<Timestamp>, String> {
    for (i, (p, _)) in params.iter().enumerate() {
        if (p == "VALUE" || p == "TZID") && params[..i].iter().any(|(q, _)| q == p) {
            return Err(format!("{prop} carries {p} twice"));
        }
    }
    let inclusion = prop == "RDATE";
    // An explicit VALUE decides the kind; with none, a bare eight-digit
    // value is a DATE (the form a Google client sends).
    let value_param = params.iter().find(|(p, _)| p == "VALUE").map(|(_, v)| *v);
    let date_valued = match value_param {
        None => None,
        Some(v) if v.eq_ignore_ascii_case("DATE") => Some(true),
        Some(v) if v.eq_ignore_ascii_case("DATE-TIME") => Some(false),
        Some(v) if inclusion && v.eq_ignore_ascii_case("PERIOD") => {
            return Err("RDATE VALUE=PERIOD is not stored by this server".into());
        }
        Some(v) => return Err(format!("{prop} VALUE={v} is not DATE or DATE-TIME")),
    };
    let tzid = params.iter().find(|(p, _)| p == "TZID");
    let tz = match tzid {
        Some((_, z)) => Some(
            crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::IanaAndWindows)
                .ok_or_else(|| format!("{prop} TZID {z:?} is not a known time zone"))?,
        ),
        None => None,
    };
    let mut out = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        let bad = || format!("{prop} value {part:?} does not parse");
        if date_valued.unwrap_or(part.len() == 8) {
            if tz.is_some() {
                return Err(format!("a DATE {prop} takes no TZID"));
            }
            if !all_day {
                return Err(format!(
                    "a DATE {prop} names no occurrence of a timed series"
                ));
            }
            let d = jiff::civil::Date::strptime("%Y%m%d", part).map_err(|_| bad())?;
            out.push(crate::timeutil::utc_midnight(d).ok_or_else(bad)?);
            continue;
        }
        if all_day {
            return Err(format!(
                "a DATE-TIME {prop} names no occurrence of an all-day series"
            ));
        }
        let (digits, utc) = match part.strip_suffix('Z') {
            Some(d) => (d, true),
            None => (part, false),
        };
        let dt = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", digits).map_err(|_| bad())?;
        let local_in = |tz: &jiff::tz::TimeZone| -> Result<Timestamp, String> {
            let (at, written) = crate::timeutil::written_instant(dt, Some(tz)).ok_or_else(bad)?;
            if inclusion && written.is_some() {
                return Err(format!(
                    "{prop} value {part:?} is a wall clock its zone skips"
                ));
            }
            Ok(at)
        };
        let at = match (&tz, utc) {
            (Some(_), true) => return Err(format!("a {prop} TZID value carries no Z")),
            (Some(tz), false) => local_in(tz)?,
            (None, false) => match bare {
                Some(tz) => local_in(tz)?,
                None => crate::timeutil::utc(dt).ok_or_else(bad)?,
            },
            (None, true) => crate::timeutil::utc(dt).ok_or_else(bad)?,
        };
        out.push(at);
    }
    Ok(out)
}

/// Refuse a raw RRULE a client wrote beside a DTSTART of kind `start`:
/// an `UNTIL` that does not parse or whose kind differs from the
/// DTSTART's (RFC 5545 3.3.10 MUST), and `COUNT` together with `UNTIL`
/// (MUST NOT). A malformed bound read as absent would store an endless
/// series.
pub fn check_written_rule(raw: &str, start: StartKind) -> Result<(), String> {
    let rule = ParsedRule::parse(raw);
    if let Some(part) = rule.unmodelled.first() {
        return Err(format!(
            "RRULE part {part:?} is not expanded by this server (a sub-daily FREQ, \
             RSCALE, an extension part or a malformed value)"
        ));
    }
    let Some(freq) = rule.freq else {
        return Err("RRULE carries no FREQ".into());
    };
    if let Some(u) = rule.until {
        if rule.count.is_some() {
            return Err("RRULE carries both COUNT and UNTIL".into());
        }
        if u.kind() != start {
            return Err(format!(
                "RRULE UNTIL {} is not the value kind of its DTSTART",
                u.token()
            ));
        }
    }
    // RFC 5545 3.3.10 MUST NOTs.
    let ordinal = rule.by_day.iter().any(|d| d.ordinal.is_some());
    if ordinal && !matches!(freq, Frequency::Monthly | Frequency::Yearly) {
        return Err("BYDAY carries an ordinal outside a MONTHLY or YEARLY rule".into());
    }
    if ordinal && !rule.by_week_no.is_empty() {
        return Err("BYDAY carries an ordinal beside BYWEEKNO".into());
    }
    if !rule.by_week_no.is_empty() && freq != Frequency::Yearly {
        return Err("BYWEEKNO is only valid in a YEARLY rule".into());
    }
    if !rule.by_year_day.is_empty() && freq != Frequency::Yearly {
        return Err("BYYEARDAY is only valid in a YEARLY rule".into());
    }
    if !rule.by_month_day.is_empty() && freq == Frequency::Weekly {
        return Err("BYMONTHDAY is not valid in a WEEKLY rule".into());
    }
    if !rule.by_set_pos.is_empty()
        && rule.by_day.is_empty()
        && rule.by_month_day.is_empty()
        && rule.by_month.is_empty()
        && rule.by_year_day.is_empty()
        && rule.by_week_no.is_empty()
        && rule.by_hour.is_empty()
        && rule.by_minute.is_empty()
        && rule.by_second.is_empty()
    {
        return Err("BYSETPOS needs another BYxxx part".into());
    }
    Ok(())
}

/// Check the series a write leaves behind (the MERGED record, so a patch
/// that only moves the start or the zone is checked too): a recurring
/// series starts on a whole second and every exclusion and inclusion
/// names one, so its occurrences, its EXDATE / RDATE lines (which RFC 5545
/// cannot write with a fraction) and its instance ids all compare
/// exactly; an all-day series' dates are date labels (UTC midnight). An
/// RDATE inclusion lies at or after DTSTART (the model keeps DTSTART the
/// first slot, RFC 5545 3.8.2.4), and in a zoned series reads back to
/// itself in the zone: a fold's second side has a wall clock that names
/// the first, so no civil key (a JMAP key, a CalDAV `RECURRENCE-ID`)
/// could address it.
pub fn check_series(s: &Series<'_>) -> Result<(), String> {
    if s.recurs() && s.start.subsec_nanosecond() != 0 {
        return Err("a recurring event must start on a whole second".into());
    }
    for (what, list) in [("exclusion", s.exdates), ("inclusion", s.rdates)] {
        if list.iter().any(|x| x.subsec_nanosecond() != 0) {
            return Err(format!("an {what} must name a whole second"));
        }
        if s.all_day && list.iter().any(|x| x.as_second().rem_euclid(86_400) != 0) {
            return Err(format!("an all-day series cannot keep a timed {what}"));
        }
    }
    for r in s.rdates {
        if *r < s.start {
            return Err("an RDATE inclusion precedes the series start".into());
        }
        if !s.all_day
            && !s.floating
            && let Some(tz) = &s.zone
            && crate::timeutil::local_to_instant(crate::timeutil::instant_to_local(*r, tz), tz)
                != Some(*r)
        {
            return Err(
                "an RDATE inclusion falls on the second side of a fold, which its wall clock cannot name"
                    .into(),
            );
        }
    }
    Ok(())
}

/// An end written as a DURATION (RFC 5545 3.3.6 / 3.8.2.5, RFC 8984
/// 1.4.6) rather than as an end instant: whole days are NOMINAL, added
/// to the start's wall clock in the event's zone and resolved there (a
/// gap past it, a fold to its earlier side), and the rest is exact time
/// added afterwards. So `P1D` from 12:00 the day before a spring-forward
/// ends at 12:00, where `PT24H` ends at 13:00. Weeks are folded into
/// days (`P1W` reads back as `P7D`, the same duration).
///
/// An event that stores one ([`crate::fixture::Event::duration`]) ends
/// every occurrence by it; one that stores none ends each occurrence
/// after the exact stored span (the DTEND rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nominal {
    pub days: i64,
    pub exact: jiff::SignedDuration,
}

impl Nominal {
    /// Parse `P[nW][nD][T[nH][nM][n[.f]S]]` (a leading `+` allowed, as
    /// RFC 5545 permits). Negative durations are refused: an event ends
    /// at or after its start.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let s = s.strip_prefix('+').unwrap_or(s);
        parse_iso8601_duration(s)?;
        let body = s.strip_prefix('P')?;
        let (date, time) = body.split_once('T').unwrap_or((body, ""));
        let days = if date.is_empty() {
            0
        } else {
            parse_iso8601_duration(&format!("P{date}"))?.as_secs() / 86400
        };
        let exact = if time.is_empty() {
            jiff::SignedDuration::ZERO
        } else {
            parse_iso8601_duration(&format!("PT{time}"))?
        };
        Some(Self { days, exact })
    }

    /// The end this duration gives a start at instant `at`, whose civil
    /// reading in `zone` (`None`: UTC) is `civil`: the written wall clock,
    /// which differs from `at`'s own reading only when the write landed
    /// in a gap. With no days the exact part is added to `at` directly,
    /// so a start on a fold's second side keeps that side.
    pub fn end_from(
        self,
        at: Timestamp,
        civil: jiff::civil::DateTime,
        zone: Option<&jiff::tz::TimeZone>,
    ) -> Option<Timestamp> {
        let base = if self.days == 0 {
            at
        } else {
            let target = civil
                .checked_add(jiff::Span::new().try_days(self.days).ok()?)
                .ok()?;
            match zone {
                Some(tz) => crate::timeutil::local_to_instant(target, tz)?,
                None => crate::timeutil::utc(target)?,
            }
        };
        base.checked_add(self.exact).ok()
    }

    /// The longest exact span this duration can take: the days at 24
    /// hours, the offset swing between its two ends (each within 26
    /// hours of its UTC reading), and the exact part.
    pub fn max_span(self) -> Option<jiff::SignedDuration> {
        if self.days == 0 {
            return Some(self.exact);
        }
        jiff::SignedDuration::from_hours(24)
            .checked_mul(i32::try_from(self.days).ok()?)?
            .checked_add(jiff::SignedDuration::from_hours(52))?
            .checked_add(self.exact)
    }

    /// The duration from `start` to `end` in `tz`: the most whole days
    /// whose resolved day anchor does not pass `end`, then the exact
    /// remainder from that anchor (so an Oslo 02:30 to 03:30 the next
    /// day across spring-forward is `P1D`, the day anchor resolving past
    /// the gap, not `P1DT1H`). [`Self::end_from`] gives `end` back.
    pub fn between(start: Timestamp, end: Timestamp, tz: Option<&jiff::tz::TimeZone>) -> Self {
        let civil = match tz {
            Some(tz) => crate::timeutil::instant_to_local(start, tz),
            None => crate::timeutil::civil_utc(start),
        };
        let end_date = match tz {
            Some(tz) => crate::timeutil::instant_to_local(end, tz).date(),
            None => crate::timeutil::civil_utc(end).date(),
        };
        let mut days = civil
            .date()
            .until(end_date)
            .map_or(0, |s| i64::from(s.get_days()))
            .max(0);
        while days > 0 {
            let candidate = Self {
                days,
                exact: jiff::SignedDuration::ZERO,
            };
            if let Some(anchor) = candidate.end_from(start, civil, tz)
                && anchor <= end
            {
                return Self {
                    days,
                    exact: end.duration_since(anchor),
                };
            }
            days -= 1;
        }
        Self::exact(end.duration_since(start).max(jiff::SignedDuration::ZERO))
    }

    /// An exact duration with no nominal days.
    pub fn exact(d: jiff::SignedDuration) -> Self {
        Self { days: 0, exact: d }
    }

    /// Whether this is a positive whole number of days (an all-day
    /// event's span; `PT24H` multiples count, all-day labels being UTC).
    pub fn is_whole_days(self) -> bool {
        let e = self.exact;
        self.days >= 0
            && e.subsec_nanos() == 0
            && e.as_secs() % 86400 == 0
            && (self.days > 0 || e.is_positive())
    }
}

impl std::fmt::Display for Nominal {
    /// `P{d}D` and / or `T{h}H{m}M{s}S` (exact hours may pass 24 across a
    /// fall-back day and are never folded into days); `PT0S` when empty.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.days <= 0 && self.exact <= jiff::SignedDuration::ZERO {
            return f.write_str("PT0S");
        }
        f.write_str("P")?;
        if self.days > 0 {
            write!(f, "{}D", self.days)?;
        }
        if self.exact > jiff::SignedDuration::ZERO {
            let mut secs = self.exact.as_secs();
            let nanos = self.exact.subsec_nanos();
            f.write_str("T")?;
            let hours = secs / 3600;
            if hours > 0 {
                write!(f, "{hours}H")?;
                secs %= 3600;
            }
            let minutes = secs / 60;
            if minutes > 0 || (hours > 0 && (secs % 60 > 0 || nanos > 0)) {
                write!(f, "{minutes}M")?;
                secs %= 60;
            }
            if nanos > 0 {
                let fraction = format!("{nanos:09}");
                write!(f, "{secs}.{}S", fraction.trim_end_matches('0'))?;
            } else if secs > 0 {
                write!(f, "{secs}S")?;
            }
        }
        Ok(())
    }
}

/// An ISO 8601 duration in the JSCalendar / RFC 5545 vocabulary (weeks,
/// days, hours, minutes, seconds with an optional fraction; no years or
/// calendar months) as an exact length, days counted at 24 hours.
pub fn parse_iso8601_duration(s: &str) -> Option<jiff::SignedDuration> {
    let components = s.strip_prefix('P')?;
    let (date, time) = match components.split_once('T') {
        Some((date, time)) if !time.is_empty() => (date, time),
        Some(_) => return None,
        None if !components.is_empty() => (components, ""),
        None => return None,
    };
    let (weeks, date) = duration_component(date, 'W')?;
    let (days, date) = duration_component(date, 'D')?;
    if !date.is_empty() {
        return None;
    }
    let (hours, time) = duration_component(time, 'H')?;
    let (minutes, time) = duration_component(time, 'M')?;
    let (seconds, nanos) = if time.is_empty() {
        (0, 0)
    } else {
        let seconds = time.strip_suffix('S')?;
        if let Some((whole, fraction)) = seconds.split_once('.') {
            if fraction.len() > 9 || fraction.ends_with('0') {
                return None;
            }
            let nanos = i32::try_from(duration_digits(fraction)?).ok()?
                * 10_i32.pow(9 - u32::try_from(fraction.len()).ok()?);
            (duration_digits(whole)?, nanos)
        } else {
            (duration_digits(seconds)?, 0)
        }
    };
    let total = weeks
        .checked_mul(604800)?
        .checked_add(days.checked_mul(86400)?)?
        .checked_add(hours.checked_mul(3600)?)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?;
    Some(jiff::SignedDuration::new(total, nanos))
}

fn duration_component(s: &str, suffix: char) -> Option<(i64, &str)> {
    match s.split_once(suffix) {
        Some((digits, rest)) => Some((duration_digits(digits)?, rest)),
        None => Some((0, s)),
    }
}

fn duration_digits(s: &str) -> Option<i64> {
    if s.bytes().all(|byte| byte.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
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
    pub by_year_day: Vec<i16>,
    pub by_week_no: Vec<i8>,
    pub by_hour: Vec<u8>,
    pub by_minute: Vec<u8>,
    pub by_second: Vec<u8>,
    pub by_set_pos: Vec<i16>,
    pub wkst: Option<Weekday>,
    /// Every part of the raw value this parse does not model or could
    /// not read, as written (`"FREQ=HOURLY"`, `"RSCALE=..."`, a malformed
    /// `"BYDAY=XX"`, a repeated key). Empty for a rule every projection
    /// and the expander understand in full.
    pub unmodelled: Vec<String>,
}

/// Parse a comma list whose every element passes `f`; `None` if any
/// element does not (the whole part is then unmodelled).
fn parse_list<T>(val: &str, f: impl Fn(&str) -> Option<T>) -> Option<Vec<T>> {
    val.split(',').map(|v| f(v.trim())).collect()
}

fn ranged<T: std::str::FromStr + PartialOrd + Default>(lo: T, hi: T) -> impl Fn(&str) -> Option<T> {
    move |s: &str| {
        let n: T = s.parse().ok()?;
        (n >= lo && n <= hi && n != T::default()).then_some(n)
    }
}

impl ParsedRule {
    /// Parse an RRULE value (without the leading `RRULE:`). Never fails:
    /// whatever it cannot model goes to [`Self::unmodelled`].
    pub fn parse(value: &str) -> Self {
        let mut out = Self::default();
        let mut seen: Vec<String> = Vec::new();
        for part in value.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((key, val)) = part.split_once('=') else {
                out.unmodelled.push(part.to_string());
                continue;
            };
            let key = key.trim().to_ascii_uppercase();
            if seen.contains(&key) {
                out.unmodelled.push(part.to_string());
                continue;
            }
            seen.push(key.clone());
            let val = val.trim();
            let ok = match key.as_str() {
                "FREQ" => {
                    out.freq = Frequency::parse(val);
                    out.freq.is_some()
                }
                "INTERVAL" => {
                    out.interval = val.parse().ok().filter(|n| *n >= 1);
                    out.interval.is_some()
                }
                "COUNT" => {
                    out.count = val.parse().ok().filter(|n| *n >= 1);
                    out.count.is_some()
                }
                "UNTIL" => {
                    out.until = Until::parse(val);
                    out.until.is_some()
                }
                "WKST" => {
                    out.wkst = Weekday::parse(val);
                    out.wkst.is_some()
                }
                "BYDAY" => parse_list(val, parse_by_day)
                    .map(|v| out.by_day = v)
                    .is_some(),
                "BYMONTHDAY" => parse_list(val, ranged(-31i8, 31))
                    .map(|v| out.by_month_day = v)
                    .is_some(),
                "BYMONTH" => parse_list(val, ranged(1u8, 12))
                    .map(|v| out.by_month = v)
                    .is_some(),
                "BYYEARDAY" => parse_list(val, ranged(-366i16, 366))
                    .map(|v| out.by_year_day = v)
                    .is_some(),
                "BYWEEKNO" => parse_list(val, ranged(-53i8, 53))
                    .map(|v| out.by_week_no = v)
                    .is_some(),
                "BYSETPOS" => parse_list(val, ranged(-366i16, 366))
                    .map(|v| out.by_set_pos = v)
                    .is_some(),
                // Zero is a valid hour, minute and second, so these skip
                // `ranged`'s non-zero rule.
                "BYHOUR" => parse_list(val, |s| s.parse::<u8>().ok().filter(|n| *n <= 23))
                    .map(|v| out.by_hour = v)
                    .is_some(),
                "BYMINUTE" => parse_list(val, |s| s.parse::<u8>().ok().filter(|n| *n <= 59))
                    .map(|v| out.by_minute = v)
                    .is_some(),
                "BYSECOND" => parse_list(val, |s| s.parse::<u8>().ok().filter(|n| *n <= 60))
                    .map(|v| out.by_second = v)
                    .is_some(),
                _ => false,
            };
            if !ok {
                out.unmodelled.push(part.to_string());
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
    fn list<T: ToString>(parts: &mut Vec<String>, key: &str, v: &[T]) {
        if !v.is_empty() {
            let tokens: Vec<String> = v.iter().map(T::to_string).collect();
            parts.push(format!("{key}={}", tokens.join(",")));
        }
    }
    list(&mut parts, "BYYEARDAY", &rule.by_year_day);
    list(&mut parts, "BYWEEKNO", &rule.by_week_no);
    list(&mut parts, "BYHOUR", &rule.by_hour);
    list(&mut parts, "BYMINUTE", &rule.by_minute);
    list(&mut parts, "BYSECOND", &rule.by_second);
    list(&mut parts, "BYSETPOS", &rule.by_set_pos);
    if let Some(w) = rule.wkst {
        parts.push(format!("WKST={}", w.rrule_token()));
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
        Some(
            ord.parse::<i32>()
                .ok()
                .filter(|n| *n != 0 && (-53..=53).contains(n))?,
        )
    };
    let weekday = Weekday::parse(day)?;
    Some(ByDay { ordinal, weekday })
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
        // The last second is floored before 1970 too (never the next one).
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=19690720", false, None),
            "FREQ=DAILY;UNTIL=19690720T235959Z"
        );
        // On the wire a floating bound in a fold takes the second side
        // and one in a gap the last second before it, the same cutoff
        // the range matcher admits: every instant reading at or before
        // the bound.
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20261025T023000", false, Some(&tz)),
            "FREQ=DAILY;UNTIL=20261025T013000Z"
        );
        assert_eq!(
            lower_rrule("FREQ=DAILY;UNTIL=20260329T023000", false, Some(&tz)),
            "FREQ=DAILY;UNTIL=20260329T005959Z"
        );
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
    fn models_the_whole_vocabulary_and_lists_the_rest() {
        let raw = "FREQ=MONTHLY;BYDAY=MO,TU;BYSETPOS=-1;WKST=SU;BYHOUR=9,17;COUNT=5";
        let r = ParsedRule::parse(raw);
        assert!(r.unmodelled.is_empty(), "{:?}", r.unmodelled);
        assert_eq!(r.by_set_pos, vec![-1]);
        assert_eq!(r.wkst, Some(Weekday::Su));
        assert_eq!(r.by_hour, vec![9, 17]);
        assert_eq!(ParsedRule::parse(&format_rrule(&r).unwrap()), r);
        let r = ParsedRule::parse("FREQ=HOURLY;COUNT=banana;X-NAME=1;BYDAY=MO,XX");
        assert_eq!(r.freq, None);
        assert_eq!(
            r.unmodelled,
            vec!["FREQ=HOURLY", "COUNT=banana", "X-NAME=1", "BYDAY=MO,XX"]
        );
        assert!(check_written_rule("FREQ=HOURLY", StartKind::Utc).is_err());
        assert!(check_written_rule("FREQ=WEEKLY;BYDAY=2MO", StartKind::Utc).is_err());
        assert!(check_written_rule("FREQ=MONTHLY;BYWEEKNO=2", StartKind::Utc).is_err());
        assert!(check_written_rule("FREQ=WEEKLY;BYMONTHDAY=2", StartKind::Utc).is_err());
        assert!(check_written_rule("FREQ=MONTHLY;BYSETPOS=1", StartKind::Utc).is_err());
        assert!(check_written_rule("FREQ=MONTHLY;BYDAY=MO;BYSETPOS=1", StartKind::Utc).is_ok());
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

    /// Whether a UTC event has a live occurrence overlapping the window.
    fn matches(
        s: Timestamp,
        e: Timestamp,
        rule: Option<&str>,
        rs: Option<Timestamp>,
        re: Option<Timestamp>,
    ) -> bool {
        let series = Series {
            start: s,
            end: e,
            all_day: false,
            zone: None,
            rule,
            exdates: &[],
            rdates: &[],
            duration: None,
            written: None,
            overrides: &NO_OVERRIDES,
            floating: false,
            end_floating: false,
            frame: None,
        };
        any_occurrence(&series, &jiff::tz::TimeZone::UTC, rs, re, overlaps)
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
    fn recurring_count_bounded_ends_at_its_last_occurrence() {
        // Ten Mondays from January 2024 end in March 2024.
        let s = utc_ymd_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let e = utc_ymd_hms(2024, 1, 1, 9, 30, 0).unwrap();
        assert!(!matches(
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

    fn at(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
        utc_ymd_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn starts(series: &Series<'_>, n: usize) -> Vec<Timestamp> {
        series.occurrences(None).take(n).map(|o| o.start).collect()
    }

    fn timed<'a>(start: Timestamp, end: Timestamp, zone: &str, rule: &'a str) -> Series<'a> {
        Series {
            start,
            end,
            all_day: false,
            zone: Some(jiff::tz::TimeZone::get(zone).unwrap()),
            rule: Some(rule),
            exdates: &[],
            rdates: &[],
            duration: None,
            written: None,
            overrides: &NO_OVERRIDES,
            floating: false,
            end_floating: false,
            frame: None,
        }
    }

    /// The design's acceptance case: an Oslo weekly series starting
    /// before the spring transition keeps its wall clock across it, an
    /// occurrence whose exact span crosses the transition ends after that
    /// span, and an excluded final occurrence is flagged, not replaced.
    #[test]
    fn oslo_weekly_series_across_dst_with_excluded_last_instance() {
        // Saturdays 23:00 Oslo (CET, 22:00Z), 8 hours, four occurrences;
        // the third (2026-03-28) runs across the 02:00 -> 03:00 gap.
        let ex = [at(2026, 4, 4, 21, 0)];
        let s = Series {
            exdates: &ex,
            rdates: &[],
            ..timed(
                at(2026, 3, 14, 22, 0),
                at(2026, 3, 15, 6, 0),
                "Europe/Oslo",
                "FREQ=WEEKLY;COUNT=4",
            )
        };
        let occ: Vec<Occurrence> = s.occurrences(None).collect();
        let got: Vec<(Timestamp, Timestamp, bool)> =
            occ.iter().map(|o| (o.start, o.end, o.excluded)).collect();
        assert_eq!(
            got,
            vec![
                (at(2026, 3, 14, 22, 0), at(2026, 3, 15, 6, 0), false),
                (at(2026, 3, 21, 22, 0), at(2026, 3, 22, 6, 0), false),
                // 23:00 CET still; ends 8 exact hours later (08:00 CEST).
                (at(2026, 3, 28, 22, 0), at(2026, 3, 29, 6, 0), false),
                // 23:00 CEST is 21:00Z; the EXDATE names it.
                (at(2026, 4, 4, 21, 0), at(2026, 4, 5, 5, 0), true),
            ]
        );
        // A window around the excluded night matches nothing; one at
        // 06:30 CEST on March 29 catches the crossing occurrence.
        let oslo = jiff::tz::TimeZone::get("Europe/Oslo").unwrap();
        assert!(!any_occurrence(
            &s,
            &oslo,
            Some(at(2026, 4, 4, 20, 0)),
            Some(at(2026, 4, 5, 6, 0)),
            overlaps
        ));
        assert!(any_occurrence(
            &s,
            &oslo,
            Some(at(2026, 3, 29, 4, 30)),
            Some(at(2026, 3, 29, 4, 40)),
            overlaps
        ));
    }

    /// Gap resolution reorders civil readings; emission stays in instant
    /// order, and two readings on one instant are one occurrence that
    /// COUNT counts once.
    #[test]
    fn gap_readings_are_ordered_and_collapse() {
        let s = timed(
            at(2026, 3, 29, 0, 0),
            at(2026, 3, 29, 0, 10),
            "Europe/Oslo",
            "FREQ=DAILY;BYHOUR=1,2,3;BYMINUTE=0,30;COUNT=5",
        );
        let occ: Vec<Occurrence> = s.occurrences(None).collect();
        let got: Vec<Timestamp> = occ.iter().map(|o| o.start).collect();
        // 01:00, 01:30, then 02:00 / 03:00 (one instant), then 02:30 /
        // 03:30 (one instant), then the next day's 01:00.
        assert_eq!(
            got,
            vec![
                at(2026, 3, 29, 0, 0),
                at(2026, 3, 29, 0, 30),
                at(2026, 3, 29, 1, 0),
                at(2026, 3, 29, 1, 30),
                at(2026, 3, 29, 23, 0),
            ]
        );
        assert_eq!(occ[2].civil.len(), 2);
        assert!(got.windows(2).all(|w| w[0] < w[1]));
    }

    /// A DTSTART on the second side of a fold keeps its instant and is
    /// the first occurrence; no generated reading precedes it.
    #[test]
    fn later_fold_seed_is_kept() {
        // 2026-10-25 02:30 CET (+01:00) is 01:30Z, the second 02:30.
        let s = timed(
            at(2026, 10, 25, 1, 30),
            at(2026, 10, 25, 1, 45),
            "Europe/Oslo",
            "FREQ=DAILY;COUNT=2",
        );
        assert_eq!(
            starts(&s, 5),
            vec![at(2026, 10, 25, 1, 30), at(2026, 10, 26, 1, 30)]
        );
        let one = timed(
            at(2026, 10, 25, 1, 30),
            at(2026, 10, 25, 1, 45),
            "Europe/Oslo",
            "FREQ=DAILY;BYMINUTE=30,45;COUNT=1",
        );
        assert_eq!(starts(&one, 5), vec![at(2026, 10, 25, 1, 30)]);
    }

    /// Invalid dates are skipped and do not count; BYSETPOS selects over
    /// the whole month before the DTSTART clip; BYSECOND=60 reads as 59.
    #[test]
    fn invalid_dates_setpos_and_leap_seconds() {
        let utc = |rule| Series {
            start: at(2026, 1, 30, 9, 0),
            end: at(2026, 1, 30, 10, 0),
            all_day: false,
            zone: None,
            rule: Some(rule),
            exdates: &[],
            rdates: &[],
            duration: None,
            written: None,
            overrides: &NO_OVERRIDES,
            floating: false,
            end_floating: false,
            frame: None,
        };
        assert_eq!(
            starts(&utc("FREQ=MONTHLY;COUNT=3"), 5),
            vec![
                at(2026, 1, 30, 9, 0),
                at(2026, 3, 30, 9, 0),
                at(2026, 4, 30, 9, 0)
            ]
        );
        // Last weekday of each month; January's is the 30th itself.
        assert_eq!(
            starts(
                &utc("FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1;COUNT=3"),
                5
            ),
            vec![
                at(2026, 1, 30, 9, 0),
                at(2026, 2, 27, 9, 0),
                at(2026, 3, 31, 9, 0)
            ]
        );
        // First Monday: January's (the 5th) precedes DTSTART and is not
        // replaced by a later January Monday.
        let first_monday = Series {
            start: at(2026, 1, 5, 9, 0),
            ..utc("FREQ=MONTHLY;BYDAY=MO;BYSETPOS=1;COUNT=2")
        };
        assert_eq!(
            starts(&first_monday, 5),
            vec![at(2026, 1, 5, 9, 0), at(2026, 2, 2, 9, 0)]
        );
        let leap = utc("FREQ=DAILY;BYSECOND=60;COUNT=2");
        assert_eq!(
            starts(&leap, 5),
            vec![
                at(2026, 1, 30, 9, 0),
                at(2026, 1, 30, 9, 0) + jiff::SignedDuration::from_secs(59)
            ]
        );
    }

    /// YEARLY BYWEEKNO takes the days of the calendar year inside the
    /// named weeks, pinned with BYSETPOS and INTERVAL.
    #[test]
    fn byweekno_partitions_by_calendar_year() {
        let s = Series {
            start: at(2024, 12, 30, 9, 0),
            end: at(2024, 12, 30, 10, 0),
            all_day: false,
            zone: None,
            rule: Some("FREQ=YEARLY;BYWEEKNO=1;BYDAY=MO,TU,WE,TH,FR,SA,SU;BYSETPOS=-1;COUNT=3"),
            exdates: &[],
            rdates: &[],
            duration: None,
            written: None,
            overrides: &NO_OVERRIDES,
            floating: false,
            end_floating: false,
            frame: None,
        };
        // Week 1 of 2025 is 2024-12-30 .. 2025-01-05; in calendar 2024 its
        // last day there is the 31st, in 2025 the 5th; week 1 of 2026
        // starts 2025-12-29, so 2025's last such day is the 31st.
        assert_eq!(
            starts(&s, 5),
            vec![
                at(2024, 12, 30, 9, 0),
                at(2024, 12, 31, 9, 0),
                at(2025, 12, 31, 9, 0)
            ]
        );
        let every_other = Series {
            rule: Some("FREQ=YEARLY;INTERVAL=2;BYWEEKNO=1;BYDAY=MO;COUNT=3"),
            ..s
        };
        // Mondays of a week 1 inside 2024, 2026 (none: its week 1
        // Monday is 2025-12-29, and 2026-12-28 is week 53), 2028, 2030
        // (week 1 of 2031 starts Monday 2030-12-30).
        assert_eq!(
            starts(&every_other, 5),
            vec![
                at(2024, 12, 30, 9, 0),
                at(2028, 1, 3, 9, 0),
                at(2030, 12, 30, 9, 0)
            ]
        );
    }

    /// A rule whose filters never meet ends, with or without a window.
    #[test]
    fn empty_rules_terminate() {
        let s = Series {
            start: at(2026, 1, 5, 9, 0),
            end: at(2026, 1, 5, 10, 0),
            all_day: false,
            zone: None,
            rule: Some("FREQ=DAILY;INTERVAL=7;BYDAY=TU"),
            exdates: &[],
            rdates: &[],
            duration: None,
            written: None,
            overrides: &NO_OVERRIDES,
            floating: false,
            end_floating: false,
            frame: None,
        };
        assert_eq!(starts(&s, 5), vec![at(2026, 1, 5, 9, 0)]);
        assert!(!matches(
            s.start,
            s.end,
            s.rule,
            Some(at(2030, 1, 1, 0, 0)),
            None
        ));
    }

    /// An endless series seeks straight to a far window.
    #[test]
    fn endless_series_seeks() {
        assert!(matches(
            at(2000, 1, 3, 9, 0),
            at(2000, 1, 3, 9, 30),
            Some("FREQ=DAILY"),
            Some(at(9000, 6, 1, 0, 0)),
            Some(at(9000, 6, 2, 0, 0))
        ));
    }

    #[test]
    fn instance_ids_round_trip_and_reserve_their_shape() {
        let s = timed(
            at(2026, 3, 14, 22, 0),
            at(2026, 3, 15, 6, 0),
            "Europe/Oslo",
            "FREQ=WEEKLY",
        );
        let third = s.occurrences(None).nth(2).unwrap();
        let id = instance_id("ev-1", &third);
        assert_eq!(id, "ev-1_20260328T220000Z");
        let (master, stamp) = split_instance_id(&id).unwrap();
        assert_eq!(master, "ev-1");
        assert_eq!(s.occurrence_at(&stamp), Some(third));
        assert!(
            s.occurrence_at(&Stamp::Utc(at(2026, 3, 28, 21, 0)))
                .is_none()
        );
        assert!(is_reserved_instance_id("a_b_20260101"));
        assert!(!is_reserved_instance_id("mock-event-3"));
        assert!(!is_reserved_instance_id("_20260101"));
        // A floating series' slot is its civil key, without `Z`.
        assert_eq!(
            split_instance_id("ev-1_20261025T023000"),
            Some((
                "ev-1",
                Stamp::Floating(jiff::civil::date(2026, 10, 25).at(2, 30, 0, 0))
            ))
        );
    }

    #[test]
    fn caldav_point_rule_only_for_zero_length() {
        let p = at(2026, 1, 1, 9, 0);
        assert!(overlaps_caldav((p, p), Some(p), Some(at(2026, 1, 2, 0, 0))));
        assert!(!overlaps((p, p), Some(p), Some(at(2026, 1, 2, 0, 0))));
    }
}
