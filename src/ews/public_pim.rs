//! Exchange public calendar and contact read shapes.

use std::{collections::BTreeSet, fmt::Write};

use axum::response::Response;
use jiff::Timestamp;

use crate::caldav::xml::{Element, parse_tree};
use crate::fixture::{
    Fixture, PublicFolder,
    public_pim::{
        EventKind, Mailbox, PublicContact, PublicEvent, PublicPim, PublicPimData, Recurrence,
    },
};

use super::{response_message_error, soap, xml};

const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const MESSAGES: &str = "http://schemas.microsoft.com/exchange/services/2006/messages";
const TYPES: &str = "http://schemas.microsoft.com/exchange/services/2006/types";

fn operation(body: &str, name: &str) -> Result<Element, String> {
    let root = parse_tree(body)?;
    if !root.is(SOAP, "Envelope") {
        return Err("expected a SOAP envelope".into());
    }
    root.sole_child(SOAP, "Body")?.ok_or("missing SOAP Body")?;
    let body = root
        .children
        .into_iter()
        .find(|node| node.is(SOAP, "Body"))
        .ok_or("missing SOAP Body")?;
    if matches!(body.children.as_slice(), [op] if op.is(MESSAGES, name)) {
        return body
            .children
            .into_iter()
            .next()
            .ok_or_else(|| format!("missing {name}"));
    }
    Err(format!("expected {name} in SOAP Body"))
}

struct Shape {
    all: bool,
    fields: BTreeSet<String>,
}

impl Shape {
    fn read(op: &Element) -> Result<Self, String> {
        let shape = op.sole_child(MESSAGES, "ItemShape")?;
        let Some(shape) = shape else {
            return Ok(Self {
                all: true,
                fields: BTreeSet::new(),
            });
        };
        let base = shape
            .sole_child(TYPES, "BaseShape")?
            .map(Element::pcdata)
            .transpose()?;
        let fields = shape
            .sole_child(TYPES, "AdditionalProperties")?
            .into_iter()
            .flat_map(|p| p.children_named(TYPES, "FieldURI"))
            .filter_map(|field| field.attr("FieldURI").map(str::to_string))
            .collect();
        Ok(Self {
            all: base.map(str::trim) != Some("IdOnly"),
            fields,
        })
    }

    fn wants(&self, name: &str) -> bool {
        self.all || self.fields.contains(name)
    }
}

pub(super) enum ItemSelector {
    Item(String),
    Master(String),
    Invalid,
}

pub(super) struct GetRequest {
    shape: Shape,
    pub ids: Vec<ItemSelector>,
}

impl GetRequest {
    pub fn read(body: &str) -> Result<Self, String> {
        let op = operation(body, "GetItem")?;
        let ids = op
            .sole_child(MESSAGES, "ItemIds")?
            .ok_or("missing ItemIds")?;
        let ids = ids
            .children
            .iter()
            .map(|node| {
                if node.is(TYPES, "ItemId")
                    && let Some(id) = node.attr("Id").filter(|id| !id.is_empty())
                {
                    ItemSelector::Item(id.to_string())
                } else if node.is(TYPES, "RecurringMasterItemId")
                    && let Some(id) = node.attr("OccurrenceId").filter(|id| !id.is_empty())
                {
                    ItemSelector::Master(id.to_string())
                } else {
                    ItemSelector::Invalid
                }
            })
            .collect();
        Ok(Self {
            shape: Shape::read(&op)?,
            ids,
        })
    }

    pub fn item(&self, fixture: &Fixture, selector: &ItemSelector) -> Option<String> {
        let (folder, item) = match selector {
            ItemSelector::Item(id) => fixture.public_pim_item(id)?,
            ItemSelector::Master(id) => {
                let (folder, occurrence) = fixture.public_pim_item(id)?;
                let PublicPimData::Event(event) = &occurrence.data else {
                    return None;
                };
                let id = event.fields.master_id.as_deref()?;
                (folder, folder.pim_items.iter().find(|item| item.id == id)?)
            }
            ItemSelector::Invalid => return None,
        };
        if !folder.effective_rights.read {
            return Some(get_error("ErrorAccessDenied", "Read right not held"));
        }
        let row = project(item, &self.shape, true);
        Some(format!(
            "<m:GetItemResponseMessage ResponseClass=\"Success\"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{row}</m:Items></m:GetItemResponseMessage>"
        ))
    }
}

