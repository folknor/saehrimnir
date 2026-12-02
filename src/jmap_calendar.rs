//! JMAP calendar handlers (`urn:ietf:params:jmap:calendars`).
//!
//! Wire types follow RFC 8984 (JSCalendar) for events and the JMAP
//! Calendar specification for the wrapping object. The shared
//! `Fixture` already carries `Calendar` / `Event` because the Graph
//! and CalDAV listeners project them; this module adds the JMAP
//! projection on top.
//!
//! Mutations land via `Fixture::mutate` and append the same
//! `event_*` transitions Graph and CalDAV write today, so a JMAP
//! `CalendarEvent/set` surfaces in a follow-up Graph
//! `calendarView/delta` and a CalDAV CTag bumps the next time the
//! caller polls.
//!
//! `Calendar/changes` uses the raw seed-or-current state machine
//! (calendars are a near-static fixture surface; mutating them
//! through JMAP is tracked separately). `CalendarEvent/changes`
//! walks the account's change log via `Fixture::event_delta_since_any`:
//! JMAP carries no calendar filter on `/changes`, and a move between
//! calendars must stay one update there (the per-calendar walk would
//! make it a tombstone in the calendar it left).

use jiff::Timestamp;
use jiff::civil;
use serde_json::{Map, Value, json};

use crate::fixture::{
    Address, Calendar, ContainerMove, Event, EventAttendee, Fixture, MutationDiff,
    ParticipationStatus,
};
use crate::jmap::{invalid_property, set_error, set_error_with_properties};
use crate::jmap_scope::{CreatedIds, SetScope};

// ── Calendar/get ────────────────────────────────────────────────────

pub(crate) fn calendar_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;

    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            let all = fixture
                .calendars_for(account_id)
                .map(serialize_calendar)
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(invalid_args("ids must be an array of strings"));
                };
                match fixture.calendars_for(account_id).find(|c| c.id == id) {
                    Some(c) => list.push(serialize_calendar(c)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        Some(_) => return Err(invalid_args("ids must be an array or null")),
    };

    let mut out = Map::new();
    out.insert("accountId".into(), Value::String(account_id.to_string()));
    out.insert(
        "state".into(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("list".into(), list);
    out.insert("notFound".into(), not_found);
    Ok(Value::Object(out))
}

fn serialize_calendar(c: &Calendar) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), Value::String(c.id.clone()));
    obj.insert("name".into(), Value::String(c.name.clone()));
    obj.insert(
        "color".into(),
        c.color.clone().map(Value::String).unwrap_or(Value::Null),
    );
    obj.insert("isDefault".into(), Value::Bool(c.is_default));
    obj.insert("isVisible".into(), Value::Bool(true));
    obj.insert("isSubscribed".into(), Value::Bool(true));
    obj.insert("sortOrder".into(), Value::Number(0.into()));
    obj.insert("timeZone".into(), Value::String("UTC".into()));
    obj.insert("myRights".into(), my_rights_all_true());
    Value::Object(obj)
}

fn my_rights_all_true() -> Value {
    let mut r = Map::new();
    for k in [
        "mayReadFreeBusy",
        "mayReadItems",
        "mayWriteAll",
        "mayWriteOwn",
        "mayUpdatePrivate",
        "mayRSVP",
        "mayShare",
        "mayDelete",
    ] {
        r.insert(k.into(), Value::Bool(true));
    }
    Value::Object(r)
}

// ── Calendar/changes ────────────────────────────────────────────────

pub(crate) fn calendar_changes(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    let since_state = require_since_state(args)?;
    // Walk the per-account calendar delta. MKCALENDAR / DELETE on a
    // collection record `calendar_*` transitions; on a fixture that
    // hasn't seen any of those, every retained state yields the
    // empty delta.
    let delta = fixture
        .calendar_delta_since_account(since_state, account_id)
        .ok_or_else(|| {
            json!({
                "type": "cannotCalculateChanges",
                "description": format!(
                    "sinceState {since_state:?} is not a known fixture state \
                     (older than the seed or evicted from the bounded change log)"
                ),
            })
        })?;
    Ok(json!({
        "accountId": account_id,
        "oldState": since_state,
        "newState": fixture.state_for(account_id),
        "hasMoreChanges": false,
        "created": delta.created,
        "updated": delta.updated,
        "destroyed": delta.destroyed,
    }))
}

// ── CalendarEvent/get ───────────────────────────────────────────────

