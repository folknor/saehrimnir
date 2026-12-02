//! UTC time helpers shared across the protocol layers.
//!
//! Every timestamp in the fixture and on every wire is UTC, so the
//! conversions between `jiff::Timestamp` (an instant) and
//! `jiff::civil::DateTime` (a wall-clock reading) all go through the
//! fixed UTC offset. Going through `tz::Offset::UTC` rather than a
//! named `TimeZone` keeps the conversion independent of a tzdb being
//! present, which matters because the mock has to behave identically
//! on hosts that ship no zoneinfo.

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

/// Parse an AUTHORED timestamp (fixture file, change script, Lua
/// builder argument) as strict RFC 3339 `date-time` and drop any
/// fraction, so every authored instant is a whole second.
///
/// jiff's own parser is a superset of RFC 3339 (space separator,
/// missing seconds or minutes, comma fraction, ISO basic forms,
/// RFC 9557 annotations), and has no strict mode, so the shape is
/// checked here by hand first: `YYYY-MM-DD`, `T`/`t`, `HH:MM:SS`, an
/// optional `.` plus one or more digits (any count; RFC 3339 sets no
/// limit, jiff stops at nine, and the digits are discarded anyway),
/// then `Z`/`z` or `+HH:MM`/`-HH:MM`. A leap second (`SS = 60`) is
/// refused: jiff would silently fold it onto `:59`, changing the
/// instant. jiff then range-checks the fields.
///
/// Protocol WRITE paths (Graph / gcal / JMAP / CalDAV client input)
/// do not go through this: they parse client bytes, not authored
/// fixture text, and keep jiff's acceptance.
pub fn parse_authored(s: &str) -> Result<Timestamp, String> {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    let shape_ok = b.len() >= 20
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
        return Err("not an RFC 3339 date-time (YYYY-MM-DDTHH:MM:SS plus offset)".into());
    }
    if &b[17..19] == b"60" {
        return Err("leap second (:60) is not supported".into());
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        i = start;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return Err("fraction separator '.' with no digits".into());
        }
    }
    let offset = &s[i..];
    let ob = offset.as_bytes();
    let offset_ok = matches!(offset, "Z" | "z")
        || (ob.len() == 6
            && matches!(ob[0], b'+' | b'-')
            && ob[1..3].iter().all(u8::is_ascii_digit)
            && ob[3] == b':'
            && ob[4..6].iter().all(u8::is_ascii_digit));
    if !offset_ok {
        return Err("offset must be Z or +HH:MM / -HH:MM".into());
    }
    let whole = format!("{}{offset}", &s[..19]);
    whole.parse::<Timestamp>().map_err(|e| e.to_string())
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

    /// The mail `Date:` header form, which the IMAP and Gmail
    /// transcripts pin byte-for-byte: zero-padded day, `+0000`.
    #[test]
    fn rfc2822_is_zero_padded_with_a_numeric_offset() {
        let ts = ymd_hms(2026, 1, 5, 9, 30, 0).unwrap();
        assert_eq!(rfc2822(ts), "Mon, 05 Jan 2026 09:30:00 +0000");
    }
}
