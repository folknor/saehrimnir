//! The JSCalendar (RFC 8984) wire codec for the JMAP calendar surface:
//! a fixture `Event` to a JSCalendar object and back - start / duration
//! / timeZone, ISO 8601 durations, recurrence rules, alerts, and the
//! participant map with its address-derived id scheme.

use jiff::Timestamp;
use jiff::civil;
use serde_json::{Map, Value, json};

use crate::fixture::{CalendarAddress, Event, EventParticipant, ParticipationStatus};
use crate::jmap::{invalid_property, set_error_with_properties};
pub(super) use crate::recurrence::Nominal;
#[cfg(test)]
use crate::recurrence::parse_iso8601_duration;

/// Project a fixture `Event` to a JSCalendar object.
///
/// Field set covers what `crates/jmap/src/calendar_sync/payload.rs`
/// in ratatoskr reads back: `id`, `uid`, `calendarIds`, `title`,
/// `description`, `start`, `duration`, `showWithoutTime`, `timeZone`,
/// `status`, `locations`, `participants`, `recurrenceRules`,
/// `recurrenceOverrides`, `alerts`. `virtualLocations`
/// is omitted; the client tolerates absence on every field.
pub(super) fn serialize_event(e: &Event) -> Value {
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

    // `start` is the wall clock in the named zone, so a start on the
    // second side of a DST fold is served with the same digits as the
    // first and reads back an hour early (RFC 8984 resolves an ambiguous
    // LocalDateTime to the earlier instant). Kept deliberately: the named
    // zone is the series frame, and no JMAP write creates such a start.
    // See reference/ratatoskr-jmap-surface.md "Durations".
    let (start_str, duration_str) = format_jscalendar_times(e);
    out.insert("start".into(), Value::String(start_str));
    out.insert("duration".into(), Value::String(duration_str));
    // `start` above is the LocalDateTime the event's zone shows at its
    // stored instant, and `timeZone` names that zone, so a client reads
    // the right instant and expands any recurrence in the written zone.
    // UTC when the event has none. An all-day event's stored zone is
    // only the frame Graph placed its dates in, not a JSCalendar zone.
    // A floating event (CalDAV wrote it so) is JSCalendar's floating
    // time: `timeZone: null`, `start` its civil label.
    let zone = e.time_zone.clone().filter(|_| !e.is_all_day);
    out.insert(
        "timeZone".into(),
        if e.start_is_floating() {
            Value::Null
        } else {
            Value::String(zone.unwrap_or_else(|| "UTC".into()))
        },
    );
    if e.is_all_day {
        out.insert("showWithoutTime".into(), Value::Bool(true));
    }
    out.insert(
        "status".into(),
        json!(e.status.unwrap_or_default().as_str()),
    );

    if let Some(availability) = e.availability {
        out.insert(
            "freeBusyStatus".into(),
            json!(if availability.is_free() {
                "free"
            } else {
                "busy"
            }),
        );
    }
    if let Some(privacy) = e.privacy {
        use crate::fixture::EventPrivacy;
        out.insert(
            "privacy".into(),
            json!(match privacy {
                EventPrivacy::Public => "public",
                EventPrivacy::Private | EventPrivacy::Personal => "private",
                EventPrivacy::Secret => "secret",
            }),
        );
    }
    if let Some(org) = e.organizer() {
        out.insert("organizerCalendarAddress".into(), json!(org.address.uri()));
    }
    if let Some(loc) = &e.location {
        let mut locs = Map::new();
        locs.insert("loc1".into(), json!({"@type": "Location", "name": loc}));
        out.insert("locations".into(), Value::Object(locs));
    }

    let participants: Map<String, Value> = participant_ids(&e.participants)
        .into_iter()
        .zip(&e.participants)
        .map(|(id, row)| (id, serialize_participant(row)))
        .collect();
    if !participants.is_empty() {
        out.insert("participants".into(), Value::Object(participants));
    }

    if let Some(rrule) = &e.recurrence_rule {
        let parsed = crate::recurrence::ParsedRule::parse(rrule);
        if let Some(rule_obj) = jscalendar_recurrence_rule(&parsed, e) {
            out.insert("recurrenceRules".into(), Value::Array(vec![rule_obj]));
        }
    }
    if let Some(overrides) = serialize_recurrence_overrides(e) {
        out.insert("recurrenceOverrides".into(), overrides);
    }

    let alerts: Map<String, Value> = e
        .reminders
        .iter()
        .filter_map(serialize_alert)
        .enumerate()
        .map(|(idx, alert)| (format!("alert{}", idx + 1), alert))
        .collect();
    if !alerts.is_empty() {
        out.insert("alerts".into(), Value::Object(alerts));
    }

    Value::Object(out)
}

/// Project only alarms with a supported action and a valid trigger.
fn serialize_alert(r: &crate::fixture::Reminder) -> Option<Value> {
    let action = jscalendar_alert_action(r.action.as_deref())?;
    let trigger = if r.absolute {
        json!({
            "@type": "AbsoluteTrigger",
            "when": r.absolute_time()?.to_string(),
        })
    } else {
        json!({
            "@type": "OffsetTrigger",
            "offset": crate::fixture::Reminder::normalize_offset(&r.trigger)?,
            "relativeTo": if r.related_end { "end" } else { "start" },
        })
    };
    Some(json!({"@type": "Alert", "trigger": trigger, "action": action}))
}

fn jscalendar_alert_action(action: Option<&str>) -> Option<&'static str> {
    match action {
        None => Some("display"),
        Some(a) if a.eq_ignore_ascii_case("display") => Some("display"),
        Some(a) if a.eq_ignore_ascii_case("email") => Some("email"),
        Some(_) => None,
    }
}

