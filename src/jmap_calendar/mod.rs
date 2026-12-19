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
//! `Calendar/changes` and `CalendarEvent/changes` are served by the
//! shared JMAP `/changes` handler over `Fixture::jmap_changes`, an
//! account-wide walk: JMAP carries no calendar filter on `/changes`,
//! and a move between calendars must stay one update there.
//!
//! This module holds the method handlers: account scoping, state
//! guards, the mutation transaction, and the create / patch rules that
//! depend on the event being written (which fields a patch supplied,
//! the zone the event had before it). `jscalendar` is the RFC 8984 wire
//! codec in both directions.
//!
//! # Surface
//!
//! `Calendar/get` (`myRights` projected from `Calendar::access_role`:
//! the one role rule every calendar listener shares, with event writes
//! enforced by `CalendarEvent/set` through
//! `Fixture::calendar_writes_events` as per-item `forbidden`),
//! `Calendar/changes`, `ParticipantIdentity/get`, `CalendarEvent/get`
//! (a fixture `Event` projected to JSCalendar `Event`: `uid`,
//! `calendarIds`, `title`, `description`, `start` as a LocalDateTime in
//! the event's zone, `duration`, `timeZone`, `showWithoutTime` for
//! all-day, `locations`, `participants` with owner and attendee roles and
//! `sendTo`; the server-set `isOrigin` is ignored on write),
//! `CalendarEvent/query` (range reads carry the viewer's `timeZone` and
//! widened `after` / `before` labels with `inCalendar`; `text` search;
//! `start` / `uid` / `recurrenceId` comparators, default by start;
//! position and anchor paging after sorting), `CalendarEvent/changes`
//! and `CalendarEvent/set`. The session advertises the calendars
//! capability for the whole fixture iff it carries any `[[calendar]]`;
//! the per-account block is `limits::account_capabilities` (one
//! calendar per event, participant cap, inclusive UTC write bounds,
//! `mayCreateCalendar: false`, `maxExpandedQueryDuration: "PT0S"`, so
//! an explicit `expandRecurrences: true` is
//! `cannotCalculateOccurrences`). Events and calendars all scope by the
//! request's `accountId`.
//!
//! Recurrence rides `recurrenceRules` / `recurrenceOverrides` (exclusions
//! as `{"excluded": true}`, RDATE inclusions as `{}`, edited instances as
//! patches); the shared model and expander are `recurrence`. Calendar
//! status, participants and time-zone framing follow the rules held on
//! `Event` and `Series::in_frame` in the fixture; this module reads an
//! event's zone in the query's frame. See
//! `reference/protocols/jmap.md` for the date bounds and how
//! updates treat already-staged records beyond the limits.

mod jscalendar;
mod limits;

use jiff::Timestamp;
use serde_json::{Map, Value, json};
use std::cmp::Ordering;

use crate::fixture::{Calendar, Event, Fixture, MutationDiff};
use crate::jmap::{invalid_property, set_error, set_error_with_properties};
use crate::jmap_query::{Collation, Comparator, QueryKind, QueryWindow, unsupported_sort};
use crate::jmap_scope::{CreatedIds, SetScope};
use jscalendar::{
    Nominal, apply_participant_path_patch, parse_alerts, parse_jscalendar_recurrence_rules,
    parse_jscalendar_times, parse_location, parse_participants, parse_written_zone,
    serialize_event,
};
pub(crate) use limits::account_capabilities;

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
    // The calendar's zone (`Calendar::time_zone`), the one Google serves
    // as `calendarList.timeZone`; UTC when it names none.
    obj.insert(
        "timeZone".into(),
        Value::String(c.time_zone.clone().unwrap_or_else(|| "UTC".into())),
    );
    obj.insert("myRights".into(), my_rights(c.access_role));
    Value::Object(obj)
}

/// The JMAP Calendars `myRights` a fixture role projects. Event writes
/// (`mayWriteAll` / `mayWriteOwn`, and with them `mayUpdatePrivate` and
/// `mayRSVP`) follow `CalendarRole::can_write_events`, the rule
/// `CalendarEvent/set` enforces; `mayDelete` and `mayShare` are rights
/// over the calendar itself, the owner's alone. Reads are not gated by
/// role: a free/busy reader's `mayReadItems: false` is projected, not
/// enforced (the role simulates write capability, not free/busy
/// isolation).
fn my_rights(role: crate::fixture::CalendarRole) -> Value {
    use crate::fixture::CalendarRole;
    let write = role.can_write_events();
    let own = role.can_delete_calendar();
    let read_items = !matches!(role, CalendarRole::FreeBusyReader);
    json!({
        "mayReadFreeBusy": true,
        "mayReadItems": read_items,
        "mayWriteAll": write,
        "mayWriteOwn": write,
        "mayUpdatePrivate": write,
        "mayRSVP": write,
        "mayShare": own,
        "mayDelete": own,
    })
}

/// `forbidden` SetError for an event write in a calendar the account's
/// role does not let it write (`myRights` withholds `mayWriteAll`).
fn require_event_write(fix: &Fixture, account_id: &str, calendar_id: &str) -> Result<(), Value> {
    if fix.calendar_writes_events(account_id, calendar_id) {
        Ok(())
    } else {
        Err(set_error(
            "forbidden",
            &format!("calendar {calendar_id:?} is read-only for this account"),
        ))
    }
}