pub(super) fn get_error(code: &str, why: &str) -> String {
    format!(
        "<m:GetItemResponseMessage ResponseClass=\"Error\"><m:MessageText>{}</m:MessageText><m:ResponseCode>{code}</m:ResponseCode></m:GetItemResponseMessage>",
        xml::escape(why)
    )
}

enum View {
    Stored,
    Indexed {
        offset: usize,
        cap: usize,
    },
    Range {
        start: Timestamp,
        end: Timestamp,
        cap: usize,
    },
}

impl View {
    fn read(op: &Element) -> Result<Self, String> {
        let indexed = op.sole_child(MESSAGES, "IndexedPageItemView")?;
        let range = op.sole_child(MESSAGES, "CalendarView")?;
        let number = |view: &Element, name: &str| {
            view.attr(name)
                .and_then(|n| n.parse::<u32>().ok())
                .map(|n| n as usize)
                .ok_or_else(|| format!("invalid or missing {name}"))
        };
        let capacity = |view: &Element| {
            let cap = number(view, "MaxEntriesReturned")?;
            if cap == 0 {
                Err("MaxEntriesReturned must be positive".to_string())
            } else {
                Ok(cap)
            }
        };
        match (indexed, range) {
            (Some(view), None) => {
                if view.attr("BasePoint") != Some("Beginning") {
                    return Err("IndexedPageItemView needs BasePoint=Beginning".into());
                }
                Ok(Self::Indexed {
                    offset: number(view, "Offset")?,
                    cap: capacity(view)?,
                })
            }
            (None, Some(view)) => {
                let bound = |attr: &str| {
                    view.attr(attr)
                        .and_then(|s| crate::timeutil::parse_wire_instant(s).ok())
                        .ok_or_else(|| format!("invalid or missing {attr}"))
                };
                let start = bound("StartDate")?;
                let end = bound("EndDate")?;
                if start >= end {
                    return Err("CalendarView needs StartDate before EndDate".into());
                }
                Ok(Self::Range {
                    start,
                    end,
                    cap: capacity(view)?,
                })
            }
            (None, None) => Ok(Self::Stored),
            _ => Err("FindItem accepts one view".into()),
        }
    }

    fn admits(&self, item: &PublicPim) -> bool {
        match (self, &item.data) {
            (Self::Range { start, end, .. }, PublicPimData::Event(e)) => {
                e.fields.kind != EventKind::RecurringMaster
                    && crate::recurrence::overlaps_caldav(
                        (e.start, e.end),
                        Some(*start),
                        Some(*end),
                    )
            }
            (Self::Range { .. }, _) => false,
            (_, PublicPimData::Event(e)) => !e.fields.kind.is_instance(),
            _ => true,
        }
    }
}

enum SearchField {
    Subject,
    Location,
    Body,
    DisplayName,
    GivenName,
    Surname,
    Email(String),
}

impl SearchField {
    fn read(node: &Element) -> Option<Self> {
        match node.attr("FieldURI")? {
            "contacts:EmailAddress" if node.is(TYPES, "IndexedFieldURI") => {
                let key = node.attr("FieldIndex")?;
                matches!(key, "EmailAddress1" | "EmailAddress2" | "EmailAddress3")
                    .then(|| Self::Email(key.to_string()))
            }
            name if node.is(TYPES, "FieldURI") => match name {
                "item:Subject" => Some(Self::Subject),
                "calendar:Location" => Some(Self::Location),
                "item:Body" => Some(Self::Body),
                "contacts:DisplayName" => Some(Self::DisplayName),
                "contacts:GivenName" => Some(Self::GivenName),
                "contacts:Surname" => Some(Self::Surname),
                _ => None,
            },
            _ => None,
        }
    }

    fn text<'a>(&self, item: &'a PublicPim) -> Option<&'a str> {
        match (&item.data, self) {
            (PublicPimData::Event(e), Self::Subject) => e.fields.subject.as_deref(),
            (PublicPimData::Event(e), Self::Location) => e.fields.location.as_deref(),
            (PublicPimData::Event(e), Self::Body) => e.fields.body_text.as_deref(),
            (PublicPimData::Contact(c), Self::Body) => c.notes.as_deref(),
            (PublicPimData::Contact(c), Self::DisplayName) => c.display_name.as_deref(),
            (PublicPimData::Contact(c), Self::GivenName) => c.given_name.as_deref(),
            (PublicPimData::Contact(c), Self::Surname) => c.surname.as_deref(),
            (PublicPimData::Contact(c), Self::Email(key)) => c
                .emails
                .iter()
                .find(|e| e.key == *key)
                .map(|e| e.value.as_str()),
            _ => None,
        }
    }
}