/// Translate a parsed RRULE into a single JSCalendar
/// `RecurrenceRule` object (RFC 8984 4.3.3): `frequency`, `interval`,
/// `firstDayOfWeek`, `byDay` (`NDay` objects), `byMonthDay`, `byMonth`,
/// `byYearDay`, `byWeekNo`, `byHour`, `byMinute`, `bySecond`,
/// `bySetPosition`, `count`, `until`. Returns None when FREQ is missing
/// or the rule holds a part the parse does not model (only an authored
/// fixture can): emitting the rest would describe another series.
pub(super) fn jscalendar_recurrence_rule(
    rule: &crate::recurrence::ParsedRule,
    e: &Event,
) -> Option<Value> {
    let freq = rule.freq?;
    if !rule.unmodelled.is_empty() {
        return None;
    }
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
    fn numbers<T: Copy + Into<i64>>(obj: &mut Map<String, Value>, key: &str, v: &[T]) {
        if !v.is_empty() {
            let arr = v
                .iter()
                .map(|n| Value::Number((*n).into().into()))
                .collect();
            obj.insert(key.into(), Value::Array(arr));
        }
    }
    numbers(&mut obj, "byYearDay", &rule.by_year_day);
    numbers(&mut obj, "byWeekNo", &rule.by_week_no);
    numbers(&mut obj, "byHour", &rule.by_hour);
    numbers(&mut obj, "byMinute", &rule.by_minute);
    numbers(&mut obj, "bySecond", &rule.by_second);
    numbers(&mut obj, "bySetPosition", &rule.by_set_pos);
    if let Some(w) = rule.wkst
        && w != crate::recurrence::Weekday::Mo
    {
        obj.insert(
            "firstDayOfWeek".into(),
            Value::String(w.jscalendar().into()),
        );
    }
    if let Some(c) = rule.count {
        obj.insert("count".into(), Value::Number(c.into()));
    }
    if let Some(u) = rule.until {
        // JSCalendar `until` is a LocalDateTime in the event's zone: a
        // stored local reading as written, a UTC bound as the zone's wall
        // clock at it, a DATE as that day's start for an all-day series
        // and its last second for a timed one (inclusive either way).
        use crate::recurrence::Until;
        let local = match u {
            Until::Floating(dt) => dt,
            Until::Utc(t) => e.local(t),
            Until::Date(d) if e.is_all_day => d.to_datetime(civil::Time::midnight()),
            Until::Date(d) => d.at(23, 59, 59, 0),
        };
        obj.insert(
            "until".into(),
            Value::String(local.strftime("%Y-%m-%dT%H:%M:%S").to_string()),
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
/// A present `until` that is not a whole-second LocalDateTime is a
/// per-item `invalidProperties` rather than a rule silently stored
/// without its end (which turned a bounded series into an endless
/// one). A fractional `until` is refused because the stored RRULE
/// `UNTIL` has no fraction, so keeping it would move the boundary.
///
/// The `until` is stored in the kind it was written in: a local reading
/// (`recurrence::Until::Floating`), read in whatever zone the event has,
/// so a later zone-only patch moves the cutoff with the series; for an
/// all-day series a DATE. The iCalendar emitters lower it to UTC beside
/// a timed start. `count` together with `until` is refused (RFC 5545
/// forbids the pair).
pub(super) fn parse_jscalendar_recurrence_rules(
    v: &Value,
    all_day: bool,
) -> Result<Option<String>, Value> {
    use crate::recurrence::Until;
    if v.is_null() {
        return Ok(None);
    }
    let refuse = |m: &str| set_error_with_properties("invalidProperties", m, &["recurrenceRules"]);
    let first = v.as_array().and_then(|a| a.first());
    let until = match first.and_then(|f| f.get("until")) {
        // An explicit `until: null` is not a LocalDateTime either; reading
        // it as "absent" would store an unbounded series.
        None => None,
        Some(u) => {
            let dt = u
                .as_str()
                .and_then(|s| crate::timeutil::parse_local_date_time(s).ok())
                .filter(|dt| dt.subsec_nanosecond() == 0)
                .ok_or_else(|| {
                    refuse("recurrenceRules until must be a whole-second LocalDateTime")
                })?;
            Some(if all_day {
                Until::Date(dt.date())
            } else {
                Until::Floating(dt)
            })
        }
    };
    if until.is_some() && first.and_then(|f| f.get("count")).is_some() {
        return Err(refuse("recurrenceRules cannot carry both count and until"));
    }
    rrule_from_jscalendar(v, until, all_day)
}

pub(super) fn slot_key(event: &Event, at: Timestamp) -> civil::DateTime {
    let series = crate::recurrence::Series::of(event);
    series
        .slot_at(&series.stamp_at(at))
        .and_then(|slot| slot.civil.first().copied())
        .unwrap_or_else(|| event.local(at))
}

pub(super) fn override_slot(
    event: &Event,
    key: civil::DateTime,
) -> Option<crate::recurrence::Occurrence> {
    let series = crate::recurrence::Series::of(event);
    series.recurs().then(|| series.slot_at_civil(key)).flatten()
}

/// The slot instant a `recurrenceOverrides` key names in `event`: an
/// existing slot by any of its civil keys (generated aliases included),
/// else a new one MINTED from the key, which must be a reading the
/// series could hold as an inclusion: midnight for an all-day series, a
/// whole second, and a wall clock its zone shows (a gap reading names no
/// instant of its own).
pub(super) fn resolve_key(event: &Event, local: civil::DateTime) -> Option<Timestamp> {
    let series = crate::recurrence::Series::of(event);
    if series.recurs()
        && let Some(slot) = series.slot_at_civil(local)
    {
        return Some(slot.slot);
    }
    if local.subsec_nanosecond() != 0 {
        return None;
    }
    if event.is_all_day {
        if local.time() != civil::Time::midnight() {
            return None;
        }
        return crate::timeutil::utc_midnight(local.date());
    }
    if event.start_is_floating() {
        return crate::timeutil::utc(local);
    }
    match event.zone() {
        Some(tz) => match crate::timeutil::written_instant(local, Some(&tz))? {
            (at, None) => Some(at),
            (_, Some(_)) => None,
        },
        None => crate::timeutil::utc(local),
    }
}

/// The keys of `event`'s inclusions as `recurrenceOverrides` serves them
/// ([`slot_key`], the same selection the serializer uses): what a
/// whole-map write reads an `{"excluded": true}` key's provenance from.
pub(super) fn included_keys(event: &Event) -> std::collections::BTreeSet<civil::DateTime> {
    event
        .recurrence_rdates
        .iter()
        .map(|r| slot_key(event, *r))
        .collect()
}

/// Apply `recurrenceOverrides` entries. Every key is resolved first,
/// against the event as it stands ([`resolve_key`]); then each slot's
/// state - included, excluded, edited - is set from its value: `null`
/// clears all three; `{}` (or `{"excluded": false}`) includes the slot
/// (an RDATE, kept even where the rule also generates it, so the map
/// reads back unchanged); `{"excluded": true}` excludes a slot the
/// series holds, keeping any inclusion; any other patch edits the slot
/// (`"excluded": false` may stand beside it), including it when the rule
/// alone does not generate it. `carried` names keys whose inclusion
/// survives from before a whole-map write (see [`replace_overrides`]).
pub(super) fn write_overrides<'a>(
    event: &mut Event,
    edits: impl IntoIterator<Item = (impl AsRef<str>, Option<&'a Value>)>,
    carried: &std::collections::BTreeSet<civil::DateTime>,
    prior: Option<&Event>,
) -> Result<(), Value> {
    let bad = |message: &str| invalid_property("recurrenceOverrides", message);
    let mut seen = std::collections::BTreeSet::new();
    let mut resolved = Vec::new();
    for (key, patch) in edits {
        let local = crate::timeutil::parse_local_date_time(key.as_ref())
            .map_err(|_| bad("an override key must be a LocalDateTime"))?;
        let at = resolve_key(event, local).ok_or_else(|| {
            bad("override key names no slot and no instant the series could include")
        })?;
        let stamp = crate::recurrence::Series::of(event).stamp_at(at);
        if !seen.insert(stamp) {
            return Err(bad("two override keys name the same slot"));
        }
        resolved.push((local, at, stamp, patch));
    }
    for (local, at, stamp, patch) in resolved {
        event.recurrence_exdates.retain(|&x| x != at);
        event.overrides.remove(&stamp);
        let Some(patch) = patch else {
            event.recurrence_rdates.retain(|&r| r != at);
            continue;
        };
        let obj = patch
            .as_object()
            .ok_or_else(|| bad("an override must be an object or null"))?;
        let excluded = match obj.get("excluded") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(bad("excluded must be a boolean")),
        };
        if carried.contains(&local) && !event.recurrence_rdates.contains(&at) {
            event.recurrence_rdates.push(at);
            event.recurrence_rdates.sort_unstable();
        }
        // DTSTART and the rule's slots (the seed counts: DTSTART is always
        // a slot of its series).
        let rule_generates = {
            let series = crate::recurrence::Series::of(event);
            series.rule_slots().slot_at(&stamp).is_some()
        };
        if excluded {
            if obj.len() > 1 {
                return Err(bad("an excluded occurrence carries no patch"));
            }
            if !event.recurs() || (!rule_generates && !event.recurrence_rdates.contains(&at)) {
                return Err(bad("excluded key names no occurrence of the series"));
            }
            event.recurrence_exdates.push(at);
            continue;
        }
        let mut patch = obj.clone();
        patch.remove("excluded");
        if !rule_generates && !event.recurrence_rdates.contains(&at) {
            event.recurrence_rdates.push(at);
            event.recurrence_rdates.sort_unstable();
        }
        if patch.is_empty() {
            if !event.recurrence_rdates.contains(&at) {
                event.recurrence_rdates.push(at);
                event.recurrence_rdates.sort_unstable();
            }
            continue;
        }
        let slot = crate::recurrence::Series::of(event)
            .slots_only()
            .slot_at(&stamp)
            .filter(|_| event.recurs())
            .ok_or_else(|| bad("an occurrence edit needs a recurring series"))?;
        let prior_instance = prior.and_then(|event| {
            let slot = override_slot(event, local).filter(|slot| !slot.excluded)?;
            Some(event.materialize(&slot))
        });
        let edit =
            parse_occurrence_patch(event, &slot, &Value::Object(patch), prior_instance.as_ref())?;
        if edit.is_empty() {
            return Err(bad("an occurrence patch must assign a field"));
        }
        event.overrides.insert(stamp, edit);
    }
    event.recurrence_exdates.sort_unstable();
    event.recurrence_exdates.dedup();
    event.recurrence_rdates.sort_unstable();
    event.recurrence_rdates.dedup();
    Ok(())
}

/// A whole `recurrenceOverrides` write: the map replaces every
/// inclusion, exclusion and edit. A map is not enough to recreate an
/// EXCLUDED inclusion (it serves as `{"excluded": true}` alone), so a
/// supplied excluded key keeps the inclusion `prior` served under that
/// same key; a fresh map cannot exclude an inclusion it never made.
pub(super) fn replace_overrides(
    event: &mut Event,
    value: &Value,
    carried: &std::collections::BTreeSet<civil::DateTime>,
    prior: Option<&Event>,
) -> Result<(), Value> {
    event.recurrence_exdates.clear();
    event.recurrence_rdates.clear();
    event.overrides.clear();
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => write_overrides(
            event,
            map.iter().map(|(key, value)| (key, Some(value))),
            carried,
            prior,
        ),
        _ => Err(invalid_property(
            "recurrenceOverrides",
            "must be an object or null",
        )),
    }
}

fn parse_occurrence_patch(
    event: &Event,
    slot: &crate::recurrence::Occurrence,
    patch: &Value,
    prior: Option<&Event>,
) -> Result<crate::recurrence::EventOverride, Value> {
    use crate::recurrence::{EventOverride, OverrideEnd};
    let bad = |message: &str| invalid_property("recurrenceOverrides", message);
    let entries = crate::jmap::parse_patch(patch)?;
    let mut edit = EventOverride::default();
    let mut participant_paths = Vec::new();
    for entry in entries {
        let value = entry.value;
        let text = || value.as_str().ok_or_else(|| bad("expected a string"));
        let optional_text = || {
            if value.is_null() {
                Ok(None)
            } else {
                text().map(|s| Some(s.to_owned()))
            }
        };
        match entry.path.as_slice() {
            [name] => match name.as_str() {
                "start" => {
                    let times = parse_jscalendar_times(
                        text()?,
                        "P0D",
                        event.is_all_day,
                        event.zone().as_ref(),
                    )
                    .ok_or_else(|| bad("invalid occurrence start"))?;
                    edit.start = Some(times.start);
                    edit.written_start = times.written;
                    edit.start_spelling = Default::default();
                }
                "duration" => {
                    let duration = Nominal::parse(text()?)
                        .filter(|d| !event.is_all_day || d.is_whole_days())
                        .ok_or_else(|| bad("invalid occurrence duration"))?;
                    edit.end = Some(OverrideEnd::Duration(duration));
                }
                "status" => {
                    let status = super::parse_status(value)
                        .map_err(|_| bad("status must be confirmed, tentative or cancelled"))?;
                    edit.status = Some(status.unwrap_or_default());
                }
                "freeBusyStatus" => {
                    let available =
                        super::parse_availability(value, prior.unwrap_or(event).availability)
                            .map_err(|_| bad("freeBusyStatus must be free or busy"))?;
                    edit.availability = Some(available.unwrap_or_default());
                }
                "title" => edit.subject = Some(text()?.to_owned()),
                "description" => edit.body_text = Some(optional_text()?),
                "locations" => {
                    edit.location = Some(parse_location(value).map_err(bad)?);
                }
                "participants" => {
                    let mut participants =
                        parse_participants(Some(value)).map_err(|message| bad(&message))?;
                    let owner = participants.iter().find(|row| row.owner);
                    let master_owner = event.organizer();
                    if owner.is_some_and(|owner| {
                        master_owner
                            .is_none_or(|master| master.address.key() != owner.address.key())
                    }) {
                        return Err(bad("cannot change the organizer of an occurrence"));
                    }
                    if owner.is_none() {
                        participants =
                            crate::fixture::join_organizer(participants, master_owner.cloned());
                    }
                    crate::fixture::carry_dav_spelling(
                        &mut participants,
                        &prior.unwrap_or(event).participants,
                    );
                    edit.participants = Some(participants);
                }
                "alerts" => {
                    edit.reminders = Some(parse_alerts(
                        value,
                        "recurrenceOverrides",
                        &prior.unwrap_or(event).reminders,
                    )?);
                }
                "useDefaultAlerts" if value.is_null() || value == &Value::Bool(false) => {}
                _ => return Err(bad("unsupported occurrence patch property")),
            },
            [name, ..] if name == "participants" => participant_paths.push(entry),
            _ => return Err(bad("unsupported occurrence patch path")),
        }
    }
    let mut instance = event.materialize(slot);
    instance.participants.clone_from(&event.participants);
    for entry in participant_paths {
        apply_participant_path_patch(&mut instance, &entry.path[1..], entry.value)?;
        let id = &entry.path[1];
        let ids = participant_ids(&instance.participants);
        if let Some(index) = ids.iter().position(|candidate| candidate == id) {
            let attendee = &instance.participants[index];
            edit.statuses
                .insert(attendee.address.key(), attendee.status);
        }
    }
    Ok(edit)
}

pub(super) fn parse_location(value: &Value) -> Result<Option<String>, &'static str> {
    if value.is_null() {
        return Ok(None);
    }
    let map = value.as_object().ok_or("expected a location map or null")?;
    if map.len() > 1 {
        return Err("the mock stores one location name");
    }
    map.values()
        .next()
        .map(|location| {
            let object = location.as_object().ok_or("expected a Location object")?;
            if !object
                .keys()
                .all(|key| matches!(key.as_str(), "@type" | "name"))
                || object
                    .get("@type")
                    .is_some_and(|value| value.as_str() != Some("Location"))
            {
                return Err("only the location name can be stored");
            }
            object
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or("expected a location name")
        })
        .transpose()
}