/// `CalendarEvent/get` projection: the JSCalendar codec plus the
/// server-set `isOrigin` (JMAP Calendars): whether this account's server
/// controls the event's scheduling. True when the event has no organizer
/// (it came from no invitation) or the organizer the projection emits is
/// the account's own address, its scheduling address
/// (`ParticipantIdentity/get`); false for an invitation from elsewhere.
/// The client sends `sendSchedulingMessages` on an RSVP only when it reads
/// false, so an absent value made it reply to itself on the organizer's
/// own copy. A write carrying `isOrigin` is ignored, as for every
/// server-set property.
fn serialize_event_for(fixture: &Fixture, e: &Event) -> Value {
    // JSCalendar spells a floating event (`timeZone: null`), but not one
    // whose two ends differ in kind (it has one `timeZone` and a
    // duration): such an event, and any whose edited occurrences mix
    // kinds, is served as it reads in its calendar's zone.
    let projected;
    let e = if !crate::recurrence::floating::uniform(e) {
        projected = crate::recurrence::floating::projected(
            e,
            &crate::recurrence::floating::calendar_zone(fixture, e),
        );
        &*projected
    } else {
        e
    };
    let mut v = serialize_event(e);
    let own = fixture.account(&e.account_id).map(|a| a.name.as_str());
    let origin = e
        .organizer()
        .is_none_or(|o| own.is_some_and(|me| o.address.matches_account(me)));
    if let Value::Object(m) = &mut v {
        m.insert("isOrigin".into(), Value::Bool(origin));
    }
    v
}

// ── ParticipantIdentity/get ─────────────────────────────────────────

/// `ParticipantIdentity/get` (JMAP Calendars): the addresses the account
/// takes part in scheduling as. The client's JMAP RSVP asks for them first
/// and answers as the participant whose `calendarAddress` matches one; with no
/// identity it cannot RSVP at all. Each account has exactly one, its own
/// address: id `participant-<accountId>`, `calendarAddress`
/// `mailto:<account name>` (the scheme the participant projection
/// emits), `isDefault` true. Scoped to the request's `accountId`; read
/// only (no `/set`, `/changes`).
pub(crate) fn participant_identity_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    let Some(account) = fixture.account(account_id) else {
        return Err(invalid_args("unknown accountId"));
    };
    let id = format!("participant-{account_id}");
    let identity = json!({
        "id": id,
        "name": account.name,
        "calendarAddress": crate::fixture::mailto_address(&account.name),
        "isDefault": true,
    });
    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => (vec![identity], vec![]),
        Some(Value::Array(requested)) => {
            let mut list = Vec::new();
            let mut not_found = Vec::new();
            for v in requested {
                let Some(want) = v.as_str() else {
                    return Err(invalid_args("ids must be an array of strings"));
                };
                if want == id && list.is_empty() {
                    list.push(identity.clone());
                } else if want != id {
                    not_found.push(Value::String(want.to_string()));
                }
            }
            (list, not_found)
        }
        Some(_) => return Err(invalid_args("ids must be an array or null")),
    };
    Ok(json!({
        "accountId": account_id,
        "state": fixture.state_for(account_id),
        "list": list,
        "notFound": not_found,
    }))
}

// ── CalendarEvent/get ───────────────────────────────────────────────

pub(crate) fn calendar_event_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;

    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            let all = fixture
                .listed_events_for(account_id)
                .map(|e| serialize_event_for(fixture, e))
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
                match fixture.listed_events_for(account_id).find(|e| e.id == id) {
                    Some(e) => list.push(serialize_event_for(fixture, e)),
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

// ── CalendarEvent/query ─────────────────────────────────────────────

/// `CalendarEvent/query` uses the same envelope as `Email/query`.
/// Range reads send `inCalendar`, `after`, and `before` in an AND
/// filter and name the viewer's `timeZone`. Search can send `text`.
/// This surface addresses stored events. Expanded ids would also need
/// occurrence addressing in `CalendarEvent/get` and `CalendarEvent/set`.
/// Each time predicate can match a different occurrence of the series.
/// Results are stored event ids, with start and id as the default order.
pub(crate) fn calendar_event_query(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    match args.get("expandRecurrences") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            return Err(json!({
                "type": "cannotCalculateOccurrences",
                "description": "Expanded CalendarEvent queries are unsupported",
            }));
        }
        Some(_) => return Err(invalid_args("expandRecurrences must be a boolean")),
    }

    // The zone the filter's LocalDateTime bounds are read in (JMAP
    // Calendars `CalendarEvent/query` `timeZone`, default `Etc/UTC`).
    let tz = match args.get("timeZone") {
        None => jiff::tz::TimeZone::UTC,
        Some(v) => v
            .as_str()
            .and_then(|z| crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana))
            .ok_or_else(|| invalid_args("timeZone must be a known IANA time zone id"))?,
    };
    let filter = crate::jmap_filter::Filter::parse(args.get("filter"), EventCondition::parse)?;

    let window = QueryWindow::parse(args, QueryKind::Records)?;
    let calculate_total = window.calculate_total;
    let sort = parse_event_sort(args.get("sort"))?;

    let mut matches: Vec<&Event> = fixture
        .listed_events_for(account_id)
        .filter(|e| filter.matches(&|condition| condition.matches(e, &tz)))
        .collect();
    matches.sort_by(|a, b| {
        sort.iter()
            .map(|(key, ascending)| {
                let order = match key {
                    EventSort::Start => a.start.cmp(&b.start),
                    EventSort::Uid(collation) => collation.compare(&a.id, &b.id),
                    // The mock only serves stored series and singles.
                    // None of them carries a recurrenceId.
                    EventSort::RecurrenceId => Ordering::Equal,
                };
                if *ascending { order } else { order.reverse() }
            })
            .find(|order| *order != Ordering::Equal)
            .unwrap_or_else(|| a.id.cmp(&b.id))
    });

    let total = matches.len();
    let page = window.resolve(&matches, |e| e.id.as_str())?;
    let ids: Vec<Value> = matches[page.range]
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
    out.insert("position".into(), Value::Number(page.position.into()));
    out.insert("ids".into(), Value::Array(ids));
    if let Some(served) = page.reduced_limit {
        out.insert("limit".into(), Value::Number(served.into()));
    }
    if calculate_total {
        out.insert("total".into(), Value::Number(total.into()));
    }
    Ok(Value::Object(out))
}