struct Contains {
    field: SearchField,
    value: String,
}

impl Contains {
    fn read(node: &Element) -> Result<Self, String> {
        if node.is(TYPES, "Contains")
            && node.attr("ContainmentMode") == Some("Substring")
            && node.attr("ContainmentComparison") == Some("IgnoreCase")
            && let [field, constant] = node.children.as_slice()
            && constant.is(TYPES, "Constant")
            && let Some(value) = constant.attr("Value")
            && let Some(field) = SearchField::read(field)
        {
            return Ok(Self {
                field,
                value: value.to_lowercase(),
            });
        }
        Err("unsupported public item Contains restriction".into())
    }
}

struct FindRequest {
    shape: Shape,
    view: View,
    search: Option<Vec<Contains>>,
}

impl FindRequest {
    fn read(body: &str, folder: &PublicFolder) -> Result<Self, String> {
        let op = operation(body, "FindItem")?;
        let parent = op
            .sole_child(MESSAGES, "ParentFolderIds")?
            .ok_or("missing ParentFolderIds")?;
        if !matches!(parent.children.as_slice(), [node] if node.is(TYPES, "FolderId") && node.attr("Id") == Some(folder.id.as_str()))
        {
            return Err("FindItem requires exactly one ParentFolderIds/FolderId".into());
        }
        let view = View::read(&op)?;
        if matches!(view, View::Range { .. })
            && !crate::fixture::public_pim::is_folder_class(&folder.folder_class, "IPF.Appointment")
        {
            return Err("CalendarView requires a public calendar".into());
        }
        let search = if let Some(r) = op.sole_child(MESSAGES, "Restriction")? {
            if matches!(view, View::Range { .. }) {
                return Err("CalendarView does not take a Restriction".into());
            }
            match r.children.as_slice() {
                [or] if or.is(TYPES, "Or") && !or.children.is_empty() => Some(
                    or.children
                        .iter()
                        .map(Contains::read)
                        .collect::<Result<_, _>>()?,
                ),
                [contains] => Some(vec![Contains::read(contains)?]),
                _ => return Err("unsupported public item restriction".into()),
            }
        } else {
            None
        };
        Ok(Self {
            shape: Shape::read(&op)?,
            view,
            search,
        })
    }
}

pub(super) fn find(folder: &PublicFolder, body: &str) -> Response {
    if !folder.effective_rights.read {
        return response_message_error("FindItem", "ErrorAccessDenied", "Read right not held");
    }
    let request = match FindRequest::read(body, folder) {
        Ok(request) => request,
        Err(why) => return response_message_error("FindItem", "ErrorInvalidRequest", &why),
    };
    let mut items: Vec<_> = folder
        .pim_items
        .iter()
        .filter(|item| request.view.admits(item))
        .filter(|item| {
            request.search.as_ref().is_none_or(|clauses| {
                clauses.iter().any(|clause| {
                    clause
                        .field
                        .text(item)
                        .is_some_and(|text| text.to_lowercase().contains(&clause.value))
                })
            })
        })
        .collect();
    let count = items.len();
    let (offset, cap, indexed) = match request.view {
        View::Stored => (0, count, false),
        View::Indexed { offset, cap } => (offset, cap, true),
        View::Range { cap, .. } => {
            items.sort_by_key(|item| {
                let start = match &item.data {
                    PublicPimData::Event(e) => Some(e.start),
                    PublicPimData::Contact(_) => None,
                };
                (start, item.id.as_str())
            });
            (0, cap, false)
        }
    };
    let next = offset.saturating_add(cap);
    let last = next >= count;
    let paging = if indexed && !last {
        format!(" IndexedPagingOffset=\"{next}\"")
    } else {
        String::new()
    };
    let rows: String = items
        .into_iter()
        .skip(offset)
        .take(cap)
        .map(|item| project(item, &request.shape, false))
        .collect();
    soap(&format!(
        "<m:FindItemResponse><m:ResponseMessages><m:FindItemResponseMessage ResponseClass=\"Success\"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView=\"{count}\" IncludesLastItemInRange=\"{last}\"{paging}><t:Items>{rows}</t:Items></m:RootFolder></m:FindItemResponseMessage></m:ResponseMessages></m:FindItemResponse>"
    ))
}

fn text(out: &mut String, name: &str, value: Option<&str>) {
    if let Some(value) = value {
        let _ = write!(out, "<t:{name}>{}</t:{name}>", xml::escape(value));
    }
}

