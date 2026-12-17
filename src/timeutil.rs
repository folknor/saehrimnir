//! UTC time helpers shared across the protocol layers.
//!
//! Every timestamp in the fixture and on every wire is UTC, so the
//! conversions between `jiff::Timestamp` (an instant) and
//! `jiff::civil::DateTime` (a wall-clock reading) go through the fixed
//! UTC offset. Where a client names a zone ([`resolve_zone`]), the
//! rules come from the tzdb compiled into the binary, never the
//! host's zoneinfo, so the mock behaves identically on hosts that ship
//! none.
//!
//! Every timestamp the mock READS - authored or client-sent - is
//! lexed once by [`parse_parts`]; the per-protocol rules on top decide
//! what the pieces mean.

use jiff::Timestamp;
use jiff::civil;
use jiff::tz::Offset;

/// Interpret a civil datetime as UTC. `None` when the instant falls
/// outside `Timestamp`'s representable range.
pub fn utc(dt: civil::DateTime) -> Option<Timestamp> {
    Offset::UTC.to_timestamp(dt).ok()
}

/// Midnight UTC on the given civil date.
pub fn utc_midnight(d: civil::Date) -> Option<Timestamp> {
    utc(d.at(0, 0, 0, 0))
}

/// The UTC wall-clock reading of an instant.
pub fn civil_utc(ts: Timestamp) -> civil::DateTime {
    Offset::UTC.to_datetime(ts)
}

/// The whole Unix second containing this instant. Jiff truncates toward
/// zero, which puts a pre-epoch fraction in the following second.
pub(crate) fn floor_second(ts: Timestamp) -> i64 {
    ts.as_second() - i64::from(ts.subsec_nanosecond() < 0)
}

/// Render an instant as an RFC 2822 date-time, the form a mail `Date:`
/// header takes: `Thu, 15 Jan 2026 10:00:00 +0000`. Spelled out via
/// `strftime` rather than `jiff::fmt::rfc2822` because that printer
/// emits an unpadded day and the `-0000` unknown-offset marker, and
/// both of those are visible in the byte-stable wire transcripts the
/// IMAP and Graph tests pin.
pub fn rfc2822(ts: Timestamp) -> String {
    ts.strftime("%a, %d %b %Y %H:%M:%S +0000").to_string()
}

/// Render a WALL-CLOCK instant (request log, SMTP submission log):
/// RFC 3339 UTC with exactly nine fractional digits,
/// `2026-01-15T10:00:00.100000000Z`. Fixed width rather than jiff's
/// shortest form because the shortest form does not sort as text
/// (`...00Z` sorts after `...00.5Z`, `.1Z` after `.12Z`), and a
/// harness script ordering or slicing these strings must not have to
/// parse them first. Nine digits is lossless.
pub fn wall_clock(ts: Timestamp) -> String {
    format!("{ts:.9}")
}

/// serde `serialize_with` adapter for [`wall_clock`].
pub fn serialize_wall_clock<S: serde::Serializer>(ts: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&format_args!("{ts:.9}"))
}

/// What follows the clock in an RFC 3339-shaped date-time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suffix {
    /// `Z` (or `z`; see [`Parts::canonical_case`]).
    Z,
    /// A numeric `+HH:MM` / `-HH:MM` offset.
    Offset(Offset),
    /// Nothing: a wall-clock reading with no zone of its own.
    None,
}

/// The lexical pieces of one strict `YYYY-MM-DDTHH:MM:SS[.f][suffix]`
/// date-time, before any protocol gives it a zone meaning.
///
/// This is the ONE syntax check every timestamp the mock reads goes
/// through, authored or client-sent. jiff's own parser is a superset
/// of RFC 3339 (space separator, missing seconds or minutes, comma
/// fraction, ISO basic forms, RFC 9557 annotations) with no strict
/// mode, so the shape is checked here by hand and jiff only
/// range-checks the fields. What the pieces MEAN - whether a suffix is
/// required, which suffix, what zone a bare reading is in, whether the
/// fraction is kept - is each caller's protocol rule, deliberately not
/// decided here: a filter bound must keep its fraction where a stored
/// authored instant drops it, and a Graph write resolves a bare
/// reading through its `timeZone` where a JMAP query reads it in the
/// query's zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    /// The clock reading, fraction included (first nine digits).
    pub civil: civil::DateTime,
    pub suffix: Suffix,
    /// How many fraction digits the text carried (0 = none). Can
    /// exceed nine; [`Parts::civil`] then holds only the first nine.
    pub fraction_digits: usize,
    /// The fraction is absent or ends in a non-zero digit - the
    /// normalised form RFC 8620 1.4 and RFC 8984 1.4.4 require.
    pub fraction_normalized: bool,
    /// The `T` separator and any `Z` are upper case.
    pub canonical_case: bool,
}