enum EventSort {
    Start,
    Uid(Collation),
    RecurrenceId,
}

fn parse_event_sort(value: Option<&Value>) -> Result<Vec<(EventSort, bool)>, Value> {
    let comparators = Comparator::parse_sort(value)?;
    if comparators.is_empty() {
        return Ok(vec![(EventSort::Start, true)]);
    }
    comparators
        .into_iter()
        .map(|c| {
            let key = match c.property {
                "start" => EventSort::Start,
                "uid" => EventSort::Uid(c.text_collation()?),
                "recurrenceId" => EventSort::RecurrenceId,
                other => {
                    return Err(unsupported_sort(&format!(
                        "CalendarEvent/query cannot sort by {other:?}"
                    )));
                }
            };
            Ok((key, c.ascending))
        })
        .collect()
}

/// Each condition applies to the series id returned by the query.
enum EventCondition {
    InCalendar(String),
    After(jiff::civil::DateTime),
    Before(jiff::civil::DateTime),
    Text(String),
}

impl EventCondition {
    fn parse(key: &str, value: &Value) -> Result<Self, Value> {
        let string = || {
            value
                .as_str()
                .ok_or_else(|| invalid_args(&format!("filter.{key} must be a string")))
        };
        let bound = || {
            string().and_then(|s| {
                crate::timeutil::parse_local_date_time(s).map_err(|_| {
                    invalid_args(&format!("filter.{key} must be a JSCalendar LocalDateTime"))
                })
            })
        };
        match key {
            "inCalendar" => Ok(Self::InCalendar(string()?.to_string())),
            "after" => bound().map(Self::After),
            "before" => bound().map(Self::Before),
            "text" => Ok(Self::Text(string()?.to_lowercase())),
            _ => Err(json!({
                "type": "unsupportedFilter",
                "description": format!("v0 does not support CalendarEvent filter.{key:?}"),
            })),
        }
    }

    fn matches(&self, event: &Event, zone: &jiff::tz::TimeZone) -> bool {
        match self {
            Self::InCalendar(id) => event.calendar_id == *id,
            Self::After(bound) => matches_event_bound(event, zone, *bound, true),
            Self::Before(bound) => matches_event_bound(event, zone, *bound, false),
            Self::Text(needle) => {
                let hit = |ev: &Event| {
                    ev.subject.to_lowercase().contains(needle)
                        || ev
                            .body_text
                            .as_deref()
                            .is_some_and(|d| d.to_lowercase().contains(needle))
                };
                hit(event)
                    || crate::recurrence::Series::of(event)
                        .live_overrides()
                        .iter()
                        .any(|occ| hit(&event.materialize(occ)))
            }
        }
    }
}