pub(super) fn parse_alerts(
    value: &Value,
    property: &str,
    prior: &[crate::fixture::Reminder],
) -> Result<Vec<crate::fixture::Reminder>, Value> {
    let bad = || {
        invalid_property(
            property,
            "expected a supported whole-second JSCalendar alert",
        )
    };
    let empty = Map::new();
    let map = if value.is_null() {
        &empty
    } else {
        value.as_object().ok_or_else(bad)?
    };
    let mut alerts: Vec<_> = map.iter().collect();
    // Keep the relative order of read-back keys even when a client
    // removes a reminder from the middle of the map.
    alerts.sort_by_key(|&(key, _)| {
        let index = key
            .strip_prefix("alert")
            .filter(|suffix| !suffix.starts_with(['0', '+']))
            .and_then(|suffix| suffix.parse::<usize>().ok());
        (index.is_none(), index, key)
    });
    let prior_visible: Vec<_> = prior
        .iter()
        .filter(|alarm| serialize_alert(alarm).is_some())
        .collect();
    let mut visible = alerts
        .into_iter()
        .map(|(key, alert)| {
            let alert = alert.as_object().ok_or_else(bad)?;
            if !alert
                .keys()
                .all(|key| matches!(key.as_str(), "@type" | "trigger" | "action"))
                || alert
                    .get("@type")
                    .is_some_and(|value| value.as_str() != Some("Alert"))
            {
                return Err(bad());
            }
            let trigger = alert
                .get("trigger")
                .and_then(Value::as_object)
                .ok_or_else(bad)?;
            let string = |key| trigger.get(key).and_then(Value::as_str).ok_or_else(bad);
            let (trigger, absolute, related_end) = match string("@type")? {
                "OffsetTrigger"
                    if trigger
                        .keys()
                        .all(|key| matches!(key.as_str(), "@type" | "offset" | "relativeTo")) =>
                {
                    let offset = crate::fixture::Reminder::normalize_offset(string("offset")?)
                        .ok_or_else(bad)?;
                    let related_end = match trigger.get("relativeTo") {
                        None => false,
                        Some(value) if value.as_str() == Some("start") => false,
                        Some(value) if value.as_str() == Some("end") => true,
                        _ => return Err(bad()),
                    };
                    (offset, false, related_end)
                }
                "AbsoluteTrigger"
                    if trigger
                        .keys()
                        .all(|key| matches!(key.as_str(), "@type" | "when")) =>
                {
                    let at = crate::timeutil::parse_utc_date(string("when")?).map_err(|_| bad())?;
                    if at.subsec_nanosecond() != 0 {
                        return Err(bad());
                    }
                    (at.strftime("%Y%m%dT%H%M%SZ").to_string(), true, false)
                }
                _ => return Err(bad()),
            };
            let action = match alert.get("action") {
                None => None,
                Some(value) => match value.as_str() {
                    Some("display") => None,
                    Some("email") => Some("EMAIL".to_owned()),
                    _ => return Err(bad()),
                },
            };
            let alarm = crate::fixture::Reminder {
                trigger,
                absolute,
                related_end,
                action,
                email: None,
                ical: None,
            };
            let existing = key
                .strip_prefix("alert")
                .filter(|n| !n.starts_with(['0', '+']))
                .and_then(|n| n.parse::<usize>().ok())
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| prior_visible.get(n).copied());
            Ok((
                key.as_str(),
                existing
                    .filter(|old| {
                        old.related_end == alarm.related_end
                            && jscalendar_alert_action(old.action.as_deref())
                                == jscalendar_alert_action(alarm.action.as_deref())
                            && if absolute {
                                old.absolute_time() == alarm.absolute_time()
                            } else {
                                old.relative_time() == alarm.relative_time()
                            }
                    })
                    .cloned()
                    .unwrap_or(alarm),
            ))
        })
        .collect::<Result<Vec<_>, Value>>()?
        .into_iter()
        .peekable();
    // Unprojectable alarms keep their position amongst the visible alarms.
    let mut merged = Vec::new();
    let mut index = 0;
    for alarm in prior {
        if serialize_alert(alarm).is_none() {
            merged.push(alarm.clone());
        } else {
            index += 1;
            if visible
                .peek()
                .is_some_and(|(key, _)| *key == format!("alert{index}"))
                && let Some((_, alarm)) = visible.next()
            {
                merged.push(alarm);
            }
        }
    }
    merged.extend(visible.map(|(_, alarm)| alarm));
    Ok(merged)
}