impl Parts {
    /// The instant, when the text carried its own offset.
    pub fn instant(&self) -> Option<Timestamp> {
        let off = match self.suffix {
            Suffix::Z => Offset::UTC,
            Suffix::Offset(o) => o,
            Suffix::None => return None,
        };
        off.to_timestamp(self.civil).ok()
    }
}

/// Split `s` into [`Parts`], or say why it is not a strict
/// `YYYY-MM-DDTHH:MM:SS[.digits][Z|+HH:MM|-HH:MM]`. A leap second
/// (`SS = 60`) is refused: jiff would fold it onto `:59`, changing the
/// instant.
pub fn parse_parts(s: &str) -> Result<Parts, String> {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    let shape_ok = b.len() >= 19
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && matches!(b[10], b'T' | b't')
        && digits(11..13)
        && b[13] == b':'
        && digits(14..16)
        && b[16] == b':'
        && digits(17..19);
    if !shape_ok {
        return Err("not an RFC 3339 date-time (YYYY-MM-DDTHH:MM:SS)".into());
    }
    if &b[17..19] == b"60" {
        return Err("leap second (:60) is not supported".into());
    }
    let mut i = 19;
    let mut fraction_digits = 0;
    let mut nanos: i32 = 0;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        i = start;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        fraction_digits = i - start;
        if fraction_digits == 0 {
            return Err("fraction separator '.' with no digits".into());
        }
        for k in 0..9 {
            let d = if k < fraction_digits {
                i32::from(b[start + k] - b'0')
            } else {
                0
            };
            nanos = nanos * 10 + d;
        }
    }
    let fraction_normalized = fraction_digits == 0 || b[i - 1] != b'0';
    let rest = &s[i..];
    let rb = rest.as_bytes();
    let suffix = match rest {
        "" => Suffix::None,
        "Z" | "z" => Suffix::Z,
        _ if rb.len() == 6
            && matches!(rb[0], b'+' | b'-')
            && rb[1..3].iter().all(u8::is_ascii_digit)
            && rb[3] == b':'
            && rb[4..6].iter().all(u8::is_ascii_digit) =>
        {
            let h = i32::from((rb[1] - b'0') * 10 + (rb[2] - b'0'));
            let m = i32::from((rb[4] - b'0') * 10 + (rb[5] - b'0'));
            if h > 23 || m > 59 {
                return Err("offset out of range".into());
            }
            let secs = (h * 3600 + m * 60) * if rb[0] == b'-' { -1 } else { 1 };
            Suffix::Offset(Offset::from_seconds(secs).map_err(|e| e.to_string())?)
        }
        _ => return Err("suffix must be Z, +HH:MM / -HH:MM, or nothing".into()),
    };
    let base: civil::DateTime = s[..19]
        .replace('t', "T")
        .parse()
        .map_err(|e: jiff::Error| e.to_string())?;
    let civil = base
        .with()
        .subsec_nanosecond(nanos)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(Parts {
        civil,
        suffix,
        fraction_digits,
        fraction_normalized,
        canonical_case: b[10] == b'T' && rest != "z",
    })
}

