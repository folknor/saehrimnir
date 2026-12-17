//! Authored, read-only EWS items in the org-wide public-folder tree.

use std::collections::HashMap;

use jiff::{Timestamp, civil::Date};
use serde::Deserialize;

use super::{PublicFolder, PublicItem, reserved_ews_handle};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublicPim {
    pub id: String,
    pub class: String,
    pub data: PublicPimData,
}

impl PublicPim {
    pub fn is_instance(&self) -> bool {
        matches!(&self.data, PublicPimData::Event(event) if event.fields.kind.is_instance())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PublicPimData {
    Event(Box<PublicEvent>),
    Contact(Box<PublicContact>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublicEvent {
    pub fields: EventFields,
    pub start: Timestamp,
    pub end: Timestamp,
    pub original_start: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EventKind {
    #[default]
    Single,
    RecurringMaster,
    Occurrence,
    Exception,
}

impl EventKind {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Single => "Single",
            Self::RecurringMaster => "RecurringMaster",
            Self::Occurrence => "Occurrence",
            Self::Exception => "Exception",
        }
    }

    pub fn is_instance(self) -> bool {
        matches!(self, Self::Occurrence | Self::Exception)
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawPublicEvent {
    pub id: String,
    pub folder_id: String,
    pub start: String,
    pub end: String,
    pub original_start: Option<String>,
    #[serde(flatten)]
    pub fields: EventFields,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct EventFields {
    #[serde(default)]
    pub kind: EventKind,
    pub master_id: Option<String>,
    pub uid: Option<String>,
    pub subject: Option<String>,
    pub body_text: Option<String>,
    pub preview: Option<String>,
    pub location: Option<String>,
    pub time_zone: Option<String>,
    #[serde(default)]
    pub is_all_day: bool,
    #[serde(default)]
    pub cancelled: bool,
    pub sensitivity: Option<String>,
    pub free_busy: Option<String>,
    pub self_response: Option<String>,
    pub organizer: Option<Mailbox>,
    #[serde(default)]
    pub attendees: Vec<Mailbox>,
    pub recurrence: Option<Recurrence>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Mailbox {
    pub address: String,
    pub name: Option<String>,
    pub routing_type: Option<String>,
    pub role: Option<String>,
    pub response: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Recurrence {
    pub pattern: String,
    pub interval: Option<u32>,
    pub days_of_week: Option<String>,
    pub first_day_of_week: Option<String>,
    pub day_of_month: Option<u32>,
    pub month: Option<String>,
    pub day_of_week_index: Option<String>,
    pub count: Option<u32>,
    pub until: Option<String>,
}

impl Recurrence {
    fn validate(&self) -> Result<(), String> {
        let shape = match self.pattern.as_str() {
            "daily" => (true, false, false, false, false),
            "weekly" => (true, true, false, false, false),
            "absolute_monthly" => (true, false, true, false, false),
            "relative_monthly" => (true, true, false, false, true),
            "absolute_yearly" => (false, false, true, true, false),
            "relative_yearly" => (false, true, false, true, true),
            _ => return Err("unknown recurrence pattern".into()),
        };
        let weekday = |s: &str| {
            matches!(
                s,
                "Sunday" | "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday"
            )
        };
        if shape
            != (
                self.interval.is_some(),
                self.days_of_week.is_some(),
                self.day_of_month.is_some(),
                self.month.is_some(),
                self.day_of_week_index.is_some(),
            )
            || self.interval == Some(0)
            || self.day_of_month.is_some_and(|n| !(1..=31).contains(&n))
            || self.days_of_week.as_deref().is_some_and(|s| {
                if self.pattern == "weekly" {
                    s.trim().is_empty() || !s.split_whitespace().all(weekday)
                } else {
                    !weekday(s) && !matches!(s, "Day" | "Weekday" | "WeekendDay")
                }
            })
            || self
                .first_day_of_week
                .as_deref()
                .is_some_and(|d| self.pattern != "weekly" || !weekday(d))
            || self.month.as_deref().is_some_and(|m| {
                !matches!(
                    m,
                    "January"
                        | "February"
                        | "March"
                        | "April"
                        | "May"
                        | "June"
                        | "July"
                        | "August"
                        | "September"
                        | "October"
                        | "November"
                        | "December"
                )
            })
            || self
                .day_of_week_index
                .as_deref()
                .is_some_and(|i| !matches!(i, "First" | "Second" | "Third" | "Fourth" | "Last"))
        {
            return Err("invalid fields for recurrence pattern".into());
        }
        if self.count == Some(0) || (self.count.is_some() && self.until.is_some()) {
            return Err("recurrence needs a positive count or an end date, or neither".into());
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawPublicContact {
    pub id: String,
    pub folder_id: String,
    #[serde(flatten)]
    pub contact: PublicContact,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct PublicContact {
    #[serde(default)]
    pub distribution_list: bool,
    pub display_name: Option<String>,
    pub given_name: Option<String>,
    pub surname: Option<String>,
    pub company_name: Option<String>,
    pub job_title: Option<String>,
    pub notes: Option<String>,
    #[serde(default)]
    pub emails: Vec<ContactEntry>,
    #[serde(default)]
    pub phones: Vec<ContactEntry>,
    #[serde(default)]
    pub addresses: Vec<ContactAddress>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct ContactEntry {
    pub key: String,
    pub value: String,
    pub routing_type: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct ContactAddress {
    pub key: String,
    pub street: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub postal_code: Option<String>,
    pub country: Option<String>,
}

pub(crate) fn is_folder_class(class: &str, base: &str) -> bool {
    class
        .strip_prefix(base)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('.'))
}

fn resolve_folder<'a>(
    folders: &'a mut [PublicFolder],
    mail: &[PublicItem],
    taken: &mut HashMap<String, ()>,
    id: &str,
    folder_id: &str,
    base: &str,
) -> Result<&'a mut PublicFolder, String> {
    reserved_ews_handle("public item", id)?;
    if id.is_empty() || taken.insert(id.to_string(), ()).is_some() {
        return Err(format!("empty or duplicate public item id {id:?}"));
    }
    let folder = folders
        .iter_mut()
        .find(|f| f.id == folder_id && is_folder_class(&f.folder_class, base))
        .ok_or_else(|| format!("public item {id:?} needs a public {base} folder"))?;
    if mail.iter().any(|item| item.folder_id == folder_id) {
        return Err(format!(
            "public folder {folder_id:?} mixes typed rows with legacy public_item rows"
        ));
    }
    Ok(folder)
}

pub(super) fn normalize(
    events: Vec<RawPublicEvent>,
    contacts: Vec<RawPublicContact>,
    folders: &mut [PublicFolder],
    mail: &[PublicItem],
    taken: &mut HashMap<String, ()>,
) -> Result<(), String> {
    for raw in events {
        let folder = resolve_folder(
            folders,
            mail,
            taken,
            &raw.id,
            &raw.folder_id,
            "IPF.Appointment",
        )?;
        let event = normalize_event(
            &raw.start,
            &raw.end,
            raw.original_start.as_deref(),
            raw.fields,
        )
        .map_err(|e| format!("public_event {:?}: {e}", raw.id))?;
        folder.pim_items.push(PublicPim {
            id: raw.id,
            class: format!("IPM.{}", &folder.folder_class[4..]),
            data: PublicPimData::Event(Box::new(event)),
        });
    }
    for folder in &*folders {
        let masters: std::collections::HashSet<_> = folder
            .pim_items
            .iter()
            .filter_map(|item| match &item.data {
                PublicPimData::Event(e) if e.fields.kind == EventKind::RecurringMaster => {
                    Some(item.id.as_str())
                }
                _ => None,
            })
            .collect();
        for item in &folder.pim_items {
            if let PublicPimData::Event(event) = &item.data
                && let Some(master) = &event.fields.master_id
                && !masters.contains(master.as_str())
            {
                return Err(format!(
                    "public_event {:?}: master_id must name a recurring master in the same folder",
                    item.id
                ));
            }
        }
    }
    for raw in contacts {
        let folder = resolve_folder(folders, mail, taken, &raw.id, &raw.folder_id, "IPF.Contact")?;
        let class = if raw.contact.distribution_list {
            "IPM.DistList".into()
        } else {
            format!("IPM.{}", &folder.folder_class[4..])
        };
        let mut keys = std::collections::HashSet::new();
        for entry in &raw.contact.emails {
            if !matches!(
                entry.key.as_str(),
                "EmailAddress1" | "EmailAddress2" | "EmailAddress3"
            ) || !keys.insert(&entry.key)
            {
                return Err(format!(
                    "public_contact {:?}: invalid or duplicate email key {:?}",
                    raw.id, entry.key
                ));
            }
        }
        for (property, keys) in [
            (
                "phones",
                raw.contact
                    .phones
                    .iter()
                    .map(|entry| entry.key.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                "addresses",
                raw.contact
                    .addresses
                    .iter()
                    .map(|entry| entry.key.as_str())
                    .collect(),
            ),
        ] {
            let mut seen = std::collections::HashSet::new();
            if keys
                .into_iter()
                .any(|key| key.is_empty() || !seen.insert(key))
            {
                return Err(format!(
                    "public_contact {:?}: invalid or duplicate {property} key",
                    raw.id
                ));
            }
        }
        folder.pim_items.push(PublicPim {
            id: raw.id,
            class,
            data: PublicPimData::Contact(Box::new(raw.contact)),
        });
    }
    Ok(())
}

fn normalize_event(
    start: &str,
    end: &str,
    original_start: Option<&str>,
    mut fields: EventFields,
) -> Result<PublicEvent, String> {
    let zone = crate::timeutil::resolve_zone(
        fields.time_zone.as_deref().unwrap_or("UTC"),
        crate::timeutil::ZoneIds::IanaAndWindows,
    )
    .ok_or("unknown time_zone")?;
    let endpoint = |value: &str| {
        if fields.is_all_day {
            let date = value
                .parse::<Date>()
                .map_err(|e| format!("expected all-day date: {e}"))?;
            crate::timeutil::local_to_instant(date.at(0, 0, 0, 0), &zone)
                .ok_or_else(|| format!("cannot resolve all-day date {date}"))
        } else {
            super::parse_ts(value)
        }
    };
    let start = endpoint(start)?;
    let end = endpoint(end)?;
    if end < start || (fields.is_all_day && end == start) {
        return Err("invalid event interval".into());
    }
    let original_start = original_start.map(super::parse_ts).transpose()?;
    if fields.kind.is_instance() {
        if fields.master_id.is_none() || original_start.is_none() {
            return Err("an instance requires master_id and original_start".into());
        }
    } else if fields.master_id.is_some() || original_start.is_some() {
        return Err("master_id and original_start belong to instances".into());
    }
    if fields.attendees.iter().any(|a| {
        !matches!(
            a.role.as_deref(),
            None | Some("required" | "optional" | "resource")
        )
    }) {
        return Err("attendee role must be required, optional or resource".into());
    }
    if let Some(rule) = &mut fields.recurrence {
        if fields.kind != EventKind::RecurringMaster {
            return Err("recurrence belongs to a recurring master".into());
        }
        rule.validate()?;
        if let Some(until) = &mut rule.until {
            let date = until
                .parse::<Date>()
                .map_err(|e| format!("recurrence until: {e}"))?;
            if date < zone.to_datetime(start).date() {
                return Err("recurrence until precedes the master start".into());
            }
            *until = date.to_string();
        }
    }
    Ok(PublicEvent {
        fields,
        start,
        end,
        original_start,
    })
}