/// The `recurrenceOverrides` projection of an event's exclusions and
/// edited occurrences: each keyed by its LocalDateTime in the event's
/// zone (midnight of the date for all-day). A key cannot tell a fold's
/// two sides apart. An edited occurrence is a PatchObject naming only
/// the properties its override sets ([`crate::recurrence::EventOverride`]),
/// each with the occurrence's effective value, so an unnamed one keeps
/// inheriting from the master as the store does.
pub(super) fn serialize_recurrence_overrides(e: &Event) -> Option<Value> {
    let edited = crate::recurrence::Series::of(e).live_overrides();
    if e.recurrence_exdates.is_empty() && edited.is_empty() && e.recurrence_rdates.is_empty() {
        return None;
    }
    let mut map = Map::new();
    // An inclusion is `{}`; an edit or an exclusion of the same slot
    // replaces it below (one key holds one value: excluded, else the
    // edit, else the bare inclusion).
    for r in &e.recurrence_rdates {
        map.insert(slot_key(e, *r).to_string(), json!({}));
    }
    for occ in &edited {
        let Some(ov) = e.overrides.get(&occ.stamp()) else {
            continue;
        };
        let key = override_output_key(e, occ);
        let mut eff = e.materialize(occ);
        if let Some(crate::recurrence::OverrideEnd::Duration(duration)) = &ov.end {
            eff.duration = Some(*duration);
        }
        let full = serialize_event(&eff);
        let mut patch = Map::new();
        let mut take = |name: &str| {
            patch.insert(
                name.to_string(),
                full.get(name).cloned().unwrap_or(Value::Null),
            );
        };
        if ov.start.is_some() {
            take("start");
        }
        // An end the override does not pin is inherited (the master's
        // end rule from the moved start), so it is no patch entry.
        if ov.end.is_some() {
            take("duration");
        }
        if ov.availability.is_some() {
            take("freeBusyStatus");
        }
        if ov.status.is_some() {
            take("status");
        }
        if ov.subject.is_some() {
            take("title");
        }
        if ov.body_text.is_some() {
            take("description");
        }
        if ov.location.is_some() {
            take("locations");
        }
        if ov.reminders.is_some() {
            take("alerts");
        }
        if ov.participants.is_some() {
            take("participants");
        } else {
            for (id, att) in participant_ids(&eff.participants)
                .into_iter()
                .zip(&eff.participants)
            {
                if ov.statuses.contains_key(&att.address.key()) {
                    let status = serialize_participant(att);
                    patch.insert(
                        format!("participants/{id}/participationStatus"),
                        status
                            .get("participationStatus")
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                }
            }
        }
        map.insert(key.to_string(), Value::Object(patch));
    }
    for ex in &e.recurrence_exdates {
        let key = slot_key(e, *ex);
        map.insert(key.to_string(), json!({ "excluded": true }));
    }
    Some(Value::Object(map))
}

fn override_output_key(e: &Event, occurrence: &crate::recurrence::Occurrence) -> civil::DateTime {
    if e.is_all_day {
        crate::timeutil::civil_utc(occurrence.slot)
            .date()
            .at(0, 0, 0, 0)
    } else {
        slot_key(e, occurrence.slot)
    }
}

/// An inclusion and its own edit or exclusion share one key by design.
/// Two distinct slots at the same wall-clock time cannot share one.
pub(super) fn override_keys_are_distinct(e: &Event) -> bool {
    let series = crate::recurrence::Series::of(e);
    let mut slots = std::collections::BTreeMap::new();
    let dates = e
        .recurrence_rdates
        .iter()
        .chain(&e.recurrence_exdates)
        .map(|&at| (slot_key(e, at), series.stamp_at(at)));
    let edits = series.live_overrides();
    dates
        .chain(
            edits
                .iter()
                .map(|occ| (override_output_key(e, occ), occ.stamp())),
        )
        .all(|(key, stamp)| {
            slots
                .insert(key, stamp)
                .is_none_or(|previous| previous == stamp)
        })
}

/// Read the first `RecurrenceRule` of a `recurrenceRules` array into the
/// stored RRULE. Every property is stored or refused: an unknown one, a
/// wrongly typed or out-of-range value, a sub-daily `frequency` (the
/// expander serves none), a non-Gregorian `rscale`, a `skip` other than
/// `omit` or a leap month (`"3L"`) is `invalidProperties`, never dropped,
/// and the result passes the same RFC 5545 checks every other write does
/// ([`crate::recurrence::check_written_rule`], against a LocalDateTime
/// start). An empty array is no rule; a second rule is refused (the
/// model holds one).
pub(super) fn rrule_from_jscalendar(
    v: &Value,
    until: Option<crate::recurrence::Until>,
    all_day: bool,
) -> Result<Option<String>, Value> {
    use crate::recurrence::{ByDay, Frequency, ParsedRule, StartKind, Weekday};
    let refuse = |m: &str| set_error_with_properties("invalidProperties", m, &["recurrenceRules"]);
    let arr = v
        .as_array()
        .ok_or_else(|| refuse("recurrenceRules must be an array"))?;
    let Some(first) = arr.first() else {
        return Ok(None);
    };
    if arr.len() > 1 {
        return Err(refuse("only one recurrence rule is stored"));
    }
    let first = first
        .as_object()
        .ok_or_else(|| refuse("a recurrence rule must be an object"))?;
    let ints = |key: &str, lo: i64, hi: i64, zero: bool| -> Result<Vec<i64>, Value> {
        let Some(v) = first.get(key) else {
            return Ok(Vec::new());
        };
        v.as_array()
            .ok_or_else(|| refuse(&format!("recurrenceRules {key} must be an array")))?
            .iter()
            .map(|n| {
                n.as_i64()
                    .filter(|n| (lo..=hi).contains(n) && (zero || *n != 0))
                    .ok_or_else(|| refuse(&format!("recurrenceRules {key} value out of range")))
            })
            .collect()
    };
    let mut rule = ParsedRule::default();
    for (key, val) in first {
        match key.as_str() {
            "@type" if val == "RecurrenceRule" => {}
            "frequency" => {
                rule.freq = Some(match val.as_str() {
                    Some("daily") => Frequency::Daily,
                    Some("weekly") => Frequency::Weekly,
                    Some("monthly") => Frequency::Monthly,
                    Some("yearly") => Frequency::Yearly,
                    _ => return Err(refuse("frequency must be daily, weekly, monthly or yearly")),
                });
            }
            "interval" => {
                rule.interval = Some(
                    val.as_u64()
                        .filter(|n| *n >= 1)
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| refuse("interval must be a positive integer"))?,
                );
            }
            "count" => {
                rule.count = Some(
                    val.as_u64()
                        .filter(|n| *n >= 1)
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| refuse("count must be a positive integer"))?,
                );
            }
            "rscale" if val == "gregorian" => {}
            "skip" if val == "omit" => {}
            "firstDayOfWeek" => {
                rule.wkst = Some(
                    val.as_str()
                        .and_then(Weekday::parse_short)
                        .ok_or_else(|| refuse("firstDayOfWeek must be a day"))?,
                );
            }
            "byDay" => {
                let days = val
                    .as_array()
                    .ok_or_else(|| refuse("byDay must be an array"))?;
                for d in days {
                    let o = d
                        .as_object()
                        .ok_or_else(|| refuse("byDay entries must be NDay objects"))?;
                    let mut weekday = None;
                    let mut ordinal = None;
                    for (k, v) in o {
                        match k.as_str() {
                            "@type" if v == "NDay" => {}
                            "day" => weekday = v.as_str().and_then(Weekday::parse_short),
                            "nthOfPeriod" => {
                                ordinal = Some(
                                    v.as_i64()
                                        .filter(|n| *n != 0 && (-53..=53).contains(n))
                                        .and_then(|n| i32::try_from(n).ok())
                                        .ok_or_else(|| refuse("nthOfPeriod out of range"))?,
                                );
                            }
                            other => {
                                return Err(refuse(&format!("NDay {other} is not stored")));
                            }
                        }
                    }
                    let weekday = weekday.ok_or_else(|| refuse("an NDay needs a day"))?;
                    rule.by_day.push(ByDay { ordinal, weekday });
                }
            }
            "byMonth" => {
                let months = val
                    .as_array()
                    .ok_or_else(|| refuse("byMonth must be an array"))?;
                for m in months {
                    rule.by_month.push(
                        m.as_str()
                            .and_then(|s| s.parse::<u8>().ok())
                            .filter(|n| (1..=12).contains(n))
                            .ok_or_else(|| refuse("byMonth values are \"1\" to \"12\""))?,
                    );
                }
            }
            "byMonthDay" | "byYearDay" | "byWeekNo" | "byHour" | "byMinute" | "bySecond"
            | "bySetPosition" => {}
            "until" => {}
            other => return Err(refuse(&format!("recurrence rule {other} is not stored"))),
        }
    }
    // Every value was range-checked by `ints`, so each conversion holds.
    fn conv<T: TryFrom<i64>>(v: Vec<i64>) -> Vec<T> {
        v.into_iter().filter_map(|n| T::try_from(n).ok()).collect()
    }
    rule.by_month_day = conv(ints("byMonthDay", -31, 31, false)?);
    rule.by_year_day = conv(ints("byYearDay", -366, 366, false)?);
    rule.by_week_no = conv(ints("byWeekNo", -53, 53, false)?);
    rule.by_hour = conv(ints("byHour", 0, 23, true)?);
    rule.by_minute = conv(ints("byMinute", 0, 59, true)?);
    rule.by_second = conv(ints("bySecond", 0, 60, true)?);
    rule.by_set_pos = conv(ints("bySetPosition", -366, 366, false)?);
    if rule.freq.is_none() {
        return Err(refuse("a recurrence rule needs a frequency"));
    }
    rule.until = until;
    let raw = crate::recurrence::format_rrule(&rule)
        .ok_or_else(|| refuse("a recurrence rule needs a frequency"))?;
    let kind = if all_day {
        StartKind::Date
    } else {
        StartKind::Floating
    };
    crate::recurrence::check_written_rule(&raw, kind).map_err(|m| refuse(&m))?;
    Ok(Some(raw))
}