pub(crate) fn calendar_event_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;

    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            let all = fixture
                .events_for(account_id)
                .map(serialize_event)
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(invalid_args("ids must be an array of strings"));
                };
                match fixture.events_for(account_id).find(|e| e.id == id) {
                    Some(e) => list.push(serialize_event(e)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        Some(_) => return Err(invalid_args("ids must be an array or null")),
    };

    let mut out = Map::new();
    out.insert("accountId".into(), Value::String(account_id.to_string()));
    out.insert(
        "state".into(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("list".into(), list);
    out.insert("notFound".into(), not_found);
    Ok(Value::Object(out))
}

/// Project a fixture `Event` to a JSCalendar object.
///
/// Field set covers what `crates/jmap/src/calendar_sync/payload.rs`
/// in ratatoskr reads back: `id`, `uid`, `calendarIds`, `title`,
/// `description`, `start`, `duration`, `showWithoutTime`, `timeZone`,
/// `status`, `locations`, `participants`. Everything else (alerts,
/// recurrenceRules, recurrenceOverrides, virtualLocations) is omitted
/// in v0; ratatoskr's persist path tolerates absence on every field.
fn serialize_event(e: &Event) -> Value {
    let mut out = Map::new();
    out.insert("@type".into(), Value::String("Event".into()));
    out.insert("id".into(), Value::String(e.id.clone()));
    out.insert("uid".into(), Value::String(e.id.clone()));

    let mut calendar_ids = Map::new();
    calendar_ids.insert(e.calendar_id.clone(), Value::Bool(true));
    out.insert("calendarIds".into(), Value::Object(calendar_ids));

    out.insert("title".into(), Value::String(e.subject.clone()));
    if let Some(d) = &e.body_text {
        out.insert("description".into(), Value::String(d.clone()));
    }

    let (start_str, duration_str) = format_jscalendar_times(e.start, e.end, e.is_all_day);
    out.insert("start".into(), Value::String(start_str));
    out.insert("duration".into(), Value::String(duration_str));
    // A per-event `time_zone` projects as the JSCalendar `timeZone`
    // with the bare local `start` above (`format_jscalendar_times`
    // already emits a `Z`-less LocalDateTime), so a TZID-bearing event
    // reads as a wall-clock in its zone rather than a UTC instant.
    // Falls back to UTC when unset.
    out.insert(
        "timeZone".into(),
        Value::String(e.time_zone.clone().unwrap_or_else(|| "UTC".into())),
    );
    if e.is_all_day {
        out.insert("showWithoutTime".into(), Value::Bool(true));
    }
    out.insert("status".into(), Value::String("confirmed".into()));

    if let Some(loc) = &e.location {
        let mut locs = Map::new();
        locs.insert("loc1".into(), json!({"@type": "Location", "name": loc}));
        out.insert("locations".into(), Value::Object(locs));
    }

    let mut participants = Map::new();
    if let Some(org) = &e.organizer {
        // The organizer is implicitly accepted; JSCalendar carries no
        // separate organizer-status slot on the fixture side.
        participants.insert(
            "org".into(),
            serialize_participant(org, true, ParticipationStatus::Accepted),
        );
    }
    for (idx, att) in e.attendees.iter().enumerate() {
        participants.insert(
            format!("att{}", idx + 1),
            serialize_participant(&att.address, false, att.status),
        );
    }
    if !participants.is_empty() {
        out.insert("participants".into(), Value::Object(participants));
    }

    if let Some(rrule) = &e.recurrence_rule {
        let parsed = crate::recurrence::ParsedRule::parse(rrule);
        if let Some(rule_obj) = jscalendar_recurrence_rule(&parsed) {
            out.insert("recurrenceRules".into(), Value::Array(vec![rule_obj]));
        }
    }

    if !e.reminders.is_empty() {
        let mut alerts = Map::new();
        for (idx, r) in e.reminders.iter().enumerate() {
            alerts.insert(format!("alert{}", idx + 1), serialize_alert(r));
        }
        out.insert("alerts".into(), Value::Object(alerts));
    }

    Value::Object(out)
}

/// Project a fixture [`crate::fixture::Reminder`] into a JSCalendar
/// `Alert` (RFC 8984 sec 4.5.2): an `OffsetTrigger` (relative
/// duration plus `relativeTo` start/end) or an `AbsoluteTrigger`
/// (`when` UTCDate). `action` is emitted only when it maps to the
/// JSCalendar-modelled set (`display` / `email`); an unmodelled
/// action (e.g. `AUDIO`) is omitted rather than emitted, since a
/// JSCalendar reader that only knows `display` / `email` would
/// reject an unknown action value.
fn serialize_alert(r: &crate::fixture::Reminder) -> Value {
    let trigger = if r.absolute {
        json!({
            "@type": "AbsoluteTrigger",
            "when": ical_utc_to_rfc3339(&r.trigger),
        })
    } else {
        json!({
            "@type": "OffsetTrigger",
            "offset": r.trigger,
            "relativeTo": if r.related_end { "end" } else { "start" },
        })
    };
    let mut alert = Map::new();
    alert.insert("@type".into(), Value::String("Alert".into()));
    alert.insert("trigger".into(), trigger);
    if let Some(action) = jscalendar_alert_action(r.action.as_deref()) {
        alert.insert("action".into(), Value::String(action.into()));
    }
    Value::Object(alert)
}

/// Map an iCalendar-style action to the JSCalendar `Alert.action`
/// enum. Absent defaults to `display`; anything outside
/// `display` / `email` returns None (omit the field).
fn jscalendar_alert_action(action: Option<&str>) -> Option<&'static str> {
    match action {
        None => Some("display"),
        Some(a) if a.eq_ignore_ascii_case("display") => Some("display"),
        Some(a) if a.eq_ignore_ascii_case("email") => Some("email"),
        Some(_) => None,
    }
}

/// Reformat an iCalendar UTC date-time (`YYYYMMDDTHHMMSSZ`) as an RFC
/// 3339 UTCDate (`YYYY-MM-DDTHH:MM:SSZ`) for a JSCalendar
/// `AbsoluteTrigger.when`. Passes an unrecognised value through
/// verbatim.
fn ical_utc_to_rfc3339(value: &str) -> String {
    let trimmed = value.trim_end_matches('Z');
    match civil::DateTime::strptime("%Y%m%dT%H%M%S", trimmed) {
        Ok(dt) => dt.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        Err(_) => value.to_string(),
    }
}

/// Translate a parsed RRULE into a single JSCalendar
/// `RecurrenceRule` object. JSCalendar (RFC 8984 §4.3.3) shape:
/// `{ @type: RecurrenceRule, frequency, interval?, byDay?,
///    byMonthDay?, byMonth?, count?, until? }`. `byDay` is an
/// array of `NDay` objects (`{@type: NDay, day, nthOfPeriod?}`).
/// Returns None when FREQ is missing.
fn jscalendar_recurrence_rule(rule: &crate::recurrence::ParsedRule) -> Option<Value> {
    let freq = rule.freq?;
    let mut obj = Map::new();
    obj.insert("@type".into(), Value::String("RecurrenceRule".into()));
    obj.insert("frequency".into(), Value::String(freq.jscalendar().into()));
    if let Some(n) = rule.interval
        && n > 1
    {
        obj.insert("interval".into(), Value::Number(n.into()));
    }
    if !rule.by_day.is_empty() {
        let by_day: Vec<Value> = rule
            .by_day
            .iter()
            .map(|d| {
                let mut nd = Map::new();
                nd.insert("@type".into(), Value::String("NDay".into()));
                nd.insert("day".into(), Value::String(d.weekday.jscalendar().into()));
                if let Some(ord) = d.ordinal {
                    nd.insert("nthOfPeriod".into(), Value::Number(ord.into()));
                }
                Value::Object(nd)
            })
            .collect();
        obj.insert("byDay".into(), Value::Array(by_day));
    }
    if !rule.by_month_day.is_empty() {
        let by_md: Vec<Value> = rule
            .by_month_day
            .iter()
            .map(|d| Value::Number((*d).into()))
            .collect();
        obj.insert("byMonthDay".into(), Value::Array(by_md));
    }
    if !rule.by_month.is_empty() {
        // RFC 8984 expects month strings (`"1"`, ..., `"12"`,
        // optionally suffixed with `"L"` for leap). v0 emits the
        // numeric form as a string per spec.
        let by_m: Vec<Value> = rule
            .by_month
            .iter()
            .map(|m| Value::String(m.to_string()))
            .collect();
        obj.insert("byMonth".into(), Value::Array(by_m));
    }
    if let Some(c) = rule.count {
        obj.insert("count".into(), Value::Number(c.into()));
    }
    if let Some(u) = rule.until {
        // JSCalendar `until` is a LocalDateTime (no Z suffix).
        // Drop the trailing Z; the canonical timeZone for our
        // events is UTC anyway.
        obj.insert(
            "until".into(),
            Value::String(u.strftime("%Y-%m-%dT%H:%M:%S").to_string()),
        );
    }
    Some(Value::Object(obj))
}

/// Inverse of [`jscalendar_recurrence_rule`]. Read JSCalendar's
/// `recurrenceRules: [{...}]` array, take the first rule (v0
/// authors at most one), and synthesise an RRULE string. Returns
/// None when the array is empty, the first rule lacks `frequency`,
/// or `frequency` is outside the daily / weekly / monthly / yearly
/// set v0 models.
///
/// JSCalendar `recurrenceOverrides` are out of scope on the write
/// path (Stage 1 of recurrence read-side already documents the
/// omission); EXDATEs the fixture wants to author go through the
/// static `[[event]]` shape.
///
/// A present `until` that is not a whole-second LocalDateTime is a
/// per-item `invalidProperties` rather than a rule silently stored
/// without its end (which turned a bounded series into an endless
/// one). A fractional `until` is refused because the stored RRULE
/// `UNTIL` has no fraction, so keeping it would move the boundary.
fn parse_jscalendar_recurrence_rules(v: &Value) -> Result<Option<String>, Value> {
    let until = match v
        .as_array()
        .and_then(|a| a.first())
        .and_then(|f| f.get("until"))
    {
        // An explicit `until: null` is not a LocalDateTime either; reading
        // it as "absent" would store an unbounded series.
        None => None,
        Some(u) => Some(
            u.as_str()
                .and_then(|s| crate::timeutil::parse_local_date_time(s).ok())
                .filter(|dt| dt.subsec_nanosecond() == 0)
                .and_then(crate::timeutil::utc)
                .ok_or_else(|| {
                    set_error_with_properties(
                        "invalidProperties",
                        "recurrenceRules until must be a whole-second LocalDateTime",
                        &["recurrenceRules"],
                    )
                })?,
        ),
    };
    Ok(rrule_from_jscalendar(v, until))
}

fn rrule_from_jscalendar(v: &Value, until: Option<Timestamp>) -> Option<String> {
    use crate::recurrence::{ByDay, Frequency, ParsedRule, Weekday};
    let arr = v.as_array()?;
    let first = arr.first()?.as_object()?;
    let freq = match first.get("frequency")?.as_str()? {
        "daily" => Frequency::Daily,
        "weekly" => Frequency::Weekly,
        "monthly" => Frequency::Monthly,
        "yearly" => Frequency::Yearly,
        _ => return None,
    };
    let mut rule = ParsedRule {
        freq: Some(freq),
        ..Default::default()
    };
    if let Some(n) = first
        .get("interval")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        rule.interval = Some(n);
    }
    if let Some(by_day) = first.get("byDay").and_then(Value::as_array) {
        rule.by_day = by_day
            .iter()
            .filter_map(|d| {
                let o = d.as_object()?;
                let weekday = Weekday::parse_short(o.get("day")?.as_str()?)?;
                let ordinal = o
                    .get("nthOfPeriod")
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok());
                Some(ByDay { ordinal, weekday })
            })
            .collect();
    }
    if let Some(by_md) = first.get("byMonthDay").and_then(Value::as_array) {
        rule.by_month_day = by_md
            .iter()
            .filter_map(|v| v.as_i64().and_then(|n| i8::try_from(n).ok()))
            .collect();
    }
    if let Some(by_m) = first.get("byMonth").and_then(Value::as_array) {
        // RFC 8984 emits month strings (`"1"`, ..., `"12"`,
        // optional `"L"` suffix). The L suffix is rare and v0
        // doesn't model leap months; strip it and parse the
        // numeric portion.
        rule.by_month = by_m
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim_end_matches('L'))
            .filter_map(|s| s.parse::<u8>().ok())
            .collect();
    }
    if let Some(c) = first
        .get("count")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        rule.count = Some(c);
    }
    rule.until = until;
    crate::recurrence::format_rrule(&rule)
}