/// Parse an AUTHORED timestamp (fixture file, change script, Lua
/// builder argument, admin control-plane text) as strict RFC 3339
/// `date-time` and drop any fraction, so every authored instant is a
/// whole second. Any fraction digit count is accepted (RFC 3339 sets
/// no limit; the digits are discarded anyway); an offset is required.
///
/// An authored timestamp may instead be RELATIVE to the process time
/// anchor ([`time_anchor`]): `start`, or `start` followed by `-` / `+`
/// and one or more `<digits><unit>` terms with units `w` (7 days), `d`
/// (24 hours), `h`, `m`, `s`, each at most once and in that order -
/// `start-2d3h` is two days and three hours before the anchor. Days are
/// fixed 24-hour spans (the anchor is an instant, it has no zone).
pub fn parse_authored(s: &str) -> Result<Timestamp, String> {
    if s.starts_with("start") {
        return parse_relative(s, time_anchor());
    }
    let p = parse_parts(s)?;
    let ts = p
        .instant()
        .ok_or_else(|| "offset must be Z or +HH:MM / -HH:MM".to_string())?;
    Timestamp::from_second(ts.as_second()).map_err(|e| e.to_string())
}

/// The instant relative authored timestamps resolve against, fixed once
/// per process. `--time-anchor` sets it before the fixture loads; if
/// nothing set it, the first relative timestamp read pins it to the
/// current time, whole seconds. A fixture with only absolute timestamps
/// never reads it, so its output stays byte-stable.
static TIME_ANCHOR: std::sync::OnceLock<Timestamp> = std::sync::OnceLock::new();

/// Pin the time anchor (fraction dropped). Fails if it was already fixed
/// - by an earlier call or by a relative timestamp read before it.
pub fn set_time_anchor(ts: Timestamp) -> Result<(), String> {
    let whole = Timestamp::from_second(ts.as_second()).map_err(|e| e.to_string())?;
    TIME_ANCHOR
        .set(whole)
        .map_err(|_| "time anchor already fixed".to_string())
}

/// The process time anchor; see [`TIME_ANCHOR`].
pub fn time_anchor() -> Timestamp {
    *TIME_ANCHOR.get_or_init(|| {
        Timestamp::from_second(Timestamp::now().as_second()).expect("current time in range")
    })
}

/// Resolve a relative authored timestamp (see [`parse_authored`])
/// against `anchor`.
pub fn parse_relative(s: &str, anchor: Timestamp) -> Result<Timestamp, String> {
    let rest = s
        .strip_prefix("start")
        .ok_or_else(|| "relative timestamp must begin with `start`".to_string())?;
    if rest.is_empty() {
        return Ok(anchor);
    }
    let (sign, mut terms) = match rest.split_at(1) {
        ("-", t) => (-1i64, t),
        ("+", t) => (1i64, t),
        _ => return Err("expected `-` or `+` after `start`".into()),
    };
    if terms.is_empty() {
        return Err("expected an offset such as 2d3h after the sign".into());
    }
    const UNITS: [(char, i64); 5] = [
        ('w', 604_800),
        ('d', 86_400),
        ('h', 3_600),
        ('m', 60),
        ('s', 1),
    ];
    let mut next_unit = 0;
    let mut total: i64 = 0;
    while !terms.is_empty() {
        let n_len = terms.bytes().take_while(u8::is_ascii_digit).count();
        if n_len == 0 {
            return Err(format!("expected digits in relative offset at {terms:?}"));
        }
        let n: i64 = terms[..n_len]
            .parse()
            .map_err(|_| format!("relative offset {:?} too large", &terms[..n_len]))?;
        let unit = terms[n_len..]
            .chars()
            .next()
            .ok_or_else(|| "relative offset term missing its unit (w, d, h, m, s)".to_string())?;
        let idx = UNITS[next_unit..]
            .iter()
            .position(|(u, _)| *u == unit)
            .map(|i| i + next_unit)
            .ok_or_else(|| {
                format!("unit {unit:?} unknown, repeated or out of order (w, d, h, m, s)")
            })?;
        total = n
            .checked_mul(UNITS[idx].1)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(|| "relative offset too large".to_string())?;
        next_unit = idx + 1;
        terms = &terms[n_len + unit.len_utf8()..];
    }
    let secs = anchor
        .as_second()
        .checked_add(sign * total)
        .ok_or_else(|| "relative timestamp out of range".to_string())?;
    Timestamp::from_second(secs).map_err(|e| e.to_string())
}