fn serialize_participant(row: &EventParticipant) -> Value {
    let addr = &row.address;
    let mut p = Map::new();
    p.insert("@type".into(), json!("Participant"));
    if let Some(name) = &addr.name {
        p.insert("name".into(), json!(name));
    }
    let uri = addr.uri();
    if let Some(mailbox) = addr.mailbox() {
        p.insert("email".into(), json!(mailbox));
        p.insert("sendTo".into(), json!({"imip": uri}));
    }
    p.insert("calendarAddress".into(), json!(uri));
    let mut roles: Map<String, Value> = row
        .roles
        .iter()
        .map(|role| (role.clone(), Value::Bool(true)))
        .collect();
    if row.owner {
        roles.insert("owner".into(), Value::Bool(true));
    }
    p.insert("roles".into(), Value::Object(roles));
    p.insert(
        "participationStatus".into(),
        json!(row.status.as_jscalendar()),
    );
    if let Some(kind) = &row.kind {
        p.insert("kind".into(), json!(kind));
    }
    if let Some(expect_reply) = row.expect_reply {
        p.insert("expectReply".into(), json!(expect_reply));
    }
    Value::Object(p)
}

fn participant_address(
    participant: &Map<String, Value>,
    name: Option<String>,
) -> Result<CalendarAddress, &'static str> {
    if let Some(value) = participant.get("calendarAddress") {
        return value
            .as_str()
            .and_then(|uri| CalendarAddress::from_uri(uri, name))
            .ok_or("calendarAddress must be an absolute calendar URI");
    }
    if let Some(imip) = participant
        .get("sendTo")
        .map(|value| value.as_object().ok_or("sendTo must be an object"))
        .transpose()?
        .and_then(|methods| methods.get("imip"))
    {
        return imip
            .as_str()
            .and_then(|uri| CalendarAddress::from_uri(uri, name))
            .filter(|address| address.mailbox().is_some())
            .ok_or("sendTo.imip must be a single-mailbox mailto URI");
    }
    participant
        .get("email")
        .and_then(Value::as_str)
        .and_then(|email| CalendarAddress::from_mailbox(email.to_owned(), name))
        .ok_or("expected a participant mailbox")
}