fn serialize_participant(addr: &Address, is_owner: bool, status: ParticipationStatus) -> Value {
    let mut p = Map::new();
    p.insert("@type".into(), Value::String("Participant".into()));
    if let Some(n) = &addr.name {
        p.insert("name".into(), Value::String(n.clone()));
    }
    p.insert("email".into(), Value::String(addr.email.clone()));
    p.insert(
        "sendTo".into(),
        json!({"imip": format!("mailto:{}", addr.email)}),
    );
    let mut roles = Map::new();
    if is_owner {
        roles.insert("owner".into(), Value::Bool(true));
        roles.insert("attendee".into(), Value::Bool(true));
    } else {
        roles.insert("attendee".into(), Value::Bool(true));
    }
    p.insert("roles".into(), Value::Object(roles));
    p.insert(
        "participationStatus".into(),
        Value::String(status.as_jscalendar().into()),
    );
    Value::Object(p)
}

// ── CalendarEvent/changes ───────────────────────────────────────────

pub(crate) fn calendar_event_changes(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    let since_state = require_since_state(args)?;

    // JMAP `CalendarEvent/changes` carries no per-calendar filter,
    // so use the cross-calendar walker. Per-calendar dominance
    // (created+destroyed cancels) already applied by
    // `apply_dominance_and_dedup` inside `delta_since`.
    let delta = fixture
        .event_delta_since_any(since_state, account_id)
        .ok_or_else(|| {
            json!({
                "type": "cannotCalculateChanges",
                "description": format!(
                    "sinceState {since_state:?} is not a known fixture state \
                     (older than the seed or evicted from the bounded change log)"
                ),
            })
        })?;

    Ok(json!({
        "accountId": account_id,
        "oldState": since_state,
        "newState": fixture.state_for(account_id),
        "hasMoreChanges": false,
        "created": delta.created,
        "updated": delta.updated,
        "destroyed": delta.destroyed,
    }))
}