/// [`parse_parts`] for CLIENT wire input: at most nine fraction digits
/// (the most an instant here can hold; a longer fraction would be
/// silently cut, so it is refused instead). The fraction is KEPT -
/// unlike [`parse_authored`] - because a client bound must compare at
/// the precision it was sent, and a client write is stored as sent.
pub fn parse_wire_parts(s: &str) -> Result<Parts, String> {
    let p = parse_parts(s)?;
    if p.fraction_digits > 9 {
        return Err("more than nine fraction digits".into());
    }
    Ok(p)
}

/// A client RFC 3339 instant that must carry its own offset (`Z` or
/// numeric), fraction kept.
pub fn parse_wire_instant(s: &str) -> Result<Timestamp, String> {
    parse_wire_parts(s)?
        .instant()
        .ok_or_else(|| "date-time must carry an offset (Z or +HH:MM)".into())
}

/// RFC 8620 1.4 `UTCDate`: a [`parse_wire_parts`] date-time whose
/// `T` and `Z` are upper case, whose offset is exactly `Z` (`+00:00`
/// names the same instant but is not a `UTCDate`), and whose fraction,
/// if any, is non-zero and has no trailing zero.
pub fn parse_utc_date(s: &str) -> Result<Timestamp, String> {
    let p = parse_wire_parts(s)?;
    if p.suffix != Suffix::Z || !p.canonical_case {
        return Err("UTCDate must end in an upper-case Z with an upper-case T".into());
    }
    if !p.fraction_normalized {
        return Err("UTCDate fraction must be omitted when zero and carry no trailing zero".into());
    }
    p.instant().ok_or_else(|| "UTCDate out of range".into())
}

/// RFC 8984 1.4.4 `LocalDateTime`: a [`parse_wire_parts`] date-time
/// with NO suffix, an upper-case `T`, and a normalised fraction.
pub fn parse_local_date_time(s: &str) -> Result<civil::DateTime, String> {
    let p = parse_wire_parts(s)?;
    if p.suffix != Suffix::None {
        return Err("LocalDateTime carries no offset or Z".into());
    }
    if !p.canonical_case {
        return Err("LocalDateTime separator must be an upper-case T".into());
    }
    if !p.fraction_normalized {
        return Err(
            "LocalDateTime fraction must be omitted when zero and carry no trailing zero".into(),
        );
    }
    Ok(p.civil)
}

/// Which zone-id vocabularies [`resolve_zone`] accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneIds {
    /// IANA ids only (JMAP, Google Calendar).
    Iana,
    /// IANA ids plus Windows ids (Microsoft Graph), the latter mapped
    /// through CLDR's territory-001 row (`src/windows_zones.rs`).
    IanaAndWindows,
}

/// Resolve a client-named time zone to its rules. The database is the
/// one compiled into the binary (jiff `tzdb-bundle-always`, system
/// zoneinfo disabled), so the answer does not depend on the host.
/// `None` for a name the vocabulary does not know.
pub fn resolve_zone(name: &str, ids: ZoneIds) -> Option<jiff::tz::TimeZone> {
    if matches!(name, "UTC" | "Etc/UTC") {
        return Some(jiff::tz::TimeZone::UTC);
    }
    if ids == ZoneIds::IanaAndWindows
        && let Ok(i) =
            crate::windows_zones::WINDOWS_TO_IANA.binary_search_by(|(w, _)| (*w).cmp(name))
    {
        return jiff::tz::TimeZone::get(crate::windows_zones::WINDOWS_TO_IANA[i].1).ok();
    }
    jiff::tz::TimeZone::get(name).ok()
}

/// The instant a wall-clock reading names in `tz`. A reading in a DST
/// gap or fold resolves with jiff's `compatible` rule (gap: the later
/// side; fold: the earlier occurrence), the RFC 5545 / Temporal
/// convention calendar servers follow.
pub fn local_to_instant(dt: civil::DateTime, tz: &jiff::tz::TimeZone) -> Option<Timestamp> {
    tz.to_ambiguous_timestamp(dt).compatible().ok()
}

