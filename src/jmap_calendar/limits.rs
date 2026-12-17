//! The JMAP calendar limits advertised by the session and checked on writes.

use std::borrow::Cow;
use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::civil::DateTime;
use serde_json::{Value, json};

use crate::fixture::{Event, Fixture, Reminder};
use crate::jmap::invalid_property;
use crate::recurrence::{ParsedRule, Series, Stamp, Until, floating};
use crate::timeutil::{civil_utc, local_to_instant, parse_utc_date};

const MIN_DATE: Timestamp = Timestamp::constant(0, 0); // 1970-01-01T00:00:00Z
const MAX_DATE: Timestamp = Timestamp::constant(4_102_444_799, 0); // 2099-12-31T23:59:59Z
const MAX_PARTICIPANTS: usize = 256;

pub(crate) fn account_capabilities() -> Value {
    json!({
        // Event stores one calendar_id, enforced by SetScope on writes.
        "maxCalendarsPerEvent": crate::jmap_scope::SINGLE_MEMBERSHIP_LIMIT,
        "minDateTime": MIN_DATE.to_string(),
        "maxDateTime": MAX_DATE.to_string(),
        "maxExpandedQueryDuration": "PT0S",
        "maxParticipantsPerEvent": MAX_PARTICIPANTS,
        "mayCreateCalendar": false,
    })
}

/// Check the final event after recurrence edits have settled. Fixture and
/// other protocol writes can stage values beyond the JMAP limits. A JMAP
/// patch may keep those dates at the same property, or keep or reduce
/// an already oversized participant set.
pub(super) fn validate_write(
    fixture: &Fixture,
    event: &Event,
    previous: Option<&Event>,
) -> Result<(), Value> {
    let previous = previous.map(|old| {
        if floating::has_floating(old) && !floating::has_floating(event) {
            floating::projected(old, &floating::calendar_zone(fixture, old))
        } else {
            Cow::Borrowed(old)
        }
    });
    let previous = previous.as_deref();
    let dates = out_of_range_dates(event);
    if !dates.is_empty() {
        let prior_dates = previous.map(out_of_range_dates).unwrap_or_default();
        if let Some((field, _)) = dates.difference(&prior_dates).next() {
            return Err(invalid_property(
                field.property(),
                &format!("date must be between {MIN_DATE} and {MAX_DATE}, inclusive"),
            ));
        }
    }

    let prior_count = previous.map_or(0, |old| participant_count(old, None));
    if participant_count(event, None) > MAX_PARTICIPANTS.max(prior_count) {
        return Err(too_many_participants("participants"));
    }
    for (stamp, edit) in &event.overrides {
        let prior_count = previous.map_or(0, |old| participant_count(old, Some(stamp)));
        if edit.attendees.is_some()
            && participant_count(event, Some(stamp)) > MAX_PARTICIPANTS.max(prior_count)
        {
            return Err(too_many_participants("recurrenceOverrides"));
        }
    }
    // Removing an override can expose an oversized inherited set to a
    // still-live occurrence, even if the master count did not increase.
    if participant_count(event, None) > MAX_PARTICIPANTS
        && let Some(old) = previous
    {
        let series = Series::of(event);
        for (stamp, edit) in &old.overrides {
            if edit.attendees.is_some()
                && !event
                    .overrides
                    .get(stamp)
                    .is_some_and(|edit| edit.attendees.is_some())
                && participant_count(event, None) > participant_count(old, Some(stamp))
                && series
                    .occurrence_at(stamp)
                    .is_some_and(|slot| !slot.excluded)
            {
                return Err(too_many_participants("recurrenceOverrides"));
            }
        }
    }
    Ok(())
}

fn participant_count(event: &Event, slot: Option<&Stamp>) -> usize {
    let attendees = slot
        .and_then(|stamp| event.overrides.get(stamp))
        .and_then(|edit| edit.attendees.as_ref())
        .unwrap_or(&event.attendees);
    usize::from(event.organizer.is_some()) + attendees.len()
}

fn too_many_participants(property: &str) -> Value {
    invalid_property(
        property,
        &format!("an event may have at most {MAX_PARTICIPANTS} participants"),
    )
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DateField {
    Start,
    Until,
    RecurrenceKey,
    OverrideStart(Stamp),
    Alert(Option<Stamp>),
}

impl DateField {
    fn property(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Until => "recurrenceRules",
            Self::RecurrenceKey | Self::OverrideStart(_) | Self::Alert(Some(_)) => {
                "recurrenceOverrides"
            }
            Self::Alert(None) => "alerts",
        }
    }
}

fn out_of_range_dates(event: &Event) -> BTreeSet<(DateField, DateTime)> {
    let mut outside = BTreeSet::new();
    let range = civil_utc(MIN_DATE)..=civil_utc(MAX_DATE);
    let mut check = |field, at| {
        if !range.contains(&at) {
            outside.insert((field, at));
        }
    };
    // JSCalendar stores a start and a duration. An exclusive end or a
    // generated slot can fall beyond the range of stored date properties.
    // All-day dates and floating times use their labels read in UTC.
    check(DateField::Start, civil_utc(event.start));
    if let Some(until) = event
        .recurrence_rule
        .as_deref()
        .and_then(|rule| ParsedRule::parse(rule).until)
    {
        let at = match until {
            Until::Utc(at) => civil_utc(at),
            Until::Date(date) => date.at(0, 0, 0, 0),
            // An unrepresentable conversion is already far outside
            // these bounds. Keep the written label to judge edits to it.
            Until::Floating(local) => event
                .zone()
                .and_then(|zone| local_to_instant(local, &zone))
                .map_or(local, civil_utc),
        };
        check(DateField::Until, at);
    }
    for at in event
        .recurrence_rdates
        .iter()
        .chain(&event.recurrence_exdates)
    {
        check(DateField::RecurrenceKey, civil_utc(*at));
    }
    for when in absolute_alert_times(&event.reminders) {
        check(DateField::Alert(None), civil_utc(when));
    }
    for (&stamp, edit) in &event.overrides {
        let slot = match stamp {
            Stamp::Utc(at) => civil_utc(at),
            Stamp::Date(date) => date.at(0, 0, 0, 0),
            Stamp::Floating(local) => local,
        };
        check(DateField::RecurrenceKey, slot);
        if let Some(at) = edit.start {
            check(DateField::OverrideStart(stamp), civil_utc(at));
        }
        if let Some(reminders) = &edit.reminders {
            for when in absolute_alert_times(reminders) {
                check(DateField::Alert(Some(stamp)), civil_utc(when));
            }
        }
    }
    outside
}

fn absolute_alert_times(reminders: &[Reminder]) -> impl Iterator<Item = Timestamp> {
    reminders.iter().filter_map(|reminder| {
        if reminder.absolute {
            // The JMAP alert writer validates this grammar. A staged
            // trigger outside it has no comparable JSCalendar instant.
            parse_utc_date(&super::jscalendar::ical_utc_to_rfc3339(&reminder.trigger)).ok()
        } else {
            None
        }
    })
}