// ── CalendarEvent/query ─────────────────────────────────────────────

/// RFC 8621 (JMAP Calendars) `CalendarEvent/query`. Same envelope as
/// `Email/query`. bifrost's calendar read (`sync/calendar_ops.rs`)
/// sends an AND FilterOperator of `inCalendar` + `after` + `before`
/// (and `text` for search), then re-filters client-side - so the
/// mock's time filter only needs to be coarse. Results sort by
/// `start` ascending with `id` lexicographic as a deterministic
/// tiebreak, for byte-stable paging.
// `expect()` calls are bounds-checked one line above each use; they
// cannot panic and are not wire errors to surface.
#[allow(clippy::unwrap_in_result)]
pub(crate) fn calendar_event_query(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    // The zone the filter's LocalDateTime bounds are read in (JMAP
    // Calendars `CalendarEvent/query` `timeZone`, default `Etc/UTC`).
    let tz = match args.get("timeZone") {
        None | Some(Value::Null) => jiff::tz::TimeZone::UTC,
        Some(v) => v
            .as_str()
            .and_then(|z| crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana))
            .ok_or_else(|| invalid_args("timeZone must be a known IANA time zone id"))?,
    };
    let filter = parse_event_filter(args.get("filter"), &tz)?;

    let position = match args.get("position") {
        None | Some(Value::Null) => 0u64,
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| invalid_args("position must be an integer"))?;
            if n < 0 {
                return Err(invalid_args("negative position not supported in v0"));
            }
            u64::try_from(n).expect("position non-negative checked above")
        }
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => 50u64,
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| invalid_args("limit must be an integer"))?;
            if n < 0 {
                return Err(invalid_args("limit must be non-negative"));
            }
            u64::try_from(n)
                .expect("limit non-negative checked above")
                .min(256)
        }
    };
    let calculate_total = args
        .get("calculateTotal")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut matches: Vec<&Event> = fixture
        .events_for(account_id)
        .filter(|e| filter.matches(e))
        .collect();
    matches.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.id.cmp(&b.id)));

    let total = matches.len() as u64;
    let start = usize::try_from(position.min(total)).expect("start <= matches.len()");
    let end = usize::try_from((position + limit).min(total)).expect("end <= matches.len()");
    let ids: Vec<Value> = matches[start..end]
        .iter()
        .map(|e| Value::String(e.id.clone()))
        .collect();

    let mut out = Map::new();
    out.insert("accountId".into(), Value::String(account_id.to_string()));
    out.insert(
        "queryState".into(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("canCalculateChanges".into(), Value::Bool(false));
    out.insert("position".into(), Value::Number(position.into()));
    out.insert("ids".into(), Value::Array(ids));
    if calculate_total {
        out.insert("total".into(), Value::Number(total.into()));
    }
    Ok(Value::Object(out))
}

/// v0 `CalendarEvent/query` filter. Supports the conditions bifrost
/// sends: `inCalendar`, `after`, `before`, `text`.
#[derive(Default)]
struct EventFilter {
    in_calendar: Option<String>,
    after: Option<Timestamp>,
    before: Option<Timestamp>,
    text: Option<String>,
}

impl EventFilter {
    fn matches(&self, e: &Event) -> bool {
        if let Some(c) = &self.in_calendar
            && &e.calendar_id != c
        {
            return false;
        }
        // `after` is the range start, `before` the range end. Delegate
        // to the shared recurrence-aware matcher so a recurring master
        // whose DTSTART predates the window still matches when its rule
        // recurs into it (and an UNTIL-ended series drops out).
        // The bounds are real instants; compare the event's real
        // instants (`Event::real_span`), not its stored digits.
        let (start, end) = e.real_span();
        if !crate::recurrence::event_matches_range(
            start,
            end,
            e.recurrence_rule.as_deref(),
            self.after,
            self.before,
        ) {
            return false;
        }
        if let Some(t) = &self.text {
            let needle = t.to_lowercase();
            let in_title = e.subject.to_lowercase().contains(&needle);
            let in_body = e
                .body_text
                .as_deref()
                .is_some_and(|d| d.to_lowercase().contains(&needle));
            if !in_title && !in_body {
                return false;
            }
        }
        true
    }
}

fn parse_event_filter(raw: Option<&Value>, tz: &jiff::tz::TimeZone) -> Result<EventFilter, Value> {
    let mut f = EventFilter::default();
    let Some(v) = raw else { return Ok(f) };
    if v.is_null() {
        return Ok(f);
    }
    let obj = v
        .as_object()
        .ok_or_else(|| invalid_args("filter must be an object"))?;
    // FilterOperator form (`{ operator, conditions }`): bifrost only
    // sends AND, so v0 ANDs every condition regardless of the operator
    // (OR / NOT are not used on the calendar read path).
    if obj.contains_key("operator") {
        let conditions = obj
            .get("conditions")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_args("filter.conditions must be an array"))?;
        for c in conditions {
            apply_event_condition(&mut f, c, tz)?;
        }
        return Ok(f);
    }
    apply_event_condition(&mut f, v, tz)?;
    Ok(f)
}

fn apply_event_condition(
    f: &mut EventFilter,
    c: &Value,
    tz: &jiff::tz::TimeZone,
) -> Result<(), Value> {
    let obj = c
        .as_object()
        .ok_or_else(|| invalid_args("filter condition must be an object"))?;
    for (k, val) in obj {
        match k.as_str() {
            "inCalendar" => {
                f.in_calendar = Some(
                    val.as_str()
                        .ok_or_else(|| invalid_args("filter.inCalendar must be a string"))?
                        .to_string(),
                );
            }
            "after" => f.after = Some(parse_query_bound("after", val, tz)?),
            "before" => f.before = Some(parse_query_bound("before", val, tz)?),
            "text" => {
                f.text = Some(
                    val.as_str()
                        .ok_or_else(|| invalid_args("filter.text must be a string"))?
                        .to_string(),
                );
            }
            other => {
                return Err(json!({
                    "type": "unsupportedFilter",
                    "description": format!("v0 does not support CalendarEvent filter.{other:?}"),
                }));
            }
        }
    }
    Ok(())
}