fn matches_event_bound(
    event: &Event,
    zone: &jiff::tz::TimeZone,
    bound: jiff::civil::DateTime,
    after: bool,
) -> bool {
    use crate::timeutil::{civil_utc, instant_to_local, utc};

    // All-day midnights are date labels. Floating timed endpoints need
    // the query frame for durations that cross a clock transition.
    let labels = event.is_all_day;
    let series = crate::recurrence::Series::of(event);
    let series = if labels {
        series
    } else {
        series.in_frame(zone)
    };
    let local = |ts| {
        if labels {
            civil_utc(ts)
        } else {
            instant_to_local(ts, zone)
        }
    };

    // Beyond this offset envelope, an instant cannot read on the wrong
    // side of the label in any zone. The hint never decides a match. In
    // particular, local starts can go backward during a fall transition.
    let margin = if labels { 0 } else { 26 };
    let limit = bound
        .checked_add(jiff::SignedDuration::from_hours(if after {
            -margin
        } else {
            margin
        }))
        .ok()
        .and_then(utc);
    if after {
        series
            .occurrences(limit)
            .any(|occ| !occ.excluded && local(occ.end) > bound)
    } else {
        series
            .occurrences(None)
            .take_while(|occ| limit.is_none_or(|stop| occ.start < stop))
            .any(|occ| !occ.excluded && local(occ.start) < bound)
    }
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
    let destroys = crate::jmap::destroy_ids(args)?;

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
                    let mut result = projected_maps(&event, body);
                    result.insert("id".into(), json!(server_id));
                    result.insert("uid".into(), json!(server_id));
                    fix.events.push(event);
                    diff.event_created.push(server_id.clone());
                    created.insert(client_id, &server_id);
                    created_out.insert(client_id.clone(), Value::Object(result));
                }
                Err(err) => {
                    not_created.insert(client_id.clone(), err);
                }
            }
        }

        // RFC 8620 §5.3: update and destroy ids are scoped to the
        // request's account and its listed calendars.
        let scope = SetScope::new(&account_id, created);
        let locate = |fix: &Fixture, raw: &str| {
            scope.record_id(raw).and_then(|id| {
                fix.events
                    .iter()
                    .position(|e| e.id == id && e.account_id == account_id && fix.event_listed(e))
                    .map(|idx| (id, idx))
            })
        };
        for (raw_id, patch) in &updates {
            let Some((id, idx)) = locate(fix, raw_id) else {
                not_updated.insert(raw_id.clone(), set_error("notFound", "no such event"));
                continue;
            };
            let mut clone = fix.events[idx].clone();
            // The role is judged at both ends: the calendar the event
            // sits in, and (for a move) the one the patch places it in.
            let applied = require_event_write(fix, &account_id, &clone.calendar_id)
                .and_then(|()| apply_event_patch(fix, scope, &mut clone, patch))
                .and_then(|()| require_event_write(fix, &account_id, &clone.calendar_id))
                .and_then(|()| limits::validate_write(fix, &clone, Some(&fix.events[idx])));
            match applied {
                Ok(()) => {
                    // A calendar move needs nothing extra: the change log
                    // derives where the event sat at both ends.
                    let result = projected_maps(&clone, patch);
                    fix.events[idx] = clone;
                    diff.event_updated.push(id.clone());
                    updated_out.insert(
                        id,
                        if result.is_empty() {
                            Value::Null
                        } else {
                            Value::Object(result)
                        },
                    );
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
            if let Err(err) = require_event_write(fix, &account_id, &parent) {
                not_destroyed.insert(id, err);
                continue;
            }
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

/// Values computed by the mock for whole-map writes. A correction to one
/// recurrence override is returned as the enclosing property.
fn projected_maps(event: &Event, write: &Value) -> Map<String, Value> {
    const MAPS: [&str; 3] = ["locations", "alerts", "participants"];
    let mut result = Map::new();
    let Some(write) = write.as_object() else {
        return result;
    };
    let override_writes: Vec<_> = write
        .get("recurrenceOverrides")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.as_str(), value))
        .chain(write.iter().filter_map(|(path, value)| {
            path.strip_prefix("recurrenceOverrides/")
                .map(|key| (key, value))
        }))
        .filter(|(_, value)| MAPS.iter().any(|name| value.get(name).is_some()))
        .collect();
    if override_writes.is_empty() && !MAPS.iter().any(|name| write.contains_key(*name)) {
        return result;
    }
    let projected = serialize_event(event);
    for name in MAPS {
        if write.get(name).is_some_and(|sent| sent != &projected[name]) {
            result.insert(name.into(), projected[name].clone());
        }
    }
    let overrides = &projected["recurrenceOverrides"];
    if override_writes.iter().any(|(key, sent)| {
        MAPS.iter().any(|name| {
            sent.get(name)
                .is_some_and(|value| value != &overrides[key][name])
        })
    }) && jscalendar::override_keys_are_distinct(event)
    {
        result.insert("recurrenceOverrides".into(), overrides.clone());
    }
    result
}

fn check_default_alerts(value: &Value) -> Result<(), Value> {
    if value.is_null() || value == &Value::Bool(false) {
        return Ok(());
    }
    Err(invalid_property(
        "useDefaultAlerts",
        "default alerts are unavailable",
    ))
}

fn parse_status(value: &Value) -> Result<Option<crate::fixture::EventStatus>, Value> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .and_then(crate::fixture::EventStatus::parse)
        .map(Some)
        .ok_or_else(|| invalid_property("status", "expected confirmed, tentative or cancelled"))
}

fn parse_availability(
    value: &Value,
    prior: Option<crate::fixture::EventAvailability>,
) -> Result<Option<crate::fixture::EventAvailability>, Value> {
    use crate::fixture::EventAvailability;
    match value.as_str() {
        Some("free") => Ok(Some(EventAvailability::Free)),
        Some("busy") => Ok(Some(EventAvailability::from_free(false, prior))),
        _ if value.is_null() => Ok(None),
        _ => Err(invalid_property("freeBusyStatus", "expected free or busy")),
    }
}

fn parse_privacy(
    value: &Value,
    prior: Option<crate::fixture::EventPrivacy>,
) -> Result<Option<crate::fixture::EventPrivacy>, Value> {
    use crate::fixture::EventPrivacy;
    match value.as_str() {
        Some("public") => Ok(Some(EventPrivacy::Public)),
        Some("private") if prior == Some(EventPrivacy::Personal) => Ok(prior),
        Some("private") => Ok(Some(EventPrivacy::Private)),
        Some("secret") => Ok(Some(EventPrivacy::Secret)),
        _ if value.is_null() => Ok(None),
        _ => Err(invalid_property(
            "privacy",
            "expected public, private or secret",
        )),
    }
}

fn event_text<'a>(key: &str, value: &'a Value) -> Result<Option<&'a str>, Value> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .map(Some)
        .ok_or_else(|| invalid_property(key, "expected a string"))
}

fn event_flag(key: &str, value: &Value) -> Result<bool, Value> {
    if value.is_null() {
        return Ok(false);
    }
    value
        .as_bool()
        .ok_or_else(|| invalid_property(key, "expected a boolean"))
}

fn validate_properties(obj: &Map<String, Value>, existing: Option<&str>) -> Result<(), Value> {
    for (key, value) in obj {
        match key.as_str() {
            "@type" if value == "Event" => {}
            "id" | "isOrigin" => {}
            "uid" if existing.is_some() && value.as_str() == existing => {}
            "calendarIds"
            | "title"
            | "description"
            | "start"
            | "duration"
            | "timeZone"
            | "showWithoutTime"
            | "status"
            | "freeBusyStatus"
            | "privacy"
            | "alerts"
            | "useDefaultAlerts"
            | "locations"
            | "participants"
            | "organizerCalendarAddress"
            | "recurrenceRule"
            | "recurrenceRules"
            | "recurrenceOverrides" => {}
            "excludedDates" if value.is_null() => {}
            path if existing.is_some()
                && ["calendarIds/", "participants/", "recurrenceOverrides/"]
                    .iter()
                    .any(|prefix| path.starts_with(prefix)) => {}
            _ => return Err(invalid_property(key, "unsupported event property or value")),
        }
    }
    if obj.contains_key("recurrenceRule") && obj.contains_key("recurrenceRules") {
        return Err(invalid_property(
            "recurrenceRule",
            "write only one recurrence rule property",
        ));
    }
    Ok(())
}