fn jscalendar_status(value: &Value) -> Option<ParticipationStatus> {
    match value.as_str()? {
        "needs-action" => Some(ParticipationStatus::NeedsAction),
        "accepted" => Some(ParticipationStatus::Accepted),
        "declined" => Some(ParticipationStatus::Declined),
        "tentative" => Some(ParticipationStatus::Tentative),
        "delegated" => Some(ParticipationStatus::Delegated),
        _ => None,
    }
}

pub(super) fn parse_participants(v: Option<&Value>) -> Result<Vec<EventParticipant>, String> {
    let Some(v) = v.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let obj = v
        .as_object()
        .ok_or("participants must be an object or null")?;
    let mut organizer = None;
    let mut attendees = Vec::new();
    for (id, value) in obj {
        let bad = |reason: &str| format!("participants/{id}: {reason}");
        let participant = value.as_object().ok_or_else(|| bad("expected an object"))?;
        for (key, value) in participant {
            match key.as_str() {
                "@type" if value == "Participant" => {}
                "calendarAddress"
                | "sendTo"
                | "email"
                | "name"
                | "roles"
                | "kind"
                | "expectReply"
                | "participationStatus" => {}
                _ => return Err(bad("unsupported participant property or value")),
            }
        }
        let name = participant
            .get("name")
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| bad("name must be a string"))
            })
            .transpose()?;
        let address = participant_address(participant, name).map_err(bad)?;
        let mut row = EventParticipant::new(address);
        if let Some(value) = participant.get("roles") {
            let roles = value
                .as_object()
                .filter(|roles| !roles.is_empty())
                .ok_or_else(|| bad("roles must be a nonempty object"))?;
            row.roles.clear();
            for (role, enabled) in roles {
                if enabled != &Value::Bool(true) {
                    return Err(bad("role-set values must be true"));
                }
                match role.as_str() {
                    "owner" => row.owner = true,
                    "attendee" | "optional" | "informational" | "chair" | "contact"
                    | "resource" => {
                        row.roles.insert(role.clone());
                    }
                    _ => return Err(bad("unsupported participant role")),
                }
            }
        }
        row.status = participant
            .get("participationStatus")
            .map(|value| {
                jscalendar_status(value).ok_or_else(|| bad("unsupported participationStatus"))
            })
            .transpose()?
            .unwrap_or(if row.owner {
                ParticipationStatus::Accepted
            } else {
                ParticipationStatus::NeedsAction
            });
        row.kind = participant
            .get("kind")
            .map(|value| {
                value
                    .as_str()
                    .filter(|kind| EventParticipant::is_kind(kind))
                    .map(str::to_owned)
                    .ok_or_else(|| bad("unsupported participant kind"))
            })
            .transpose()?;
        row.expect_reply = participant
            .get("expectReply")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| bad("expectReply must be a boolean"))
            })
            .transpose()?;
        if row.owner {
            if organizer.replace(row).is_some() {
                return Err(bad("the mock supports one organizer"));
            }
        } else {
            attendees.push(row);
        }
    }
    Ok(crate::fixture::join_organizer(attendees, organizer))
}

/// Apply a JMAP path-based participant patch of the exact shape
/// the client's RSVP sends: decoded path `{id}` / `participationStatus`,
/// value a JSCalendar status string. `{id}` is resolved through the same
/// [`attendee_ids`] the read projection keys participants by. Refused
/// (`invalidProperties`) when it would store nothing: an id naming no
/// participant, or an id shared by several rows of one address (ambiguous, as
/// the client's own match treats it), any other sub-property, or a status
/// value JSCalendar does not define.
pub(super) fn apply_participant_path_patch(
    event: &mut Event,
    path: &[String],
    value: &Value,
) -> Result<(), Value> {
    let refuse = |why: &str| Err(invalid_property("participants", why));
    let [pid, field] = path else {
        return refuse("only participants/{id}/participationStatus is writable by path");
    };
    if field != "participationStatus" {
        return refuse("only participants/{id}/participationStatus is writable by path");
    }
    let Some(status) = jscalendar_status(value) else {
        return refuse("participationStatus must be a JSCalendar participation status");
    };
    let ids = participant_ids(&event.participants);
    // Ids are unique per event (`attendee_ids` suffixes repeats).
    let Some(idx) = ids.iter().position(|id| id == pid) else {
        return refuse("participant id names no attendee whose status can be written");
    };
    let key = event.participants[idx].address.key();
    if event
        .participants
        .iter()
        .filter(|a| a.address.key() == key)
        .count()
        > 1
    {
        return refuse("participant address appears on several attendees");
    }
    event.participants[idx].status = status;
    Ok(())
}

/// The JSCalendar participant id of each attendee, in list order.
///
/// Derived from the attendee's scheduling address, so an id keeps naming
/// the same person when the list is reordered or another attendee is
/// added or removed (a positional `att{N}` re-pointed every id after the
/// change, so an RSVP read before it patched someone else). The
/// encoding is injective into the RFC 8984 `Id` alphabet (ALPHA, DIGIT,
/// `-`, `_`): `att-`, then each byte of the calendar address key kept when
/// alphanumeric and otherwise written `_XX` (upper hex). `-` is always
/// escaped, so the only bare `-` after the prefix is a duplicate suffix:
/// every row whose base id appears more than once gets `-1`, `-2`, ...
/// in list order, so every row stays visible in the participant map.
/// The `Id` type caps ids at 255 octets; an address whose escaped form
/// would exceed that is keyed `atx-` + the 64-bit FNV-1a hash of its key
/// in hex instead (a prefix the escaped form never produces; stable, but
/// no longer injective, so two such addresses that collide share a base
/// and take suffixes).
pub(super) fn participant_ids(attendees: &[EventParticipant]) -> Vec<String> {
    let bases: Vec<String> = attendees
        .iter()
        .map(|a| {
            if a.owner {
                return "org".into();
            }
            let key = a.address.key();
            let (prefix, key) = key
                .strip_prefix("mailto:")
                .map_or(("atu-", key.as_str()), |mailbox| ("att-", mailbox));
            let mut id = String::from(prefix);
            for b in key.bytes() {
                if b.is_ascii_alphanumeric() {
                    id.push(char::from(b));
                } else {
                    id.push_str(&format!("_{b:02X}"));
                }
            }
            // Leave room for a duplicate suffix within the 255 cap.
            if id.len() > 240 {
                let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                    (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
                });
                let hash_prefix = if prefix == "att-" { "atx-" } else { "aux-" };
                id = format!("{hash_prefix}{hash:016x}");
            }
            id
        })
        .collect();
    let mut seen: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    bases
        .iter()
        .map(|base| {
            if bases.iter().filter(|b| *b == base).count() > 1 {
                let n = seen.entry(base).or_insert(0);
                *n += 1;
                format!("{base}-{n}")
            } else {
                base.clone()
            }
        })
        .collect()
}