/// A `CalendarEvent/query` `after` / `before` bound. JMAP Calendars
/// types both as a `LocalDateTime` read in the query's `timeZone`
/// argument (default `Etc/UTC`), so that is the only form accepted:
/// a `UTCDate` (`...Z`) or a unix-seconds integer is `invalidArguments`,
/// as a real server would answer - the mock used to take both, which
/// hid a client sending the wrong type. bifrost sends bare UTC clock
/// values with no `timeZone`, which is the default-zone case. The
/// fraction is kept. The bound is a real instant; `EventFilter::matches`
/// compares it against each event's `Event::real_span`.
fn parse_query_bound(
    field: &str,
    val: &Value,
    tz: &jiff::tz::TimeZone,
) -> Result<Timestamp, Value> {
    val.as_str()
        .and_then(|s| crate::timeutil::parse_local_date_time(s).ok())
        .and_then(|dt| crate::timeutil::local_to_instant(dt, tz))
        .ok_or_else(|| {
            invalid_args(&format!(
                "filter.{field} must be a JSCalendar LocalDateTime"
            ))
        })
}

// ── CalendarEvent/set ───────────────────────────────────────────────

pub(crate) fn calendar_event_set(
    fixture: &mut Fixture,
    args: &Value,
    created: &mut CreatedIds,
) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?.to_string();
    if let Some(if_in_state) = args.get("ifInState").and_then(Value::as_str)
        && if_in_state != fixture.state_for(&account_id)
    {
        return Err(json!({
            "type": "stateMismatch",
            "description": format!(
                "ifInState {if_in_state:?} does not match current state {:?}",
                fixture.state_for(&account_id),
            ),
        }));
    }

    let creates = args
        .get("create")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let updates = args
        .get("update")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let destroys: Vec<String> = args
        .get("destroy")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let mut created_out = Map::new();
    let mut not_created = Map::new();
    let mut updated_out = Map::new();
    let mut not_updated = Map::new();
    let mut destroyed_out: Vec<String> = Vec::new();
    let mut not_destroyed = Map::new();

    let old_state = fixture.state_for(&account_id).to_string();
    fixture.mutate(|fix| {
        let mut diff = MutationDiff::default();

        for (client_id, body) in &creates {
            match build_event_from_create(fix, SetScope::new(&account_id, created), body) {
                Ok((server_id, event)) => {
                    fix.events.push(event);
                    diff.event_created.push(server_id.clone());
                    created.insert(client_id, &server_id);
                    created_out.insert(
                        client_id.clone(),
                        json!({"id": server_id, "uid": server_id}),
                    );
                }
                Err(err) => {
                    not_created.insert(client_id.clone(), err);
                }
            }
        }

        // RFC 8620 §5.3: update and destroy ids are scoped to the
        // request's account, so another account's event is `notFound`.
        let scope = SetScope::new(&account_id, created);
        let locate = |fix: &Fixture, raw: &str| {
            scope.record_id(raw).and_then(|id| {
                fix.events
                    .iter()
                    .position(|e| e.id == id && e.account_id == account_id)
                    .map(|idx| (id, idx))
            })
        };
        for (raw_id, patch) in &updates {
            let Some((id, idx)) = locate(fix, raw_id) else {
                not_updated.insert(raw_id.clone(), set_error("notFound", "no such event"));
                continue;
            };
            let mut clone = fix.events[idx].clone();
            match apply_event_patch(fix, scope, &mut clone, patch) {
                Ok(()) => {
                    let from = std::mem::replace(&mut fix.events[idx], clone).calendar_id;
                    if from != fix.events[idx].calendar_id {
                        diff.event_moved.push(ContainerMove {
                            id: id.clone(),
                            from,
                        });
                    }
                    diff.event_updated.push(id.clone());
                    updated_out.insert(id, Value::Null);
                }
                Err(err) => {
                    not_updated.insert(id, err);
                }
            }
        }

        for raw_id in &destroys {
            let Some((id, idx)) = locate(fix, raw_id) else {
                not_destroyed.insert(raw_id.clone(), set_error("notFound", "no such event"));
                continue;
            };
            let parent = fix.events[idx].calendar_id.clone();
            fix.events.remove(idx);
            diff.event_destroyed.push(id.clone());
            diff.event_destroyed_parents.push(parent);
            destroyed_out.push(id.clone());
        }

        diff
    });
    let new_state = fixture.state_for(&account_id).to_string();

    Ok(json!({
        "accountId": account_id,
        "oldState": old_state,
        "newState": new_state,
        "created": if created_out.is_empty() { Value::Null } else { Value::Object(created_out) },
        "notCreated": if not_created.is_empty() { Value::Null } else { Value::Object(not_created) },
        "updated": if updated_out.is_empty() { Value::Null } else { Value::Object(updated_out) },
        "notUpdated": if not_updated.is_empty() { Value::Null } else { Value::Object(not_updated) },
        "destroyed": if destroyed_out.is_empty() { Value::Null } else { Value::Array(destroyed_out.into_iter().map(Value::String).collect()) },
        "notDestroyed": if not_destroyed.is_empty() { Value::Null } else { Value::Object(not_destroyed) },
    }))
}