fn parse_written_rule(obj: &Map<String, Value>, all_day: bool) -> Result<Option<String>, Value> {
    if let Some(singular) = obj.get("recurrenceRule") {
        return parse_jscalendar_recurrence_rules(
            &if singular.is_null() {
                Value::Null
            } else {
                json!([singular])
            },
            all_day,
        )
        .map_err(|err| {
            invalid_property(
                "recurrenceRule",
                err["description"]
                    .as_str()
                    .unwrap_or("invalid recurrence rule"),
            )
        });
    }
    parse_jscalendar_recurrence_rules(obj.get("recurrenceRules").unwrap_or(&Value::Null), all_day)
}

fn check_organizer_address(event: &Event, value: Option<&Value>) -> Result<(), Value> {
    let Some(value) = value else {
        return Ok(());
    };
    let valid = match event.organizer() {
        Some(org) => value.as_str().is_some_and(|address| {
            crate::fixture::CalendarAddress::from_uri(address, None)
                .is_some_and(|address| org.address.key() == address.key())
        }),
        None => value.is_null(),
    };
    if valid {
        Ok(())
    } else {
        Err(invalid_property(
            "organizerCalendarAddress",
            "must match the owner participant",
        ))
    }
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
    require_event_write(fix, scope.account_id, &calendar_id)?;

    validate_properties(obj, None)?;
    let title = event_text("title", &body["title"])?
        .unwrap_or("")
        .to_owned();
    let description = event_text("description", &body["description"])?.map(str::to_owned);
    let is_all_day = event_flag("showWithoutTime", &body["showWithoutTime"])?;
    let start_str = obj
        .get("start")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_property("start", "missing start"))?;
    let duration_str = event_text("duration", &body["duration"])?.unwrap_or(if is_all_day {
        "P1D"
    } else {
        "PT1H"
    });
    let (time_zone, tz) = match obj.get("timeZone") {
        Some(v) => parse_written_zone(v)?,
        None => (None, None),
    };
    let times = parse_jscalendar_times(start_str, duration_str, is_all_day, tz.as_ref())
        .ok_or_else(|| {
            set_error_with_properties(
                "invalidProperties",
                "could not parse start/duration",
                &["start", "duration"],
            )
        })?;

    let location = parse_location(&body["locations"])
        .map_err(|message| invalid_property("locations", message))?;
    let reminders = parse_alerts(&body["alerts"], "alerts", &[])?;
    check_default_alerts(&body["useDefaultAlerts"])?;

    let participants = parse_participants(obj.get("participants"))
        .map_err(|message| invalid_property("participants", &message))?;

    let account_id = scope.account_id.to_string();
    let recurrence_rule = parse_written_rule(obj, is_all_day)?;
    let mut event = Event {
        id: String::new(),
        account_id,
        calendar_id,
        status: obj.get("status").map(parse_status).transpose()?.flatten(),
        availability: parse_availability(&body["freeBusyStatus"], None)?,
        privacy: parse_privacy(&body["privacy"], None)?,
        subject: title,
        body_preview: None,
        body_text: description,
        start: times.start,
        end: times.end,
        location,
        participants,
        is_all_day,
        recurrence_rule,
        recurrence_exdates: Vec::new(),
        recurrence_rdates: Vec::new(),
        // The written zone anchors the event (`Event::time_zone`).
        time_zone: time_zone.filter(|_| !is_all_day),
        // JSCalendar writes a duration, kept as written.
        duration: Some(times.duration),
        start_spelling: Default::default(),
        end_spelling: Default::default(),
        written_start: times.written,
        reminders,
        raw_ical: None,
        overrides: Default::default(),
    };
    check_organizer_address(&event, obj.get("organizerCalendarAddress"))?;
    if let Some(value) = obj.get("recurrenceOverrides") {
        jscalendar::replace_overrides(&mut event, value, &Default::default(), None)?;
    }
    let before = event.clone();
    settle_overrides(&mut event, &before)?;
    check_series(&event)?;
    limits::validate_write(fix, &event, None)?;
    let server_id = fix.mint_event_id();
    event.id.clone_from(&server_id);
    Ok((server_id, event))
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
    // A timing write to a floating event (any write to one JMAP was served
    // projected, `recurrence::floating::uniform`) first commits it as it
    // reads in its calendar's zone (`recurrence::floating`): the occurrence
    // codecs read an override start in the event's zone, and a
    // `timeZone: null` write is read as UTC, so an echo of
    // a served `timeZone: null` with a new start lands on UTC. A
    // metadata-only patch, or one that only excludes or retitles
    // occurrences, keeps a uniformly floating event floating.
    let moves_time = |v: &Value| {
        v.as_object().is_some_and(|o| {
            ["start", "duration", "timeZone", "showWithoutTime"]
                .iter()
                .any(|k| o.contains_key(*k))
        })
    };
    let timing = obj.iter().any(|(k, v)| match k.as_str() {
        "start" | "duration" | "timeZone" | "showWithoutTime" | "recurrenceRule"
        | "recurrenceRules" => true,
        "recurrenceOverrides" => v.as_object().is_some_and(|m| m.values().any(moves_time)),
        key if key.starts_with("recurrenceOverrides/") => {
            key.matches('/').count() > 1 || moves_time(v)
        }
        _ => false,
    });
    // A whole `recurrenceOverrides` map replaces every inclusion,
    // exclusion and edit: the keys its excluded entries may carry an
    // inclusion from are read off the record as served, and the replaced
    // state goes before any conversion so it blocks nothing.
    let original = event.clone();
    let whole_map = obj.contains_key("recurrenceOverrides");
    let prior_included = jscalendar::included_keys(event);
    if whole_map {
        event.recurrence_rdates.clear();
        event.recurrence_exdates.clear();
        event.overrides.clear();
    }
    if crate::recurrence::floating::must_concretize(event, timing) {
        let zone = crate::recurrence::floating::calendar_zone(fix, event);
        crate::recurrence::floating::concretize(event, &zone).map_err(|m| {
            set_error_with_properties("invalidProperties", &m, &["start", "recurrenceRules"])
        })?;
    }
    // `calendarIds` in either spelling - the whole map or the
    // `calendarIds/<id>` member paths a move sends - through the same
    // fold `ContactCard/set` uses: exactly one calendar, of the
    // request's account.
    if let Some(only) = scope.fold_single_membership(&event.calendar_id, &entries, "calendarIds")? {
        event.calendar_id = scope.calendar(fix, &only, "calendarIds")?;
    }
    validate_properties(obj, Some(&event.id))?;
    // The start as it reads BEFORE the patch, in the event's own terms:
    // the local wall clock in its zone for a timed event (a flip to
    // all-day takes the date from there, not from the UTC instant), the
    // label's midnight for an all-day one.
    let prior_local_start = event.anchor_civil();
    // The duration as the event read before the patch.
    let prior_duration = jscalendar::format_jscalendar_times(event).1;
    // The series frame before the patch, and each exclusion's local key
    // as projected in `recurrenceOverrides`.
    let prior_zone = event.time_zone.clone();
    let prior_all_day = event.is_all_day;
    // Every retained per-slot state by the local key it was served under:
    // inclusions, exclusions and edits move together on a zone or
    // all-day change.
    let prior_keys: Vec<jiff::civil::DateTime> = event
        .recurrence_exdates
        .iter()
        .map(|ex| jscalendar::slot_key(event, *ex))
        .collect();
    let prior_rdate_keys: Vec<jiff::civil::DateTime> = event
        .recurrence_rdates
        .iter()
        .map(|r| jscalendar::slot_key(event, *r))
        .collect();
    let prior_edits: Vec<(jiff::civil::DateTime, crate::recurrence::EventOverride)> = {
        let series = crate::recurrence::Series::of(event);
        event
            .overrides
            .iter()
            .filter_map(|(stamp, ov)| {
                let slot = series.slot_at(stamp)?;
                Some((jscalendar::slot_key(event, slot.slot), ov.clone()))
            })
            .collect()
    };
    // What a flag-only flip to all-day lands on: the local dates the
    // timed event covers, the same labels a Graph flip produces.
    let flip_labels = (!event.is_all_day).then(|| event.all_day_labels());
    for (k, v) in obj {
        match k.as_str() {
            "status" => {
                crate::fixture::EventStatus::apply_json(&mut event.status, parse_status(v)?);
            }
            "freeBusyStatus" => event.availability = parse_availability(v, event.availability)?,
            "privacy" => event.privacy = parse_privacy(v, event.privacy)?,
            "title" => event.subject = event_text(k, v)?.unwrap_or("").to_string(),
            "description" => {
                event.body_text = event_text(k, v)?.map(str::to_string);
            }
            "showWithoutTime" => {
                event.is_all_day = event_flag(k, v)?;
            }
            "start" | "duration" | "timeZone" => {
                // Defer; handled below after the loop so we don't
                // half-apply when only one of the two is patched.
            }
            "locations" => {
                event.location =
                    parse_location(v).map_err(|message| invalid_property("locations", message))?;
            }
            "alerts" => event.reminders = parse_alerts(v, "alerts", &event.reminders)?,
            "useDefaultAlerts" => check_default_alerts(v)?,
            "participants" => {
                let mut participants = parse_participants(Some(v))
                    .map_err(|message| invalid_property("participants", &message))?;
                crate::fixture::carry_dav_spelling(&mut participants, &event.participants);
                event.participants = participants;
            }
            key if key.starts_with("participants/") => {
                // Applied below from the decoded path.
            }
            key if key == "calendarIds" || key.starts_with("calendarIds/") => {
                // Folded above.
            }
            "recurrenceRule" | "recurrenceRules" | "recurrenceOverrides" => {
                // Applied after the times below: an `until` and an
                // override key are local date-times read against the
                // series as the patch leaves it.
            }
            key if key.starts_with("recurrenceOverrides/") => {}
            // Already validated, including compatibility echoes.
            _ => {}
        }
    }
    // Path-based participant patch. The client's JMAP RSVP does NOT replace
    // the whole `participants` object; it sends a single path-keyed
    // property `participants/{id}/participationStatus` per RFC 8620 §5.3
    // (a PatchObject). It is applied from the DECODED path `parse_patch`
    // produced, and refused when it addresses nothing it could store,
    // since reporting `updated` for an RSVP that recorded no answer is a
    // false success the client would trust.
    for entry in &entries {
        if let [property, _, ..] = entry.path.as_slice() {
            match property.as_str() {
                "participants" => {
                    apply_participant_path_patch(event, &entry.path[1..], entry.value)?;
                }
                "locations" | "alerts" | "useDefaultAlerts" => {
                    return Err(invalid_property(property, "replace the whole property"));
                }
                _ => {}
            }
        }
    }
    // Recompute start/end whenever any of `start` / `duration` /
    // `showWithoutTime` / `timeZone` is in the patch. The all-day case
    // matters even when start/duration are absent: flipping to all-day
    // (or back) without re-deriving leaves the event with mixed
    // mode (`is_all_day = true` but a `T`-bearing start/end).
    //
    // `timeZone` joins them: JSCalendar `start` is a LocalDateTime, so a
    // zone-only patch keeps the wall clock and moves the instant, as a
    // JSCalendar server does. A duration-only patch keeps the stored
    // start instant exactly (re-reading its local digits would move a
    // fold's second occurrence onto the first).
    let zone_patch = match obj.get("timeZone") {
        Some(v) => Some(parse_written_zone(v)?),
        None => None,
    };
    apply_time_patch(
        event,
        obj,
        zone_patch.as_ref(),
        prior_local_start,
        &prior_duration,
        flip_labels,
    )?;
    // A new rule replaces the old one and only the rule: `null` and `[]`
    // both remove it, and the inclusions, exclusions and edits stay for
    // `settle_overrides` to judge against what is left (an exclusion or
    // edit of a slot only the rule made goes; a series with no rule and no
    // inclusion keeps none). A supplied `recurrenceOverrides` (null
    // clears) sets them. Otherwise, when the patch moved the series' zone
    // or flipped it between timed and all-day, every inclusion, exclusion
    // and edit keeps the LOCAL key the client last read, as the start and
    // a floating `until` do: re-read in the new zone, or on its date for
    // an all-day series, or on its date at the new start's clock for a
    // timed one. This re-keying is the mock's conversion policy, not
    // something RFC 8984 defines, and it is lossy for exclusions: a series
    // with two daily times that excludes only the 15:00 one, flipped to
    // all-day and back with a 09:00 start, ends up excluding 09:00. An
    // inclusion that cannot be re-keyed (a gap reading, before the start)
    // or two inclusions or edits landing on one slot, or an edit landing
    // on an exclusion, refuse the whole write; the client sends the whole
    // map to drop such entries in the same request.
    check_organizer_address(event, obj.get("organizerCalendarAddress"))?;
    if obj.contains_key("recurrenceRule") || obj.contains_key("recurrenceRules") {
        event.recurrence_rule = parse_written_rule(obj, event.is_all_day)?;
    }
    if event.recurs() && event.start.subsec_nanosecond() != 0 {
        return Err(invalid_property(
            "start",
            "a recurring event must start on a whole second",
        ));
    }
    if let Some(value) = obj.get("recurrenceOverrides") {
        jscalendar::replace_overrides(event, value, &prior_included, Some(&original))?;
    } else {
        if prior_zone != event.time_zone || prior_all_day != event.is_all_day {
            let clock = event.anchor_civil().time();
            let moved = |key: jiff::civil::DateTime| {
                if event.is_all_day {
                    key.date().at(0, 0, 0, 0)
                } else if prior_all_day {
                    key.date().to_datetime(clock)
                } else {
                    key
                }
            };
            let moved_rdates: Vec<jiff::civil::DateTime> =
                prior_rdate_keys.iter().map(|k| moved(*k)).collect();
            let moved_exdates: Vec<jiff::civil::DateTime> =
                prior_keys.iter().map(|k| moved(*k)).collect();
            let moved_edits: Vec<(jiff::civil::DateTime, crate::recurrence::EventOverride)> =
                prior_edits
                    .iter()
                    .map(|(k, ov)| (moved(*k), ov.clone()))
                    .collect();
            let refuse = |m: &str| {
                set_error_with_properties(
                    "invalidProperties",
                    m,
                    &["timeZone", "showWithoutTime", "recurrenceOverrides"],
                )
            };
            // Inclusions first, minted from their keys in the new frame,
            // so the slots exclusions and edits re-key onto exist.
            event.recurrence_rdates.clear();
            event.recurrence_exdates.clear();
            event.overrides.clear();
            let mut rdates = Vec::new();
            for key in moved_rdates {
                let at = jscalendar::resolve_key(event, key).ok_or_else(|| {
                    refuse("an extra occurrence has no instant once the series moves")
                })?;
                rdates.push(at);
            }
            rdates.sort_unstable();
            let count = rdates.len();
            rdates.dedup();
            if rdates.len() != count {
                return Err(refuse("two extra occurrences land on one slot"));
            }
            event.recurrence_rdates = rdates;
            event.recurrence_exdates = moved_exdates
                .into_iter()
                .filter_map(|local| jscalendar::override_slot(event, local).map(|slot| slot.slot))
                .collect();
            event.recurrence_exdates.sort_unstable();
            event.recurrence_exdates.dedup();
            for (local, ov) in moved_edits {
                let Some(slot) = jscalendar::override_slot(event, local) else {
                    continue;
                };
                if event.recurrence_exdates.contains(&slot.slot)
                    || event.overrides.insert(slot.stamp(), ov).is_some()
                {
                    return Err(refuse("two moved occurrences land on one slot"));
                }
            }
        }
        let mut edits = Vec::new();
        for entry in &entries {
            if entry
                .path
                .first()
                .is_some_and(|part| part == "recurrenceOverrides")
            {
                let [_, key] = entry.path.as_slice() else {
                    return Err(crate::jmap::invalid_patch(
                        "expected recurrenceOverrides/<key>",
                    ));
                };
                edits.push((key, (!entry.value.is_null()).then_some(entry.value)));
            }
        }
        jscalendar::write_overrides(event, edits, &Default::default(), Some(&original))?;
    }
    check_series(event)?;
    settle_overrides(event, &original)
}