/// A wall clock a client WROTE in `tz` (`None`: UTC): the instant it
/// names ([`local_to_instant`]), and the written clock itself when that
/// instant reads back as a different clock - a DST gap, the only case -
/// so the event can keep the clock its recurrence is anchored to
/// (`Event::written_start`). `None` out of range.
pub fn written_instant(
    local: civil::DateTime,
    tz: Option<&jiff::tz::TimeZone>,
) -> Option<(Timestamp, Option<civil::DateTime>)> {
    let Some(tz) = tz else {
        return Some((utc(local)?, None));
    };
    let at = local_to_instant(local, tz)?;
    Some((at, (instant_to_local(at, tz) != local).then_some(local)))
}

/// The instant an AUTHORED wall-clock reading names in `tz`, refusing a
/// reading that falls in a DST gap. Fixtures write a zoned event's time
/// as that zone's wall clock; a gap reading names no wall time the zone
/// ever shows, and resolving it (as [`local_to_instant`] does for wire
/// input) would silently author a different clock time than the one
/// written, which a recurring series then repeats every week. A fold
/// reading resolves to the earlier occurrence, as on the wire.
pub fn authored_local_to_instant(
    dt: civil::DateTime,
    tz: &jiff::tz::TimeZone,
) -> Result<Timestamp, String> {
    let ambiguous = tz.to_ambiguous_timestamp(dt);
    if matches!(ambiguous.offset(), jiff::tz::AmbiguousOffset::Gap { .. }) {
        return Err(format!(
            "{dt} does not exist in {} (a daylight-saving gap)",
            tz.iana_name().unwrap_or("its zone")
        ));
    }
    ambiguous.compatible().map_err(|e| e.to_string())
}

/// The wall clock `tz` shows at `ts`: the inverse of
/// [`local_to_instant`] for every instant (a fold's second occurrence
/// shows the same digits as its first, so a bare local reading cannot
/// tell them apart).
pub fn instant_to_local(ts: Timestamp, tz: &jiff::tz::TimeZone) -> civil::DateTime {
    tz.to_datetime(ts)
}

/// The IANA name an event stores for a resolved client zone, or `None`
/// for UTC (an event with no zone is a UTC event, so storing `"UTC"`
/// would make two spellings of one state).
pub fn stored_zone_name(tz: &jiff::tz::TimeZone) -> Option<String> {
    match tz.iana_name() {
        None | Some("UTC" | "Etc/UTC") => None,
        Some(name) => Some(name.to_string()),
    }
}