fn field(out: &mut String, shape: &Shape, uri: &str, value: Option<&str>) {
    if shape.wants(uri)
        && let Some((_, name)) = uri.split_once(':')
    {
        text(out, name, value);
    }
}

fn body(out: &mut String, shape: &Shape, get: bool, value: Option<&str>) {
    if get
        && shape.wants("item:Body")
        && let Some(value) = value
    {
        let _ = write!(
            out,
            "<t:Body BodyType=\"Text\">{}</t:Body>",
            xml::escape(value)
        );
    }
}

fn project(item: &PublicPim, shape: &Shape, get: bool) -> String {
    let element = match &item.data {
        PublicPimData::Event(_) => "CalendarItem",
        PublicPimData::Contact(c) if c.distribution_list => "DistributionList",
        PublicPimData::Contact(_) => "Contact",
    };
    let mut out = format!(
        "<t:{element}><t:ItemId Id=\"{}\" ChangeKey=\"CK-{:016x}-0\"/>",
        xml::escape(&item.id),
        xml::fnv1a64(item.id.as_bytes()),
    );
    field(&mut out, shape, "item:ItemClass", Some(&item.class));
    match &item.data {
        PublicPimData::Event(event) => event_xml(&mut out, event, shape, get),
        PublicPimData::Contact(contact) => contact_xml(&mut out, contact, shape, get),
    }
    let _ = write!(out, "</t:{element}>");
    out
}

fn event_xml(out: &mut String, event: &PublicEvent, shape: &Shape, get: bool) {
    let e = &event.fields;
    field(out, shape, "item:Subject", e.subject.as_deref());
    field(out, shape, "item:Sensitivity", e.sensitivity.as_deref());
    body(out, shape, get, e.body_text.as_deref());
    field(out, shape, "item:Preview", e.preview.as_deref());
    field(out, shape, "calendar:UID", e.uid.as_deref());
    field(out, shape, "calendar:Start", Some(&event.start.to_string()));
    field(out, shape, "calendar:End", Some(&event.end.to_string()));
    if let Some(start) = event.original_start {
        field(
            out,
            shape,
            "calendar:OriginalStart",
            Some(&start.to_string()),
        );
    }
    field(
        out,
        shape,
        "calendar:IsAllDayEvent",
        Some(if e.is_all_day { "true" } else { "false" }),
    );
    field(
        out,
        shape,
        "calendar:LegacyFreeBusyStatus",
        e.free_busy.as_deref(),
    );
    field(out, shape, "calendar:Location", e.location.as_deref());
    field(
        out,
        shape,
        "calendar:IsCancelled",
        Some(if e.cancelled { "true" } else { "false" }),
    );
    field(out, shape, "calendar:CalendarItemType", Some(e.kind.wire()));
    field(
        out,
        shape,
        "calendar:MyResponseType",
        e.self_response.as_deref(),
    );
    if shape.wants("calendar:Organizer")
        && let Some(organizer) = &e.organizer
    {
        out.push_str("<t:Organizer>");
        mailbox_xml(out, organizer);
        out.push_str("</t:Organizer>");
    }
    for (role, group) in [
        ("required", "RequiredAttendees"),
        ("optional", "OptionalAttendees"),
        ("resource", "Resources"),
    ] {
        if shape.wants(&format!("calendar:{group}")) {
            let attendees: Vec<_> = e
                .attendees
                .iter()
                .filter(|a| a.role.as_deref().unwrap_or("required") == role)
                .collect();
            if !attendees.is_empty() {
                let _ = write!(out, "<t:{group}>");
                for attendee in attendees {
                    out.push_str("<t:Attendee>");
                    mailbox_xml(out, attendee);
                    text(out, "ResponseType", attendee.response.as_deref());
                    out.push_str("</t:Attendee>");
                }
                let _ = write!(out, "</t:{group}>");
            }
        }
    }
    let zone = e.time_zone.as_deref().unwrap_or("UTC");
    if shape.wants("calendar:Recurrence")
        && let Some(rule) = &e.recurrence
    {
        let date = crate::timeutil::resolve_zone(zone, crate::timeutil::ZoneIds::IanaAndWindows)
            .map_or_else(
                || crate::timeutil::civil_utc(event.start).date(),
                |zone| zone.to_datetime(event.start).date(),
            );
        recurrence_xml(out, rule, date);
    }
    for field in ["StartTimeZone", "EndTimeZone"] {
        if shape.wants(&format!("calendar:{field}")) {
            let _ = write!(out, "<t:{field} Id=\"{}\"/>", xml::escape(zone));
        }
    }
}