fn settle_overrides(event: &mut Event, before: &Event) -> Result<(), Value> {
    event.settle_overrides(before).map_err(|m| {
        set_error_with_properties(
            "invalidProperties",
            &m,
            &["start", "recurrenceRules", "recurrenceOverrides"],
        )
    })
}

/// The merged-record series check every write runs
/// (`recurrence::check_series`).
fn check_series(event: &Event) -> Result<(), Value> {
    event.check_series().map_err(|m| {
        set_error_with_properties(
            "invalidProperties",
            &m,
            &["start", "recurrenceRules", "recurrenceOverrides"],
        )
    })
}

/// The `start` / `duration` / `showWithoutTime` / `timeZone` half of a
/// `CalendarEvent/set` patch.
fn apply_time_patch(
    event: &mut Event,
    obj: &Map<String, Value>,
    zone_patch: Option<&jscalendar::WrittenZone>,
    prior_local_start: jiff::civil::DateTime,
    prior_duration: &str,
    flip_labels: Option<(Timestamp, Timestamp)>,
) -> Result<(), Value> {
    // `flip_labels` is set exactly when the event was timed before.
    let prior_all_day = flip_labels.is_none();
    let kind_changed = event.is_all_day != prior_all_day;
    // A zone patch moves a TIMED event's frame only when it names another
    // zone; an all-day event's stored zone is Graph's date frame, not a
    // JSCalendar zone, and is never replaced from here.
    let zone_changed =
        !event.is_all_day && zone_patch.is_some_and(|(name, _)| *name != event.time_zone);
    // Only a new start, zone or kind re-reads the start. A redundant
    // `showWithoutTime` or `timeZone` re-reading it would move a start on
    // a fold's second side to the first.
    if !obj.contains_key("start") && !kind_changed && !zone_changed {
        if let Some(v) = obj.get("duration") {
            let duration = v
                .as_str()
                .and_then(Nominal::parse)
                .ok_or_else(|| invalid_property("duration", "could not parse duration"))?;
            if event.is_all_day && !duration.is_whole_days() {
                return Err(invalid_property(
                    "duration",
                    "an all-day event's duration must be whole days",
                ));
            }
            event.duration = Some(duration);
            event.end_spelling = Default::default();
            event
                .recompute_end()
                .ok_or_else(|| invalid_property("duration", "duration out of range"))?;
        }
        return Ok(());
    }
    // The local start is read in the zone the event had BEFORE the
    // patch, then re-resolved in the zone it has after it.
    let start_str = obj
        .get("start")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if event.is_all_day {
                // A flip to all-day takes the LOCAL start date.
                prior_local_start.date().to_string()
            } else {
                // civil Display: the normalised LocalDateTime, fraction
                // included when the stored start has one; an all-day
                // start flips to timed at its midnight.
                prior_local_start.to_string()
            }
        });
    if event.is_all_day {
        if kind_changed {
            // A flip to all-day starts with no Graph date frame.
            event.time_zone = None;
        }
        if let Some((start, end)) = flip_labels
            && !obj.contains_key("start")
            && !obj.contains_key("duration")
        {
            event.start = start;
            event.end = end;
            event.written_start = None;
            event.start_spelling = Default::default();
            event.duration = None;
            event.end_spelling = Default::default();
            return Ok(());
        }
    } else {
        match zone_patch {
            Some((name, _)) => event.time_zone.clone_from(name),
            // A flip back to timed drops the all-day frame, which may be
            // UTC (a timed event stores none for UTC).
            None if kind_changed => event.time_zone = None,
            None => {}
        }
    }
    let old_span = event.end.duration_since(event.start);
    let secs = old_span.as_secs();
    // An untouched duration keeps the value the client last read.
    let default_duration = if event.is_all_day {
        format!("P{}D", (secs / 86400).max(1))
    } else {
        prior_duration.to_string()
    };
    let duration_str = obj
        .get("duration")
        .and_then(Value::as_str)
        .unwrap_or(&default_duration);
    let tz = event.zone();
    let times = parse_jscalendar_times(&start_str, duration_str, event.is_all_day, tz.as_ref())
        .ok_or_else(|| {
            set_error_with_properties(
                "invalidProperties",
                "could not parse start/duration",
                &["start", "duration"],
            )
        })?;
    event.set_written_start(times.start, times.written);
    event.end = times.end;
    event.duration = Some(times.duration);
    event.end_spelling = Default::default();
    Ok(())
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