fn build_event_from_create(
    fix: &mut Fixture,
    scope: SetScope<'_>,
    body: &Value,
) -> Result<(String, Event), Value> {
    let obj = body
        .as_object()
        .ok_or_else(|| set_error("invalidProperties", "create body must be an object"))?;

    if obj.get("calendarIds").is_none() {
        return Err(invalid_property("calendarIds", "missing calendarIds"));
    }
    let raw_calendar = SetScope::single_member(obj.get("calendarIds"), "calendarIds")?;
    // The calendar must exist in the request's account (a `#creationId`
    // resolves first); the event inherits that account.
    let calendar_id = scope.calendar(fix, &raw_calendar, "calendarIds")?;

    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);

    let is_all_day = obj
        .get("showWithoutTime")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let start_str = obj
        .get("start")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_property("start", "missing start"))?;
    let duration_str = obj
        .get("duration")
        .and_then(Value::as_str)
        .unwrap_or(if is_all_day { "P1D" } else { "PT1H" });
    let (start, end) =
        parse_jscalendar_times(start_str, duration_str, is_all_day).ok_or_else(|| {
            set_error_with_properties(
                "invalidProperties",
                "could not parse start/duration",
                &["start", "duration"],
            )
        })?;

    let location = obj
        .get("locations")
        .and_then(Value::as_object)
        .and_then(|m| m.values().next())
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let (organizer, attendees) = parse_participants(obj.get("participants"));

    let server_id = fix.mint_event_id();
    let account_id = scope.account_id.to_string();
    let recurrence_rule = match obj.get("recurrenceRules") {
        Some(v) => parse_jscalendar_recurrence_rules(v)?,
        None => None,
    };
    Ok((
        server_id.clone(),
        Event {
            id: server_id,
            account_id,
            calendar_id,
            subject: title,
            body_preview: None,
            body_text: description,
            start,
            end,
            location,
            organizer,
            attendees,
            is_all_day,
            recurrence_rule,
            // JSCalendar models exceptions via `recurrenceOverrides`
            // rather than EXDATE arrays. v0 doesn't model those on
            // the write path; the fixture's static authoring shape
            // keeps the field accessible if needed.
            recurrence_exdates: vec![],
            // `CalendarEvent/set` does not author a per-event zone,
            // reminders, or a raw CalDAV body in v0; the static
            // `[[event]]` fixture shape stages those for reads.
            time_zone: None,
            reminders: Vec::new(),
            raw_ical: None,
        },
    ))
}

fn apply_event_patch(
    fix: &Fixture,
    scope: SetScope<'_>,
    event: &mut Event,
    body: &Value,
) -> Result<(), Value> {
    // Structural PatchObject validation (RFC 8620 §5.3 `invalidPatch`:
    // not an object, malformed pointer, one path prefixing another).
    let entries = crate::jmap::parse_patch(body)?;
    let obj = body
        .as_object()
        .ok_or_else(|| crate::jmap::invalid_patch("patch must be an object"))?;
    // `calendarIds` in either spelling - the whole map or the
    // `calendarIds/<id>` member paths a move sends - through the same
    // fold `ContactCard/set` uses: exactly one calendar, of the
    // request's account.
    if let Some(only) = scope.fold_single_membership(&event.calendar_id, &entries, "calendarIds")? {
        event.calendar_id = scope.calendar(fix, &only, "calendarIds")?;
    }
    for (k, v) in obj {
        match k.as_str() {
            "title" => event.subject = v.as_str().unwrap_or("").to_string(),
            "description" => {
                event.body_text = v.as_str().map(str::to_string);
            }
            "showWithoutTime" => {
                event.is_all_day = v.as_bool().unwrap_or(false);
            }
            "start" | "duration" => {
                // Defer; handled below after the loop so we don't
                // half-apply when only one of the two is patched.
            }
            "locations" => {
                event.location = v
                    .as_object()
                    .and_then(|m| m.values().next())
                    .and_then(|val| val.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            "participants" => {
                let (org, atts) = parse_participants(Some(v));
                event.organizer = org;
                event.attendees = atts;
            }
            // Path-based participant patch. bifrost's JMAP RSVP does
            // NOT replace the whole `participants` object; it sends a
            // single path-keyed property
            // `participants/{id}/participationStatus` per RFC 8620
            // §5.3 (a PatchObject). The whole-object arm above would
            // never see it, and the catch-all below silently ignores
            // unknown keys - so without this arm the mock would report
            // `updated` success while recording nothing (a false
            // success). Apply the path patch to the addressed
            // attendee's status.
            key if key.starts_with("participants/") => {
                apply_participant_path_patch(event, key, v);
            }
            key if key == "calendarIds" || key.starts_with("calendarIds/") => {
                // Folded above.
            }
            "recurrenceRules" => {
                // null / empty array clears recurrence; a
                // non-empty array replaces it with the first
                // rule's RRULE projection (v0 authors at most
                // one rule per event).
                if v.is_null() {
                    event.recurrence_rule = None;
                    event.recurrence_exdates.clear();
                } else {
                    event.recurrence_rule = parse_jscalendar_recurrence_rules(v)?;
                    event.recurrence_exdates.clear();
                }
            }
            _ => {
                // Quietly ignore properties v0 doesn't model. Real
                // JMAP servers tolerate extension keys; rejecting
                // unknown ones would break harmless pass-throughs.
            }
        }
    }
    // Recompute start/end whenever any of `start` / `duration` /
    // `showWithoutTime` is in the patch. The all-day case matters
    // even when start/duration are absent: flipping to all-day
    // (or back) without re-deriving leaves the event with mixed
    // mode (`is_all_day = true` but a `T`-bearing start/end).
    if obj.contains_key("start")
        || obj.contains_key("duration")
        || obj.contains_key("showWithoutTime")
    {
        let start_str = obj
            .get("start")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if event.is_all_day {
                    event.start.strftime("%Y-%m-%d").to_string()
                } else {
                    // civil Display: the normalised LocalDateTime,
                    // fraction included when the stored start has one,
                    // so a duration-only patch keeps the start exact.
                    crate::timeutil::civil_utc(event.start).to_string()
                }
            });
        let old_span = event.end.duration_since(event.start);
        let secs = old_span.as_secs();
        let default_duration = if event.is_all_day {
            format!("P{}D", (secs / 86400).max(1))
        } else {
            format_duration_iso8601(old_span)
        };
        let duration_str = obj
            .get("duration")
            .and_then(Value::as_str)
            .unwrap_or(&default_duration);
        let (start, end) = parse_jscalendar_times(&start_str, duration_str, event.is_all_day)
            .ok_or_else(|| {
                set_error_with_properties(
                    "invalidProperties",
                    "could not parse start/duration",
                    &["start", "duration"],
                )
            })?;
        event.start = start;
        event.end = end;
    }
    Ok(())
}