/// A UTC instant from its calendar/clock components. `None` on an
/// invalid date (e.g. February 30) or an out-of-range instant.
pub fn ymd_hms(year: i16, month: i8, day: i8, hour: i8, min: i8, sec: i8) -> Option<Timestamp> {
    let d = civil::Date::new(year, month, day).ok()?;
    utc(d.at(hour, min, sec, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture instants render one of two ways: `format!("{ts:.0}")`
    /// for the second-precision `UTCDate` wire shapes (JMAP
    /// `receivedAt`, Graph `dateTime`, gcal `dateTime`), and bare
    /// `Display` for `/test/snapshot-state`. Pin both: a change in
    /// either moves bytes that harness scripts match on. (Wall-clock
    /// fields use `wall_clock`, pinned separately.)
    #[test]
    fn display_forms_are_the_ones_the_wire_expects() {
        let ts = ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        assert_eq!(format!("{ts:.0}"), "2026-01-15T10:00:00Z");
        assert_eq!(ts.to_string(), "2026-01-15T10:00:00Z");

        // A sub-second instant: `.0` truncates, plain Display keeps the
        // fraction. Authored instants are whole seconds
        // (`parse_authored`), so only an instant a protocol write path
        // stored can show the difference.
        let sub = ts
            .checked_add(jiff::SignedDuration::from_millis(100))
            .unwrap();
        assert_eq!(format!("{sub:.0}"), "2026-01-15T10:00:00Z");
        assert_eq!(sub.to_string(), "2026-01-15T10:00:00.1Z");
    }

    #[test]
    fn wall_clock_is_fixed_width_nine_digits() {
        let ts = ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        assert_eq!(wall_clock(ts), "2026-01-15T10:00:00.000000000Z");
        let sub = ts
            .checked_add(jiff::SignedDuration::from_millis(100))
            .unwrap();
        assert_eq!(wall_clock(sub), "2026-01-15T10:00:00.100000000Z");
        // Fixed width sorts as text in instant order.
        assert!(wall_clock(ts) < wall_clock(sub));
    }

    #[test]
    fn parse_relative_offsets_from_the_anchor() {
        let a = ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        let at = |s| parse_relative(s, a);
        assert_eq!(at("start"), Ok(a));
        assert_eq!(
            at("start-2d3h"),
            ymd_hms(2026, 1, 13, 7, 0, 0).ok_or(String::new())
        );
        assert_eq!(
            at("start+1w30s"),
            ymd_hms(2026, 1, 22, 10, 0, 30).ok_or(String::new())
        );
        assert_eq!(
            at("start-90m"),
            ymd_hms(2026, 1, 15, 8, 30, 0).ok_or(String::new())
        );
        for bad in [
            "start-",
            "start2d",
            "start-2",
            "start-h",
            "start-3h2d",
            "start-1d1d",
            "start-1y",
            "start -1d",
            "start-99999999999999999999s",
        ] {
            assert!(at(bad).is_err(), "{bad}");
        }
        // Through parse_authored: resolved against the process anchor.
        let anchor = time_anchor();
        assert_eq!(
            parse_authored("start-1h"),
            Ok(Timestamp::from_second(anchor.as_second() - 3600).unwrap())
        );
    }

    #[test]
    fn parse_authored_accepts_rfc3339_and_drops_the_fraction() {
        let want = ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        for ok in [
            "2026-01-15T10:00:00Z",
            "2026-01-15t10:00:00z",
            "2026-01-15T10:00:00.5Z",
            "2026-01-15T10:00:00.123456789012Z",
            "2026-01-15T12:00:00+02:00",
            "2026-01-15T09:00:00.999-01:00",
        ] {
            assert_eq!(parse_authored(ok), Ok(want), "{ok}");
        }
    }

    #[test]
    fn parse_authored_refuses_what_jiff_alone_would_accept() {
        for bad in [
            "2026-01-15 10:00:00Z",
            "2026-01-15T10:00Z",
            "2026-01-15T10Z",
            "2026-01-15T10:00:00,5Z",
            "2026-01-15T10:00:00.Z",
            "20260115T100000Z",
            "2026-01-15T10:00:00Z[UTC]",
            "2026-01-15T10:00:00",
            "2026-01-15T10:00:00+0200",
            "2026-12-31T23:59:60Z",
            "2026-02-30T10:00:00Z",
        ] {
            assert!(parse_authored(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn wire_parts_keep_the_fraction_and_cap_it_at_nine_digits() {
        let p = parse_wire_parts("2026-01-15T10:00:00.0000000").unwrap();
        assert_eq!(p.suffix, Suffix::None);
        assert_eq!(p.fraction_digits, 7);
        assert!(!p.fraction_normalized);
        assert_eq!(p.instant(), None);
        let t = parse_wire_instant("2026-01-15T10:00:00.25+01:00").unwrap();
        let want = ymd_hms(2026, 1, 15, 9, 0, 0)
            .unwrap()
            .checked_add(jiff::SignedDuration::from_millis(250))
            .unwrap();
        assert_eq!(t, want);
        assert!(parse_wire_parts("2026-01-15T10:00:00.1234567890Z").is_err());
        assert!(parse_wire_instant("2026-01-15T10:00:00").is_err());
        assert!(parse_wire_parts("2026-01-15 10:00:00Z").is_err());
        assert!(parse_wire_parts("2026-01-15T10:00:00+24:00").is_err());
    }

    #[test]
    fn utc_date_is_rfc8620_exactly() {
        assert!(parse_utc_date("2026-01-15T10:00:00Z").is_ok());
        assert!(parse_utc_date("2026-01-15T10:00:00.5Z").is_ok());
        for bad in [
            "2026-01-15T10:00:00+00:00",
            "2026-01-15T10:00:00z",
            "2026-01-15t10:00:00Z",
            "2026-01-15T10:00:00.0Z",
            "2026-01-15T10:00:00.50Z",
            "2026-01-15T10:00:00",
        ] {
            assert!(parse_utc_date(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_date_time_has_no_suffix() {
        assert!(parse_local_date_time("2026-01-15T10:00:00").is_ok());
        assert!(parse_local_date_time("2026-01-15T10:00:00Z").is_err());
        assert!(parse_local_date_time("2026-01-15T10:00:00.10").is_err());
    }

    /// Zone names resolve against the bundled database, Windows ids
    /// only where the caller's vocabulary includes them.
    #[test]
    fn zones_resolve_from_the_bundled_tzdb() {
        let winter = civil::date(2026, 1, 15).at(10, 0, 0, 0);
        let oslo = resolve_zone("Europe/Oslo", ZoneIds::Iana).unwrap();
        assert_eq!(
            local_to_instant(winter, &oslo),
            ymd_hms(2026, 1, 15, 9, 0, 0)
        );
        let w = resolve_zone("W. Europe Standard Time", ZoneIds::IanaAndWindows).unwrap();
        assert_eq!(local_to_instant(winter, &w), ymd_hms(2026, 1, 15, 9, 0, 0));
        assert!(resolve_zone("W. Europe Standard Time", ZoneIds::Iana).is_none());
        assert!(resolve_zone("Mars/Olympus", ZoneIds::IanaAndWindows).is_none());
        assert_eq!(
            resolve_zone("UTC", ZoneIds::Iana).map(|tz| local_to_instant(winter, &tz)),
            Some(ymd_hms(2026, 1, 15, 10, 0, 0))
        );
    }

    /// An authored wall clock in a DST gap is refused (02:30 on the
    /// spring-forward night never shows in Oslo); a fold reading takes the
    /// earlier occurrence; the inverse renders the wall clock back. The
    /// stored name of a UTC zone is none, of a Windows id its IANA zone.
    #[test]
    fn authored_wall_clocks_and_stored_zone_names() {
        let oslo = resolve_zone("Europe/Oslo", ZoneIds::Iana).unwrap();
        let gap = civil::date(2026, 3, 29).at(2, 30, 0, 0);
        assert!(authored_local_to_instant(gap, &oslo).is_err());
        let fold = civil::date(2026, 10, 25).at(2, 30, 0, 0);
        assert_eq!(
            authored_local_to_instant(fold, &oslo).ok(),
            ymd_hms(2026, 10, 25, 0, 30, 0)
        );
        let summer = civil::date(2026, 6, 2).at(9, 0, 0, 0);
        let at = authored_local_to_instant(summer, &oslo).unwrap();
        assert_eq!(Some(at), ymd_hms(2026, 6, 2, 7, 0, 0));
        assert_eq!(instant_to_local(at, &oslo), summer);
        assert_eq!(stored_zone_name(&oslo).as_deref(), Some("Europe/Oslo"));
        assert_eq!(stored_zone_name(&jiff::tz::TimeZone::UTC), None);
        let w = resolve_zone("W. Europe Standard Time", ZoneIds::IanaAndWindows).unwrap();
        assert_eq!(stored_zone_name(&w).as_deref(), Some("Europe/Berlin"));
    }

    /// The generated table is sorted, which `resolve_zone`'s binary
    /// search relies on.
    #[test]
    fn windows_zone_table_is_sorted() {
        let t = crate::windows_zones::WINDOWS_TO_IANA;
        assert!(t.windows(2).all(|w| w[0].0 < w[1].0));
    }

    /// The mail `Date:` header form, which the IMAP and Gmail
    /// transcripts pin byte-for-byte: zero-padded day, `+0000`.
    #[test]
    fn rfc2822_is_zero_padded_with_a_numeric_offset() {
        let ts = ymd_hms(2026, 1, 5, 9, 30, 0).unwrap();
        assert_eq!(rfc2822(ts), "Mon, 05 Jan 2026 09:30:00 +0000");
    }
}