fn invalid_args(description: &str) -> Value {
    json!({"type": "invalidArguments", "description": description})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn participant_identity_is_the_requested_account_own_address() {
        let fixture = crate::fixture::load(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixtures/multi-account-small.toml"
        )))
        .expect("fixture loads");
        for (account, address) in [
            ("account-primary", "primary@example.com"),
            ("account-secondary", "secondary@example.com"),
        ] {
            let got =
                participant_identity_get(&fixture, &json!({ "accountId": account })).expect("get");
            assert_eq!(got["accountId"], account);
            assert_eq!(got["notFound"], json!([]));
            let list = got["list"].as_array().expect("list");
            assert_eq!(list.len(), 1, "{got}");
            assert_eq!(list[0]["id"], format!("participant-{account}"));
            assert_eq!(list[0]["calendarAddress"], format!("mailto:{address}"));
            assert_eq!(list[0]["isDefault"], true);
        }
        let got = participant_identity_get(
            &fixture,
            &json!({ "accountId": "account-primary", "ids": ["participant-account-secondary"] }),
        )
        .expect("get");
        assert_eq!(got["list"], json!([]));
        assert_eq!(got["notFound"], json!(["participant-account-secondary"]));
        assert!(participant_identity_get(&fixture, &json!({ "accountId": "nobody" })).is_err());
    }
}