fn parse_participants(v: Option<&Value>) -> (Option<Address>, Vec<EventAttendee>) {
    let Some(obj) = v.and_then(Value::as_object) else {
        return (None, vec![]);
    };
    let mut organizer: Option<Address> = None;
    let mut attendees: Vec<EventAttendee> = Vec::new();
    for (_id, p) in obj {
        let Some(p_obj) = p.as_object() else { continue };
        let email = p_obj
            .get("sendTo")
            .and_then(|s| s.as_object())
            .and_then(|s| s.get("imip"))
            .and_then(Value::as_str)
            .map(|e| e.strip_prefix("mailto:").unwrap_or(e).to_string())
            .or_else(|| {
                p_obj
                    .get("email")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        let Some(email) = email else { continue };
        let name = p_obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let is_owner = p_obj
            .get("roles")
            .and_then(Value::as_object)
            .is_some_and(|r| r.contains_key("owner"));
        let addr = Address { email, name };
        if is_owner && organizer.is_none() {
            organizer = Some(addr);
        } else {
            let status = p_obj
                .get("participationStatus")
                .and_then(Value::as_str)
                .and_then(ParticipationStatus::parse)
                .unwrap_or_default();
            attendees.push(EventAttendee {
                address: addr,
                status,
            });
        }
    }
    (organizer, attendees)
}

/// Apply a JMAP path-based participant patch of the exact shape
/// bifrost's RSVP sends: key `participants/{id}/participationStatus`,
/// value a JSCalendar status string. The `{id}` is the participant id
/// the mock minted on read (`att{N}` for the Nth attendee, `org` for
/// the organizer); we resolve it back to the attendee vector and set
/// its status. The organizer id and any unrecognised path are no-ops
/// (the organizer has no fixture-side status slot).
fn apply_participant_path_patch(event: &mut Event, key: &str, value: &Value) {
    let mut segs = key.split('/');
    // `participants` (already matched) / `{id}` / `participationStatus`.
    let _ = segs.next();
    let Some(pid) = segs.next() else { return };
    let Some(field) = segs.next() else { return };
    // Reject deeper paths (`participants/x/y/z`) we don't model.
    if segs.next().is_some() || field != "participationStatus" {
        return;
    }
    let Some(status) = value.as_str().and_then(ParticipationStatus::parse) else {
        return;
    };
    if let Some(idx) = participant_index(pid)
        && let Some(att) = event.attendees.get_mut(idx)
    {
        att.status = status;
    }
}

/// Map a participant id the mock emits back to an attendee index. The
/// read projection keys attendees `att1`, `att2`, ... (1-based), so
/// `att{N}` resolves to index `N - 1`. The organizer id (`org`) and
/// any other shape return None.
fn participant_index(pid: &str) -> Option<usize> {
    pid.strip_prefix("att")?
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
}

// ── JSCalendar time helpers ─────────────────────────────────────────

fn format_jscalendar_times(start: Timestamp, end: Timestamp, is_all_day: bool) -> (String, String) {
    if is_all_day {
        let start_str = start.strftime("%Y-%m-%d").to_string();
        let days = (end.duration_since(start).as_secs() / 86400).max(1);
        (start_str, format!("P{days}D"))
    } else {
        let start_str = crate::timeutil::civil_utc(start).to_string();
        (
            start_str,
            format_duration_iso8601(end.duration_since(start)),
        )
    }
}

fn format_duration_iso8601(duration: jiff::SignedDuration) -> String {
    if duration <= jiff::SignedDuration::ZERO {
        return "PT0S".into();
    }
    let mut secs = duration.as_secs();
    let nanos = duration.subsec_nanos();
    let mut out = String::from("P");
    let days = secs / 86400;
    if days > 0 {
        out.push_str(&format!("{days}D"));
        secs %= 86400;
    }
    if secs > 0 || nanos > 0 {
        out.push('T');
        let hours = secs / 3600;
        if hours > 0 {
            out.push_str(&format!("{hours}H"));
            secs %= 3600;
        }
        let minutes = secs / 60;
        if minutes > 0 || (hours > 0 && (secs % 60 > 0 || nanos > 0)) {
            out.push_str(&format!("{minutes}M"));
            secs %= 60;
        }
        if nanos > 0 {
            let fraction = format!("{nanos:09}");
            let fraction = fraction.trim_end_matches('0');
            out.push_str(&format!("{secs}.{fraction}S"));
        } else if secs > 0 {
            out.push_str(&format!("{secs}S"));
        }
    }
    out
}

fn parse_jscalendar_times(
    start: &str,
    duration: &str,
    is_all_day: bool,
) -> Option<(Timestamp, Timestamp)> {
    let start_dt = if is_all_day {
        let date = civil::Date::strptime("%Y-%m-%d", start).ok()?;
        crate::timeutil::utc_midnight(date)?
    } else {
        // RFC 8984 `start` is a LocalDateTime only; the RFC 3339
        // fallback the mock used to take is refused, as a real server
        // refuses it. The fraction is kept.
        crate::timeutil::utc(crate::timeutil::parse_local_date_time(start).ok()?)?
    };
    let duration = parse_iso8601_duration(duration)?;
    Some((start_dt, start_dt.checked_add(duration).ok()?))
}

fn parse_iso8601_duration(s: &str) -> Option<jiff::SignedDuration> {
    let components = s.strip_prefix('P')?;
    let (date, time) = match components.split_once('T') {
        Some((date, time)) if !time.is_empty() => (date, time),
        Some(_) => return None,
        None if !components.is_empty() => (components, ""),
        None => return None,
    };
    // JSCalendar has weeks and days, but no years or calendar months.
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

// ── Shared helpers ──────────────────────────────────────────────────

fn require_account<'a>(fixture: &'a Fixture, args: &'a Value) -> Result<&'a str, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_args("missing accountId"))?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }
    Ok(account_id)
}

fn require_since_state(args: &Value) -> Result<&str, Value> {
    args.get("sinceState")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_args("missing sinceState"))
}