/// JSCalendar `start` (the LocalDateTime the event was written at: the
/// zone's reading of the stored instant, or the written wall clock when
/// that fell in a gap; a date for all-day) and `duration`. The duration
/// is the one the event stores when it was written as one; an end
/// written as an instant reads back as that exact span (`PT26H` across a
/// day, never a nominal `P1D` the stored occurrences do not follow), and
/// an all-day one as its day count.
pub(super) fn format_jscalendar_times(e: &Event) -> (String, String) {
    if e.is_all_day {
        let days = (e.end.duration_since(e.start).as_secs() / 86400).max(1);
        let duration = e.duration.unwrap_or(Nominal {
            days,
            exact: jiff::SignedDuration::ZERO,
        });
        return (
            e.start.strftime("%Y-%m-%d").to_string(),
            duration.to_string(),
        );
    }
    let duration = e
        .duration
        .unwrap_or_else(|| Nominal::exact(e.end.duration_since(e.start)));
    (e.anchor_civil().to_string(), duration.to_string())
}

/// What a JSCalendar `start` + `duration` write names.
pub(super) struct WrittenTimes {
    pub(super) start: Timestamp,
    pub(super) end: Timestamp,
    /// The written wall clock when it resolved elsewhere (a gap); see
    /// `Event::written_start`.
    pub(super) written: Option<civil::DateTime>,
    pub(super) duration: Nominal,
}

/// The instants a JSCalendar `start` + `duration` name. A timed `start`
/// is a LocalDateTime read in the event's `timeZone` (`None` = UTC); a
/// gap reading resolves to the later side (the written clock kept) and a
/// fold reading to the earlier occurrence, as on every other wire write.
/// Nominal days are added to the WRITTEN clock (RFC 8984 1.4.6), so an
/// Oslo 02:30 on the spring-forward day plus `P1D` ends at 02:30 the next
/// day, not 03:30.
pub(super) fn parse_jscalendar_times(
    start: &str,
    duration: &str,
    is_all_day: bool,
    tz: Option<&jiff::tz::TimeZone>,
) -> Option<WrittenTimes> {
    let duration = Nominal::parse(duration)?;
    if is_all_day {
        // RFC 8984 `start` is a LocalDateTime even under
        // `showWithoutTime` (the client sends midnight that way); the bare
        // date the read projection emits is accepted too. A time other
        // than midnight is not an all-day start.
        let date = match civil::Date::strptime("%Y-%m-%d", start) {
            Ok(d) => d,
            Err(_) => {
                let dt = crate::timeutil::parse_local_date_time(start).ok()?;
                (dt.time() == civil::Time::midnight()).then_some(dt.date())?
            }
        };
        // An all-day end is an exclusive date label like its start; a
        // part-day duration would store an instant every other projection
        // reads as a date.
        if !duration.is_whole_days() {
            return None;
        }
        let at = crate::timeutil::utc_midnight(date)?;
        let civil = date.to_datetime(civil::Time::midnight());
        return Some(WrittenTimes {
            start: at,
            end: duration.end_from(at, civil, None)?,
            written: None,
            duration,
        });
    }
    // RFC 8984 `start` is a LocalDateTime only; the RFC 3339 fallback the
    // mock used to take is refused, as a real server refuses it. The
    // fraction is kept.
    let local = crate::timeutil::parse_local_date_time(start).ok()?;
    let (at, written) = crate::timeutil::written_instant(local, tz)?;
    Some(WrittenTimes {
        start: at,
        end: duration.end_from(at, local, tz)?,
        written,
        duration,
    })
}

/// A `CalendarEvent/set` `timeZone` value: the stored zone name (`None`
/// for UTC) and its rules. `null` is a floating time in JSCalendar, but
/// a JMAP write never makes one: it reads as UTC, the zone the read
/// projection then reports (the client's JMAP writer anchors a floating
/// time to UTC itself and never sends `null`). Only CalDAV writes a
/// floating event, served here with `timeZone: null`; an echo of that
/// `null` alongside a timing change therefore lands on UTC
/// (`recurrence::floating`). Anything but a known IANA id string is
/// `invalidProperties`.
pub(super) type WrittenZone = (Option<String>, Option<jiff::tz::TimeZone>);