fn mailbox_xml(out: &mut String, mailbox: &Mailbox) {
    out.push_str("<t:Mailbox>");
    text(out, "Name", mailbox.name.as_deref());
    text(out, "EmailAddress", Some(&mailbox.address));
    text(out, "RoutingType", mailbox.routing_type.as_deref());
    out.push_str("</t:Mailbox>");
}

fn recurrence_xml(out: &mut String, rule: &Recurrence, start: jiff::civil::Date) {
    let pattern = match rule.pattern.as_str() {
        "daily" => "DailyRecurrence",
        "weekly" => "WeeklyRecurrence",
        "absolute_monthly" => "AbsoluteMonthlyRecurrence",
        "relative_monthly" => "RelativeMonthlyRecurrence",
        "absolute_yearly" => "AbsoluteYearlyRecurrence",
        "relative_yearly" => "RelativeYearlyRecurrence",
        _ => return,
    };
    let _ = write!(out, "<t:Recurrence><t:{pattern}>");
    if let Some(n) = rule.interval {
        text(out, "Interval", Some(&n.to_string()));
    }
    if let Some(n) = rule.day_of_month {
        text(out, "DayOfMonth", Some(&n.to_string()));
    }
    text(out, "DaysOfWeek", rule.days_of_week.as_deref());
    text(out, "FirstDayOfWeek", rule.first_day_of_week.as_deref());
    text(out, "DayOfWeekIndex", rule.day_of_week_index.as_deref());
    text(out, "Month", rule.month.as_deref());
    let range = if rule.count.is_some() {
        "NumberedRecurrence"
    } else if rule.until.is_some() {
        "EndDateRecurrence"
    } else {
        "NoEndRecurrence"
    };
    let _ = write!(out, "</t:{pattern}><t:{range}>");
    text(out, "StartDate", Some(&start.to_string()));
    if let Some(n) = rule.count {
        text(out, "NumberOfOccurrences", Some(&n.to_string()));
    }
    text(out, "EndDate", rule.until.as_deref());
    let _ = write!(out, "</t:{range}></t:Recurrence>");
}

fn contact_xml(out: &mut String, contact: &PublicContact, shape: &Shape, get: bool) {
    body(out, shape, get, contact.notes.as_deref());
    field(
        out,
        shape,
        "contacts:DisplayName",
        contact.display_name.as_deref(),
    );
    if contact.distribution_list {
        return;
    }
    field(
        out,
        shape,
        "contacts:GivenName",
        contact.given_name.as_deref(),
    );
    field(
        out,
        shape,
        "contacts:CompanyName",
        contact.company_name.as_deref(),
    );
    contact_entries(out, shape, "EmailAddresses", &contact.emails);
    if shape.wants("contacts:PhysicalAddresses") && !contact.addresses.is_empty() {
        out.push_str("<t:PhysicalAddresses>");
        for address in &contact.addresses {
            let _ = write!(out, "<t:Entry Key=\"{}\">", xml::escape(&address.key));
            for (name, value) in [
                ("Street", &address.street),
                ("City", &address.city),
                ("State", &address.state),
                ("CountryOrRegion", &address.country),
                ("PostalCode", &address.postal_code),
            ] {
                text(out, name, value.as_deref());
            }
            out.push_str("</t:Entry>");
        }
        out.push_str("</t:PhysicalAddresses>");
    }
    contact_entries(out, shape, "PhoneNumbers", &contact.phones);
    field(
        out,
        shape,
        "contacts:JobTitle",
        contact.job_title.as_deref(),
    );
    field(out, shape, "contacts:Surname", contact.surname.as_deref());
}

fn contact_entries(
    out: &mut String,
    shape: &Shape,
    name: &str,
    entries: &[crate::fixture::public_pim::ContactEntry],
) {
    if shape.wants(&format!("contacts:{name}")) && !entries.is_empty() {
        let _ = write!(out, "<t:{name}>");
        for entry in entries {
            let _ = write!(out, "<t:Entry Key=\"{}\"", xml::escape(&entry.key));
            if name == "EmailAddresses"
                && let Some(route) = &entry.routing_type
            {
                let _ = write!(out, " RoutingType=\"{}\"", xml::escape(route));
            }
            let _ = write!(out, ">{}</t:Entry>", xml::escape(&entry.value));
        }
        let _ = write!(out, "</t:{name}>");
    }
}