fn invalid_args(description: &str) -> Value {
    json!({"type": "invalidArguments", "description": description})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-local stand-in for the old `Utc.with_ymd_and_hms`.
    fn utc_ymd_hms(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Option<Timestamp> {
        crate::timeutil::ymd_hms(y, mo, d, h, mi, s)
    }

    #[test]
    fn iso8601_duration_round_trips() {
        assert_eq!(
            parse_iso8601_duration("PT1H"),
            Some(jiff::SignedDuration::from_secs(3600))
        );
        assert_eq!(
            parse_iso8601_duration("PT1H30M"),
            Some(jiff::SignedDuration::from_secs(5400))
        );
        assert_eq!(
            parse_iso8601_duration("P1D"),
            Some(jiff::SignedDuration::from_secs(86400))
        );
        assert_eq!(
            parse_iso8601_duration("P1DT2H"),
            Some(jiff::SignedDuration::from_secs(93600))
        );
        assert_eq!(
            format_duration_iso8601(jiff::SignedDuration::from_secs(3600)),
            "PT1H"
        );
        assert_eq!(
            format_duration_iso8601(jiff::SignedDuration::from_secs(5400)),
            "PT1H30M"
        );
        assert_eq!(
            format_duration_iso8601(jiff::SignedDuration::from_secs(86400)),
            "P1D"
        );
    }

    #[test]
    fn jscalendar_duration_preserves_fractions_and_rejects_bad_components() {
        for duration in ["PT1.5S", "PT0.25S", "P1DT1H0M0.000000001S"] {
            let start = "2026-01-15T09:00:00.75";
            let (begin, end) = parse_jscalendar_times(start, duration, false).unwrap();
            assert_eq!(
                format_jscalendar_times(begin, end, false),
                (start.into(), duration.into())
            );
        }
        for invalid in [
            "P1Y2M3D",
            "P1M",
            "P1Y",
            "PT",
            "PT1.S",
            "PT1.50S",
            "PT0.0000000001S",
            "PT1M2H",
            "PT1S2S",
            "PT9223372036854775807H",
        ] {
            assert!(parse_iso8601_duration(invalid).is_none(), "{invalid}");
        }
        assert_eq!(
            parse_iso8601_duration("PT1.5S"),
            Some(jiff::SignedDuration::new(1, 500_000_000))
        );
    }

    #[test]
    fn jscalendar_times_round_trip_timed() {
        let start = utc_ymd_hms(2026, 1, 15, 9, 0, 0).unwrap();
        let end = utc_ymd_hms(2026, 1, 15, 9, 15, 0).unwrap();
        let (s, d) = format_jscalendar_times(start, end, false);
        assert_eq!(s, "2026-01-15T09:00:00");
        assert_eq!(d, "PT15M");
        let (s2, e2) = parse_jscalendar_times(&s, &d, false).unwrap();
        assert_eq!(s2, start);
        assert_eq!(e2, end);
    }

    /// `start` is an RFC 8984 LocalDateTime and nothing else: the
    /// RFC 3339 / jiff-superset forms a real server refuses are refused,
    /// and a normalised fraction is kept rather than truncated.
    #[test]
    fn jscalendar_start_is_strict_local_date_time() {
        for bad in [
            "2026-01-15T09:00:00Z",
            "2026-01-15T09:00:00+01:00",
            "2026-01-15 09:00:00",
            "2026-01-15T09:00",
            "2026-01-15t09:00:00",
            "2026-01-15T09:00:00.50",
        ] {
            assert!(
                parse_jscalendar_times(bad, "PT1H", false).is_none(),
                "{bad}"
            );
        }
        let (s, _) = parse_jscalendar_times("2026-01-15T09:00:00.5", "PT1H", false).unwrap();
        let want = utc_ymd_hms(2026, 1, 15, 9, 0, 0)
            .unwrap()
            .checked_add(jiff::SignedDuration::from_millis(500))
            .unwrap();
        assert_eq!(s, want);
    }

    #[test]
    fn recurrence_until_refuses_what_it_used_to_drop() {
        let ok = json!([{ "frequency": "daily", "until": "2026-02-01T00:00:00" }]);
        assert!(
            parse_jscalendar_recurrence_rules(&ok)
                .unwrap()
                .unwrap()
                .contains("UNTIL=")
        );
        for bad in [
            json!("2026-02-01T00:00:00Z"),
            json!("2026-02-01T00:00:00.5"),
            json!("2026-02-01"),
            json!(null),
        ] {
            let v = json!([{ "frequency": "daily", "until": bad }]);
            assert!(parse_jscalendar_recurrence_rules(&v).is_err(), "{bad}");
        }
    }

    #[test]
    fn serialize_event_emits_alerts_and_timezone() {
        let event = Event {
            id: "ev1".into(),
            account_id: "acct".into(),
            calendar_id: "cal".into(),
            subject: "Sync".into(),
            body_preview: None,
            body_text: None,
            start: utc_ymd_hms(2026, 6, 2, 9, 0, 0).unwrap(),
            end: utc_ymd_hms(2026, 6, 2, 9, 30, 0).unwrap(),
            location: None,
            organizer: None,
            attendees: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            time_zone: Some("Europe/Oslo".into()),
            reminders: vec![
                crate::fixture::Reminder {
                    trigger: "-PT15M".into(),
                    absolute: false,
                    related_end: false,
                    action: Some("DISPLAY".into()),
                },
                crate::fixture::Reminder {
                    trigger: "20260602T083000Z".into(),
                    absolute: true,
                    related_end: false,
                    action: None,
                },
            ],
            raw_ical: None,
        };
        let v = serialize_event(&event);
        assert_eq!(v["timeZone"], "Europe/Oslo");
        // TZID-bearing start is a bare LocalDateTime (no Z).
        assert_eq!(v["start"], "2026-06-02T09:00:00");
        let alerts = v["alerts"].as_object().expect("alerts object");
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts["alert1"]["trigger"]["@type"], "OffsetTrigger");
        assert_eq!(alerts["alert1"]["trigger"]["offset"], "-PT15M");
        assert_eq!(alerts["alert1"]["trigger"]["relativeTo"], "start");
        assert_eq!(alerts["alert1"]["action"], "display");
        assert_eq!(alerts["alert2"]["trigger"]["@type"], "AbsoluteTrigger");
        assert_eq!(alerts["alert2"]["trigger"]["when"], "2026-06-02T08:30:00Z");
    }

    #[test]
    fn jscalendar_times_round_trip_all_day() {
        let start = utc_ymd_hms(2026, 1, 15, 0, 0, 0).unwrap();
        let end = utc_ymd_hms(2026, 1, 16, 0, 0, 0).unwrap();
        let (s, d) = format_jscalendar_times(start, end, true);
        assert_eq!(s, "2026-01-15");
        assert_eq!(d, "P1D");
        let (s2, e2) = parse_jscalendar_times(&s, &d, true).unwrap();
        assert_eq!(s2, start);
        assert_eq!(e2, end);
    }
}