pub(super) fn parse_written_zone(v: &Value) -> Result<WrittenZone, Value> {
    match v {
        Value::Null => Ok((None, None)),
        Value::String(z) => {
            let tz = crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana).ok_or_else(
                || invalid_property("timeZone", "timeZone must be a known IANA time zone id"),
            )?;
            Ok(match crate::timeutil::stored_zone_name(&tz) {
                Some(_) => (Some(z.clone()), Some(tz)),
                None => (None, None),
            })
        }
        _ => Err(invalid_property(
            "timeZone",
            "timeZone must be a string or null",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-local stand-in for the old `Utc.with_ymd_and_hms`.
    fn utc_ymd_hms(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Option<Timestamp> {
        crate::timeutil::ymd_hms(y, mo, d, h, mi, s)
    }

    /// A bare event holding these times (and a written duration, if any).
    fn timed(
        start: Timestamp,
        end: Timestamp,
        is_all_day: bool,
        tz: Option<&jiff::tz::TimeZone>,
        duration: Option<Nominal>,
    ) -> Event {
        Event {
            id: "e".into(),
            account_id: "a".into(),
            calendar_id: "c".into(),
            status: None,
            availability: None,
            privacy: None,
            subject: String::new(),
            body_preview: None,
            body_text: None,
            start,
            end,
            location: None,
            participants: vec![],
            is_all_day,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            recurrence_rdates: vec![],
            time_zone: tz.and_then(|t| t.iana_name()).map(str::to_string),
            duration,
            start_spelling: Default::default(),
            end_spelling: Default::default(),
            written_start: None,
            reminders: vec![],
            raw_ical: None,
            overrides: Default::default(),
        }
    }

    /// The read projection of an event whose end was written as an
    /// instant.
    fn format_times(
        start: Timestamp,
        end: Timestamp,
        is_all_day: bool,
        tz: Option<&jiff::tz::TimeZone>,
    ) -> (String, String) {
        format_jscalendar_times(&timed(start, end, is_all_day, tz, None))
    }

    /// The two instants a write names.
    fn times(
        start: &str,
        duration: &str,
        is_all_day: bool,
        tz: Option<&jiff::tz::TimeZone>,
    ) -> Option<(Timestamp, Timestamp)> {
        parse_jscalendar_times(start, duration, is_all_day, tz).map(|w| (w.start, w.end))
    }

    /// An elapsed duration as written in UTC, where days are 24 hours.
    fn format_duration_iso8601(d: jiff::SignedDuration) -> String {
        let t0 = utc_ymd_hms(2026, 1, 1, 0, 0, 0).unwrap();
        Nominal::between(t0, t0.checked_add(d).unwrap(), None).to_string()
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
            let w = parse_jscalendar_times(start, duration, false, None).unwrap();
            // A written duration reads back as written.
            assert_eq!(
                format_jscalendar_times(&timed(w.start, w.end, false, None, Some(w.duration))),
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
        let (s, d) = format_times(start, end, false, None);
        assert_eq!(s, "2026-01-15T09:00:00");
        assert_eq!(d, "PT15M");
        let (s2, e2) = times(&s, &d, false, None).unwrap();
        assert_eq!(s2, start);
        assert_eq!(e2, end);
    }

    /// A zoned `start` is the zone's wall clock: Oslo 09:00 is 08:00Z in
    /// winter and 07:00Z in summer, and the read renders it back as 09:00.
    #[test]
    fn jscalendar_times_round_trip_in_a_zone() {
        let oslo = crate::timeutil::resolve_zone("Europe/Oslo", crate::timeutil::ZoneIds::Iana);
        let oslo = oslo.as_ref();
        for (local, utc_hour) in [("2026-01-15T09:00:00", 8), ("2026-06-15T09:00:00", 7)] {
            let (s, e) = times(local, "PT1H", false, oslo).unwrap();
            assert_eq!(crate::timeutil::civil_utc(s).hour(), utc_hour, "{local}");
            assert_eq!(
                format_times(s, e, false, oslo),
                (local.into(), "PT1H".into())
            );
        }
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
                parse_jscalendar_times(bad, "PT1H", false, None).is_none(),
                "{bad}"
            );
        }
        let (s, _) = times("2026-01-15T09:00:00.5", "PT1H", false, None).unwrap();
        let want = utc_ymd_hms(2026, 1, 15, 9, 0, 0)
            .unwrap()
            .checked_add(jiff::SignedDuration::from_millis(500))
            .unwrap();
        assert_eq!(s, want);
    }

    #[test]
    fn recurrence_until_refuses_what_it_used_to_drop() {
        let ok = json!([{ "frequency": "daily", "until": "2026-02-01T00:00:00" }]);
        // Kept as the local reading it is (floating), and as a DATE for
        // an all-day series.
        assert!(
            parse_jscalendar_recurrence_rules(&ok, false)
                .unwrap()
                .unwrap()
                .ends_with("UNTIL=20260201T000000")
        );
        assert!(
            parse_jscalendar_recurrence_rules(&ok, true)
                .unwrap()
                .unwrap()
                .ends_with("UNTIL=20260201")
        );
        for bad in [
            json!("2026-02-01T00:00:00Z"),
            json!("2026-02-01T00:00:00.5"),
            json!("2026-02-01"),
            json!(null),
        ] {
            let v = json!([{ "frequency": "daily", "until": bad }]);
            assert!(
                parse_jscalendar_recurrence_rules(&v, false).is_err(),
                "{bad}"
            );
        }
        let both = json!([{ "frequency": "daily", "count": 3, "until": "2026-02-01T00:00:00" }]);
        assert!(parse_jscalendar_recurrence_rules(&both, false).is_err());
    }

    #[test]
    fn duration_is_nominal_days_in_the_zone() {
        let oslo = jiff::tz::TimeZone::get("Europe/Oslo").unwrap();
        // Noon the day before spring-forward (2026-03-29) to noon after:
        // 23 elapsed hours, one nominal day.
        let start = utc_ymd_hms(2026, 3, 28, 11, 0, 0).unwrap();
        let end = utc_ymd_hms(2026, 3, 29, 10, 0, 0).unwrap();
        let w = parse_jscalendar_times("2026-03-28T12:00:00", "P1D", false, Some(&oslo)).unwrap();
        assert_eq!((w.start, w.end), (start, end));
        // Kept as written, it reads back as P1D; the same two instants
        // written as an end read back as their exact span.
        let written = timed(start, end, false, Some(&oslo), Some(w.duration));
        assert_eq!(format_jscalendar_times(&written).1, "P1D");
        assert_eq!(format_times(start, end, false, Some(&oslo)).1, "PT23H");
        // PT24H is exact: 13:00 local.
        let (_, e) = times("2026-03-28T12:00:00", "PT24H", false, Some(&oslo)).unwrap();
        assert_eq!(e, utc_ymd_hms(2026, 3, 29, 11, 0, 0).unwrap());
        // Written at 02:30 on the gap day: stored at the resolved 03:30
        // (01:30Z) with the written clock kept, and P1D counts from 02:30,
        // ending 02:30 the next day (00:30Z), not 03:30.
        let w = parse_jscalendar_times("2026-03-29T02:30:00", "P1D", false, Some(&oslo)).unwrap();
        assert_eq!(w.start, utc_ymd_hms(2026, 3, 29, 1, 30, 0).unwrap());
        assert_eq!(w.end, utc_ymd_hms(2026, 3, 30, 0, 30, 0).unwrap());
        assert_eq!(
            w.written,
            Some(jiff::civil::date(2026, 3, 29).at(2, 30, 0, 0))
        );
        // A fall-back day keeps its 25 hours, plus the hour to 01:00.
        let start = utc_ymd_hms(2026, 10, 24, 22, 0, 0).unwrap();
        let end = utc_ymd_hms(2026, 10, 26, 0, 0, 0).unwrap();
        assert_eq!(format_times(start, end, false, Some(&oslo)).1, "PT26H");
    }

    #[test]
    fn serialize_event_emits_alerts_and_timezone() {
        let event = Event {
            id: "ev1".into(),
            account_id: "acct".into(),
            calendar_id: "cal".into(),
            status: None,
            availability: None,
            privacy: None,
            subject: "Sync".into(),
            body_preview: None,
            body_text: None,
            // 09:00 Oslo summer time, stored as the instant.
            start: utc_ymd_hms(2026, 6, 2, 7, 0, 0).unwrap(),
            end: utc_ymd_hms(2026, 6, 2, 7, 30, 0).unwrap(),
            location: None,
            participants: vec![],
            is_all_day: false,
            recurrence_rule: None,
            recurrence_exdates: vec![],
            recurrence_rdates: vec![],
            time_zone: Some("Europe/Oslo".into()),
            duration: None,
            start_spelling: Default::default(),
            end_spelling: Default::default(),
            written_start: None,
            reminders: vec![
                crate::fixture::Reminder {
                    trigger: "-PT15M".into(),
                    absolute: false,
                    related_end: false,
                    action: Some("DISPLAY".into()),
                    email: None,
                    ical: None,
                },
                crate::fixture::Reminder {
                    trigger: "20260602T083000Z".into(),
                    absolute: true,
                    related_end: false,
                    action: None,
                    email: None,
                    ical: None,
                },
            ],
            raw_ical: None,
            overrides: Default::default(),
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
        let (s, d) = format_times(start, end, true, None);
        assert_eq!(s, "2026-01-15");
        assert_eq!(d, "P1D");
        let (s2, e2) = times(&s, &d, true, None).unwrap();
        assert_eq!(s2, start);
        assert_eq!(e2, end);
    }
}
