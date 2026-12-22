//! Google Calendar v3 calendar list + events handlers.
//!
//! Event projections use camelCase fields such as `dateTime` and
//! `timeZone`. Mutations
//! (POST / PATCH / DELETE / `move`) write through `Fixture::mutate` and
//! record `event_*` transitions parallel to Graph / CalDAV /
//! JMAP, so a Google Calendar create surfaces in a Graph
//! `calendarView/delta` follow-up.
//!
//! Sync-token semantics:
//!
//! - No token: full event list. Final page emits
//!   `nextSyncToken`; mid-pages emit `nextPageToken` only.
//! - Token equals current `state`: empty `items[]`, same token
//!   echoed as `nextSyncToken`.
//! - Token unknown / evicted: HTTP 410 with reason `fullSyncRequired`
//!   (matches the substrings the client's recovery checks for).
//! - A sync token with `singleEvents=true` is refused.
//!
//! Account and role: reads scope to the bearer token's account via
//! `oauth::account_from_bearer` (primary for a missing or unknown
//! token). `calendarList` carries the fixture `access_role` as
//! `accessRole` and the calendar zone as `timeZone`. The role gates the
//! write verbs through `Fixture::calendar_writes_events` (403
//! `requiredAccessLevel`), the rule every calendar listener shares.
//!
//! ETags: an event's `etag` is its quoted DAV record tag
//! (`Fixture::dav_record_tag`), which moves on any protocol's write.
//! PATCH and DELETE honour `If-Match` through the shared strict matcher in
//! `crate::caldav::etag` (412 `conditionNotMet` on a stale tag).
//!
//! Recurrence: `recurrence` carries `RRULE:` / `EXDATE:` / `RDATE:` lines
//! in and out (on read, `EXDATE` / `RDATE` parameters are dropped and values
//! printed bare or in UTC). With
//! `singleEvents=true` a series expands through the shared expander in
//! `crate::recurrence`; an occurrence is addressed by the instance id
//! `{master}_{YYYYMMDDTHHMMSSZ}` (GET serves it, DELETE adds an exclusion
//! to the master, PATCH edits that occurrence alone, with
//! `originalStartTime` the slot). Floating events read in the calendar
//! zone, and a timing write commits that reading first
//! (`crate::recurrence::floating`).

use crate::web::{IntoResponse, Path, Query, Response, Router, State, get};
use http::{HeaderMap, StatusCode, Uri};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{
    Calendar, CalendarAddress, Event, EventParticipant, Fixture, MutationDiff, ParticipationStatus,
};
use crate::recurrence::{Occurrence, Series};

/// Resolve the request's bearer to the account it authorizes,
/// falling back to primary. See `gmail::mail::bearer_account` for
/// the shape rationale.
fn bearer_account(state: &AppState, headers: &HeaderMap) -> String {
    crate::oauth::account_from_bearer(&state.fixture(), &state.shared.token_store, headers)
}

const DEFAULT_PAGE_SIZE: usize = 250;
const MAX_PAGE_SIZE: usize = 2500;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/calendar/v3/users/me/calendarList", get(calendar_list))
        .route(
            "/calendar/v3/calendars/{calendar}/events",
            get(list_events).post(create_event),
        )
        .route(
            "/calendar/v3/calendars/{calendar}/events/{event}",
            get(get_event).patch(patch_event).delete(delete_event),
        )
        .route(
            "/calendar/v3/calendars/{calendar}/events/{event}/move",
            crate::web::post(move_event),
        )
}

#[derive(Debug, Deserialize, Default)]
struct ListParams {
    #[serde(default, rename = "syncToken")]
    sync_token: Option<String>,
    #[serde(default, rename = "pageToken")]
    page_token: Option<String>,
    #[serde(default, rename = "timeMin")]
    time_min: Option<String>,
    #[serde(default, rename = "timeMax")]
    time_max: Option<String>,
    #[serde(default, rename = "singleEvents")]
    single_events: Option<bool>,
    #[serde(default, rename = "showDeleted")]
    show_deleted: Option<bool>,
    #[serde(default, rename = "maxResults")]
    max_results: Option<usize>,
    #[serde(default, rename = "orderBy")]
    order_by: Option<String>,
    q: Option<String>,
}

// ── calendarList ────────────────────────────────────────────────────

async fn calendar_list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(o) = super::maybe_override(&state, "calendar_list", |_| Ok(())) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let items: Vec<Value> = fixture
        .calendars_for(&account_id)
        .map(serialize_calendar)
        .collect();
    ok_json(json!({
        "kind": "calendar#calendarList",
        "etag": format!("etag-{}", fixture.state_for(&account_id)),
        "items": items,
    }))
}

fn serialize_calendar(c: &Calendar) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "kind".into(),
        Value::String("calendar#calendarListEntry".into()),
    );
    obj.insert("id".into(), Value::String(c.id.clone()));
    obj.insert("summary".into(), Value::String(c.name.clone()));
    if let Some(color) = &c.color {
        obj.insert("backgroundColor".into(), Value::String(color.clone()));
    }
    if c.is_default {
        obj.insert("primary".into(), Value::Bool(true));
    }
    obj.insert(
        "accessRole".into(),
        Value::String(c.access_role.as_google().into()),
    );
    // The zone all-day dates are read in (`Calendar::time_zone`).
    obj.insert(
        "timeZone".into(),
        Value::String(c.time_zone.clone().unwrap_or_else(|| "UTC".into())),
    );
    Value::Object(obj)
}

/// 403 for a write the calendar's `accessRole` does not allow (Google
/// answers `requiredAccessLevel`). The Google client derives its own write
/// capability from the role, so a mock that accepted the write would
/// let a test pass that the real server fails.
fn require_writable(fix: &Fixture, account_id: &str, calendar: &str) -> Result<(), Response> {
    if fix.calendar_writes_events(account_id, calendar) {
        Ok(())
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            &format!("you need writer access to calendar {calendar:?}"),
            "requiredAccessLevel",
        ))
    }
}

/// The event's strong ETag (quoted): the DAV record validator
/// (`Fixture::dav_record_tag`), which moves on every transition touching
/// the event through any protocol and never returns to an old value.
/// PATCH and DELETE accept it in `If-Match`.
fn event_etag(fix: &Fixture, e: &Event) -> String {
    format!(
        "\"{}\"",
        fix.dav_record_tag(&e.account_id, crate::fixture::RecordKind::Event, &e.id)
    )
}

/// Honour `If-Match` against the stored event (RFC 9110 13.1.1, strong
/// comparison): 412 `conditionNotMet`, as Google answers a stale etag.
fn check_if_match(headers: &HeaderMap, fix: &Fixture, e: &Event) -> Result<(), Response> {
    let Some(field) = crate::caldav::etag::if_match_field(headers) else {
        return Ok(());
    };
    let current = event_etag(fix, e);
    match crate::caldav::etag::if_match(&field, Some(&current)) {
        crate::caldav::etag::IfMatchOutcome::Match => Ok(()),
        _ => Err(error(
            StatusCode::PRECONDITION_FAILED,
            "Precondition Failed",
            "conditionNotMet",
        )),
    }
}

// ── events list ─────────────────────────────────────────────────────

struct ListRow<'a> {
    start: jiff::Timestamp,
    id: String,
    event: ListedEvent<'a>,
}

enum ListedEvent<'a> {
    Stored(&'a Event),
    Instance(&'a Event, Occurrence),
}

impl ListRow<'_> {
    fn serialize(self, fixture: &Fixture) -> Value {
        match self.event {
            ListedEvent::Stored(event) => serialize_event(fixture, event),
            ListedEvent::Instance(master, occ) if occ.excluded => {
                cancelled_instance(fixture, master, &occ, &self.id)
            }
            ListedEvent::Instance(master, occ) => {
                serialize_instance(fixture, master, &occ, &self.id)
            }
        }
    }
}

/// Match the lowercased literal against Google's searchable event fields.
fn matches_event_text(event: &Event, query: &str) -> bool {
    let matches = |text: &str| text.to_lowercase().contains(query);
    let matches_address = |address: &CalendarAddress| {
        address
            .mailbox()
            .is_some_and(|email| matches(email) || address.name.as_deref().is_some_and(matches))
    };
    matches(&event.subject)
        || event.body_text.as_deref().is_some_and(matches)
        || event.location.as_deref().is_some_and(matches)
        || event
            .participants
            .iter()
            .any(|a| matches_address(&a.address))
}

async fn list_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(calendar): Path<String>,
    Query(params): Query<ListParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_events", |s| {
        crate::lua::req_set_str(s, "calendar", &calendar)?;
        if let Some(t) = &params.sync_token {
            crate::lua::req_set_str(s, "sync_token", t)?;
        }
        if let Some(q) = &params.q {
            crate::lua::req_set_str(s, "q", q)?;
        }
        Ok(())
    }) {
        return o;
    }

    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    if !fixture.calendar_listed(&account_id, &calendar) {
        return error(
            StatusCode::NOT_FOUND,
            &format!("calendar {calendar:?} not declared in fixture"),
            "notFound",
        );
    }

    // Sync-token paths (mirrors People's connections handler):
    // - current state: empty delta + same token echoed back.
    // - known historical state: walk the change_log via
    //   `event_delta_since` (already parent-filtered for this
    //   calendar), emit live events for created/updated and
    //   `{id, status: "cancelled"}` tombstones for destroyed.
    // - unknown / evicted token: HTTP 410 with reason
    //   `fullSyncRequired`.
    // An incremental sync of EXPANDED instances is not modelled: the
    // change log records masters, and a master-only delta would hand out
    // ids a client holding instance ids cannot reconcile after a rule
    // edit. Refuse that combination.
    let single_events = params.single_events == Some(true);
    if params.q.is_some() && params.sync_token.is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            "syncToken cannot be combined with q",
            "badRequest",
        );
    }
    if single_events && params.sync_token.is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            "syncToken with singleEvents=true is not supported by this server",
            "badRequest",
        );
    }
    if params.sync_token.as_deref() == Some(fixture.state_for(&account_id)) {
        return ok_json(json!({
            "kind": "calendar#events",
            "summary": calendar,
            "items": [],
            "nextSyncToken": fixture.state_for(&account_id),
        }));
    }
    if let Some(token) = params.sync_token.as_deref() {
        let Some(delta) = fixture.event_delta_since(token, &calendar) else {
            return error(
                StatusCode::GONE,
                "sync token expired or not recognised; full sync required",
                "fullSyncRequired",
            );
        };
        let live_by_id: std::collections::HashMap<&str, &Event> = fixture
            .events_for(&account_id)
            .filter(|e| e.calendar_id == calendar)
            .map(|e| (e.id.as_str(), e))
            .collect();
        let mut items: Vec<Value> = Vec::new();
        for id in delta.created.iter().chain(delta.updated.iter()) {
            if let Some(e) = live_by_id.get(id.as_str()) {
                items.push(serialize_event(&fixture, e));
            }
        }
        for id in &delta.destroyed {
            items.push(cancelled_tombstone(id));
        }
        return ok_json(json!({
            "kind": "calendar#events",
            "summary": calendar,
            "items": items,
            "nextSyncToken": fixture.state_for(&account_id),
        }));
    }

    // Windowed pull: an event's end must be after `timeMin` and its start
    // before `timeMax`. An
    // absent bound is open) and `orderBy=startTime` requests
    // start-ordered results. With `singleEvents=true` each recurring
    // series is replaced by its instances (`expanded_rows`); otherwise a
    // master is listed when one of its live occurrences overlaps. A
    // supplied bound that is not RFC 3339 with an offset is a 400.
    let mut bounds = [None, None];
    for (slot, (name, raw)) in bounds
        .iter_mut()
        .zip([("timeMin", &params.time_min), ("timeMax", &params.time_max)])
    {
        if let Some(s) = raw.as_deref() {
            let Some(ts) = parse_range_bound(s) else {
                return error(
                    StatusCode::BAD_REQUEST,
                    &format!("{name} must be an RFC 3339 timestamp with a time zone offset"),
                    "badRequest",
                );
            };
            *slot = Some(ts);
        }
    }
    let [time_min, time_max] = bounds;
    if let (Some(min), Some(max)) = (time_min, time_max)
        && max <= min
    {
        return error(
            StatusCode::BAD_REQUEST,
            "timeMax must be greater than timeMin",
            "badRequest",
        );
    }
    let events = fixture
        .events_for(&account_id)
        .filter(|e| e.calendar_id == calendar);
    let query = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let query = query.map(str::to_lowercase);
    let mut all = Vec::new();
    for e in events {
        // A stored id in the instance namespace would be published here
        // and then routed as an occurrence on lookup: refuse loudly.
        if crate::recurrence::is_reserved_instance_id(&e.id) {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!(
                    "fixture event {:?} sits in the recurrence instance namespace",
                    e.id
                ),
                "backendError",
            );
        }
        if single_events && e.recurs() {
            all.extend(expanded_rows(
                &fixture,
                e,
                time_min,
                time_max,
                params.show_deleted == Some(true),
                query.as_deref(),
            ));
        } else {
            if e.status == Some(crate::fixture::EventStatus::Cancelled)
                && params.show_deleted != Some(true)
            {
                continue;
            }
            let frame = calendar_frame(&fixture, e);
            if query.as_deref().is_none_or(|q| matches_event_text(e, q))
                && event_in_window(&frame, e, time_min, time_max)
            {
                // `orderBy=startTime` orders an all-day date at its
                // frame's midnight, as the window placed it.
                let at = if e.is_all_day {
                    crate::timeutil::local_to_instant(
                        crate::timeutil::civil_utc(e.start)
                            .date()
                            .to_datetime(jiff::civil::Time::midnight()),
                        &frame,
                    )
                    .unwrap_or(e.start)
                } else {
                    e.start
                };
                // The unexpanded list serves masters only: an edited
                // occurrence shows here as nothing but the master's etag
                // moving, where Google would list a separate exception
                // row. Serving one needs a per-sync history of the rows a
                // client saw (to withdraw an exception whose edit was
                // dropped without suppressing the restored instance).
                // Deliberately not built: the client lists Google calendars
                // only with singleEvents=true, where edited and cancelled
                // instances are served (the expanded branch above).
                all.push(ListRow {
                    start: at,
                    id: e.id.clone(),
                    event: ListedEvent::Stored(e),
                });
            }
        }
    }
    if params.order_by.as_deref() == Some("startTime") {
        all.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.id.cmp(&b.id)));
    } else {
        all.sort_by(|a, b| a.id.cmp(&b.id));
    }
    let total = all.len();
    let page_size = params
        .max_results
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let offset = parse_page_token(params.page_token.as_deref()).unwrap_or(0);
    if offset > total {
        return error(
            StatusCode::BAD_REQUEST,
            "pageToken offset exceeds total",
            "badRequest",
        );
    }
    let end = (offset + page_size).min(total);
    let items: Vec<Value> = all
        .drain(offset..end)
        .map(|row| row.serialize(&fixture))
        .collect();

    let mut body = Map::new();
    body.insert("kind".into(), Value::String("calendar#events".into()));
    body.insert("summary".into(), Value::String(calendar));
    body.insert("items".into(), Value::Array(items));
    if end < total {
        body.insert(
            "nextPageToken".into(),
            Value::String(encode_page_token(end)),
        );
    } else if !single_events && params.q.is_none() {
        // Expanded lists and searches cannot be resumed as deltas.
        body.insert(
            "nextSyncToken".into(),
            Value::String(fixture.state_for(&account_id).to_string()),
        );
    }
    ok_json(Value::Object(body))
}

/// Google Calendar tombstone: a calendar#event with an id and
/// `status: "cancelled"`.
fn cancelled_tombstone(id: &str) -> Value {
    json!({
        "kind": "calendar#event",
        "id": id,
        "status": "cancelled",
    })
}

fn google_availability(
    value: &Value,
    prior: Option<crate::fixture::EventAvailability>,
) -> Result<Option<crate::fixture::EventAvailability>, Box<Response>> {
    use crate::fixture::EventAvailability;
    match value.as_str() {
        Some("transparent") => Ok(Some(EventAvailability::Free)),
        Some("opaque") => Ok(Some(EventAvailability::from_free(false, prior))),
        _ if value.is_null() => Ok(None),
        _ => Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "invalid transparency",
            "invalid",
        ))),
    }
}

fn google_privacy(
    value: &Value,
    prior: Option<crate::fixture::EventPrivacy>,
) -> Result<Option<crate::fixture::EventPrivacy>, Box<Response>> {
    use crate::fixture::EventPrivacy::*;
    match value.as_str() {
        Some("public") => Ok(Some(Public)),
        Some("private") if prior == Some(Personal) => Ok(prior),
        Some("private") => Ok(Some(Private)),
        Some("confidential") => Ok(Some(Secret)),
        Some("default") => Ok(None),
        _ if value.is_null() => Ok(None),
        _ => Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "invalid visibility",
            "invalid",
        ))),
    }
}

fn parse_status(value: &Value) -> Result<Option<crate::fixture::EventStatus>, Box<Response>> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .and_then(crate::fixture::EventStatus::parse)
        .map(Some)
        .ok_or_else(|| {
            Box::new(error(
                StatusCode::BAD_REQUEST,
                "status must be confirmed, tentative or cancelled",
                "invalid",
            ))
        })
}

fn serialize_event(fix: &Fixture, e: &Event) -> Value {
    // Google has no floating time: a floating event reads as it does in
    // its calendar's zone (`recurrence::floating`).
    let e = &*crate::recurrence::floating::projected(e, &calendar_frame(fix, e));
    let mut obj = Map::new();
    obj.insert("kind".into(), Value::String("calendar#event".into()));
    obj.insert("id".into(), Value::String(e.id.clone()));
    obj.insert(
        "iCalUID".into(),
        Value::String(format!("{}@saehrimnir.test", e.id)),
    );
    obj.insert("etag".into(), Value::String(event_etag(fix, e)));
    obj.insert(
        "status".into(),
        json!(e.status.unwrap_or_default().as_str()),
    );
    if let Some(availability) = e.availability {
        obj.insert(
            "transparency".into(),
            json!(if availability.is_free() {
                "transparent"
            } else {
                "opaque"
            }),
        );
    }
    if let Some(privacy) = e.privacy {
        use crate::fixture::EventPrivacy::*;
        obj.insert(
            "visibility".into(),
            json!(match privacy {
                Public => "public",
                Private | Personal => "private",
                Secret => "confidential",
            }),
        );
    }
    obj.insert("summary".into(), Value::String(e.subject.clone()));
    if let Some(d) = &e.body_text {
        obj.insert("description".into(), Value::String(d.clone()));
    }
    if let Some(loc) = &e.location {
        obj.insert("location".into(), Value::String(loc.clone()));
    }

    let (start_obj, end_obj) = serialize_event_times(e);
    obj.insert("start".into(), start_obj);
    obj.insert("end".into(), end_obj);

    if let Some(org) = e.organizer()
        && let Some(email) = org.address.mailbox()
    {
        let mut o = Map::new();
        o.insert("email".into(), json!(email));
        if let Some(n) = &org.address.name {
            o.insert("displayName".into(), Value::String(n.clone()));
        }
        obj.insert("organizer".into(), Value::Object(o));
    }
    if !e.participants.is_empty() {
        let attendees: Vec<Value> = e
            .participants
            .iter()
            .filter(|row| row.attends())
            .filter_map(|a| {
                let mut m = Map::new();
                m.insert("email".into(), json!(a.address.mailbox()?));
                if let Some(n) = &a.address.name {
                    m.insert("displayName".into(), Value::String(n.clone()));
                }
                m.insert(
                    "responseStatus".into(),
                    Value::String(a.status.as_google().into()),
                );
                if a.graph_type() == "optional" {
                    m.insert("optional".into(), Value::Bool(true));
                }
                if a.graph_type() == "resource" {
                    m.insert("resource".into(), Value::Bool(true));
                }
                if a.owner {
                    m.insert("organizer".into(), Value::Bool(true));
                }
                Some(Value::Object(m))
            })
            .collect();
        if !attendees.is_empty() {
            obj.insert("attendees".into(), Value::Array(attendees));
        }
    }
    // Serve recurrence lines in stable order: RRULE, RDATE, EXDATE.
    // Lower RRULE UNTIL to the kind of the event's start. Emit
    // parameterless dates for all-day events and UTC values for timed
    // events. Writes also accept parameterised forms.
    if e.recurs() || !e.recurrence_exdates.is_empty() {
        let zone = e.zone();
        let mut rec: Vec<Value> = Vec::new();
        if let Some(r) = &e.recurrence_rule {
            let lowered = crate::recurrence::lower_rrule(r, e.is_all_day, zone.as_ref());
            rec.push(Value::String(format!("RRULE:{lowered}")));
        }
        for (prop, dates) in [
            ("RDATE", &e.recurrence_rdates),
            ("EXDATE", &e.recurrence_exdates),
        ] {
            for at in dates {
                let value = if e.is_all_day {
                    at.strftime("%Y%m%d").to_string()
                } else {
                    at.strftime("%Y%m%dT%H%M%SZ").to_string()
                };
                rec.push(Value::String(format!("{prop}:{value}")));
            }
        }
        obj.insert("recurrence".into(), Value::Array(rec));
    }
    Value::Object(obj)
}

fn serialize_event_times(e: &Event) -> (Value, Value) {
    serialize_times(e, e.start, e.end)
}

/// `start` / `end` for `e`'s shape, at the given instants (the event's
/// own, or one occurrence's).
fn serialize_times(e: &Event, start: jiff::Timestamp, end: jiff::Timestamp) -> (Value, Value) {
    if e.is_all_day {
        let start = json!({"date": start.strftime("%Y-%m-%d").to_string()});
        let end = json!({"date": end.strftime("%Y-%m-%d").to_string()});
        (start, end)
    } else {
        // `dateTime` is an absolute RFC 3339 instant; `timeZone` is the
        // zone the event was written in, the one Google expands a
        // recurrence in (so a weekly 09:00 Oslo series keeps 09:00
        // across DST). UTC for an event that has none.
        let zone = e.time_zone.as_deref().unwrap_or("UTC");
        // A stored fraction is printed (the write paths keep it).
        let start = json!({
            "dateTime": start.to_string(),
            "timeZone": zone,
        });
        let end = json!({
            "dateTime": end.to_string(),
            "timeZone": zone,
        });
        (start, end)
    }
}

/// Parse a Google Calendar range bound (`timeMin` / `timeMax`) as a
/// strict RFC 3339 instant with an offset. An invalid bound produces a
/// 400. Google ignores milliseconds on range bounds, so drop the fraction.
fn parse_range_bound(s: &str) -> Option<jiff::Timestamp> {
    let ts = crate::timeutil::parse_wire_instant(s).ok()?;
    jiff::Timestamp::from_second(ts.as_second()).ok()
}

/// Whether an event (a single event, or a master listed without
/// expansion) has a live occurrence ending after `min` and starting
/// before `max`, an all-day date placed in `frame` ([`calendar_frame`]).
fn event_in_window(
    frame: &jiff::tz::TimeZone,
    e: &Event,
    min: Option<jiff::Timestamp>,
    max: Option<jiff::Timestamp>,
) -> bool {
    crate::recurrence::any_occurrence(
        // The calendar zone also frames a floating time.
        &crate::recurrence::Series::of(e).in_frame(frame),
        frame,
        min,
        max,
        crate::recurrence::overlaps,
    )
}

/// The zone Google reads an all-day date in for range membership: the
/// event's calendar's (`calendarList.timeZone`, `Calendar::time_zone`),
/// UTC when it names none. Google events carry no zone of their own for
/// all-day dates, so a Graph-written frame (`Event::time_zone`) is not
/// consulted here.
fn calendar_frame(fix: &Fixture, e: &Event) -> jiff::tz::TimeZone {
    fix.calendars
        .iter()
        .find(|c| c.id == e.calendar_id && c.account_id == e.account_id)
        .map_or(jiff::tz::TimeZone::UTC, Calendar::zone)
}

/// How many instances one series contributes to a `singleEvents=true`
/// list with no `timeMax`, counted after the window, `showDeleted` and
/// search filters: an endless series still yields a finite list. A bounded
/// window is never capped.
const MAX_INSTANCES_PER_SERIES: usize = 1000;

/// The `singleEvents=true` rows of the recurring event `e`: one instance
/// per live occurrence overlapping the window, plus a cancelled stub per
/// excluded one when `show_deleted`, with its slot in `originalStartTime`.
fn expanded_rows<'a>(
    fix: &Fixture,
    e: &'a Event,
    min: Option<jiff::Timestamp>,
    max: Option<jiff::Timestamp>,
    show_deleted: bool,
    query: Option<&str>,
) -> Vec<ListRow<'a>> {
    let frame = calendar_frame(fix, e);
    let series = Series::of(e).in_frame(&frame);
    // A date label sits within a day of the instant its frame makes it.
    let day = jiff::SignedDuration::from_hours(26);
    let from = min.and_then(|m| {
        series
            .max_span()
            .and_then(|span| m.checked_sub(span).ok())
            .and_then(|t| t.checked_sub(day).ok())
    });
    let master_matches = query.is_none_or(|q| matches_event_text(e, q));
    let occurrences: Box<dyn Iterator<Item = Occurrence>> = if master_matches {
        Box::new(series.occurrences(from))
    } else {
        // Only edits can match when the inherited text misses. Walking
        // ordinary slots would starve late edits or exhaust an endless rule.
        let mut edits = series.live_overrides();
        edits.sort_by_key(|occ| (occ.start, occ.stamp()));
        Box::new(edits.into_iter())
    };
    let mut rows = Vec::new();
    for occ in occurrences {
        // A bounded window is served whole; only an open one is capped.
        if max.is_some_and(|m| occ.start.checked_sub(day).is_ok_and(|s| s >= m))
            || (max.is_none() && rows.len() >= MAX_INSTANCES_PER_SERIES)
        {
            break;
        }
        let span = crate::recurrence::framed(&occ, e.is_all_day, &frame);
        if !crate::recurrence::overlaps(span, min, max) {
            continue;
        }
        if !show_deleted {
            let status = e
                .overrides
                .get(&occ.stamp())
                .and_then(|edit| edit.status)
                .or(e.status);
            if occ.excluded || status == Some(crate::fixture::EventStatus::Cancelled) {
                continue;
            }
        }
        // A cancelled slot has no edit and matches the master. A live
        // edit can add, replace or clear searchable fields.
        if occ.overridden && query.is_some_and(|q| !matches_event_text(&e.materialize(&occ), q)) {
            continue;
        }
        // Ordered where the window placed it (an all-day date at its
        // frame's midnight).
        rows.push(ListRow {
            start: span.0,
            id: crate::recurrence::instance_id(&e.id, &occ),
            event: ListedEvent::Instance(e, occ),
        });
    }
    rows
}

/// One instance of the series `e` as `singleEvents` rows, an instance
/// GET and an instance PATCH response all serve it: the occurrence
/// materialized from the master (its override applied,
/// [`Event::materialize`]) with the slot's id, `recurringEventId`,
/// `originalStartTime` (the SLOT's start, which a move leaves alone), the
/// master's `iCalUID` and etag, and no `recurrence`.
fn serialize_instance(
    fix: &Fixture,
    e: &Event,
    occ: &crate::recurrence::Occurrence,
    id: &str,
) -> Value {
    // A floating series is served as it reads in the calendar zone, the
    // occurrence framed there (whatever frame `occ` came from).
    let (framed, projected);
    let (e_times, occ, eff) = if crate::recurrence::floating::has_floating(e) {
        let zone = calendar_frame(fix, e);
        framed = crate::recurrence::Series::of(e)
            .in_frame(&zone)
            .occurrence_at(&occ.stamp())
            .unwrap_or_else(|| occ.clone());
        projected = crate::recurrence::floating::projected(e, &zone);
        let eff = crate::recurrence::floating::materialize_framed(e, &framed, &zone);
        (&*projected, &framed, eff)
    } else {
        (e, occ, e.materialize(occ))
    };
    let mut v = serialize_event(fix, &eff);
    let (start, end) = serialize_times(e_times, occ.start, occ.end);
    let original = serialize_times(e_times, occ.slot, occ.slot).0;
    if let Value::Object(obj) = &mut v {
        obj.remove("recurrence");
        obj.insert("id".into(), Value::String(id.to_string()));
        obj.insert("recurringEventId".into(), Value::String(e.id.clone()));
        obj.insert("originalStartTime".into(), original);
        obj.insert("start".into(), start);
        obj.insert("end".into(), end);
        // The version is the series' (every write to an instance is a
        // write to its master), so the materialized copy's tag is not it.
        obj.insert("etag".into(), Value::String(event_etag(fix, e)));
    }
    v
}

/// The cancelled instance Google lists under `showDeleted=true` (and
/// serves on a GET of a deleted instance): id, status, the series and
/// the original start, nothing else.
fn cancelled_instance(
    fix: &Fixture,
    e: &Event,
    occ: &crate::recurrence::Occurrence,
    id: &str,
) -> Value {
    let zone = calendar_frame(fix, e);
    let projected = crate::recurrence::floating::projected(e, &zone);
    let slot = if crate::recurrence::floating::has_floating(e) {
        crate::recurrence::Series::of(e)
            .in_frame(&zone)
            .slot_at(&occ.stamp())
            .map_or(occ.slot, |o| {
                if e.start_is_floating() {
                    crate::recurrence::floating::label_in(o.slot, &zone)
                } else {
                    o.slot
                }
            })
    } else {
        occ.slot
    };
    json!({
        "kind": "calendar#event",
        "id": id,
        "status": "cancelled",
        "recurringEventId": e.id,
        "originalStartTime": serialize_times(&projected, slot, slot).0,
    })
}

/// What an event id addresses: a stored event, or an occurrence of a
/// stored recurring event (`recurrence::instance_id`).
enum Target {
    Stored(usize),
    Instance {
        master: usize,
        occ: crate::recurrence::Occurrence,
    },
}

/// Resolve `event_id` in `calendar` of `account_id`. A reserved-shape id
/// routes ONLY through instance lookup (a stale occurrence id must never
/// reach a stored record); a stored record holding such an id is an
/// inconsistent fixture and answers a loud 500.
fn resolve_target(
    fix: &Fixture,
    account_id: &str,
    calendar: &str,
    event_id: &str,
) -> Result<Target, Box<Response>> {
    if !fix.calendar_listed(account_id, calendar) {
        return Err(Box::new(event_not_found(calendar, event_id)));
    }
    let Some((master_id, stamp)) = crate::recurrence::split_instance_id(event_id) else {
        return event_index(fix, account_id, calendar, event_id)
            .map(Target::Stored)
            .ok_or_else(|| Box::new(event_not_found(calendar, event_id)));
    };
    if fix
        .events
        .iter()
        .any(|e| e.account_id == account_id && e.id == event_id)
    {
        return Err(Box::new(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("fixture event {event_id:?} sits in the recurrence instance namespace"),
            "backendError",
        )));
    }
    let master = event_index(fix, account_id, calendar, master_id)
        .filter(|i| fix.events[*i].recurs())
        .ok_or_else(|| Box::new(event_not_found(calendar, event_id)))?;
    let occ = crate::recurrence::Series::of(&fix.events[master])
        .occurrence_at(&stamp)
        .ok_or_else(|| Box::new(event_not_found(calendar, event_id)))?;
    Ok(Target::Instance { master, occ })
}

/// PATCH of one instance (`occ`, of the series at `idx`): makes or
/// extends the slot's exception ([`crate::recurrence::EventOverride`]).
/// The body is applied to the materialized instance through the same
/// [`apply_event_patch`] a stored event uses, and only the properties
/// the body NAMES are recorded as overridden; an unnamed one keeps
/// inheriting from the series. A start moved without an end keeps the
/// instance's end, as a stored event's PATCH does. An instance cannot
/// leave its series' kind (timed vs all-day), carry a `recurrence` or
/// repoint the `organizer`. The id names the slot, so it survives a move
/// (a floating series a time edit concretizes re-keys it, and the
/// response carries the new id).
fn patch_instance(
    fix: &mut Fixture,
    idx: usize,
    occ: &crate::recurrence::Occurrence,
    parsed: &Value,
) -> Result<Value, Box<Response>> {
    use crate::recurrence::OverrideEnd;
    let bad = |m: &str| Box::new(error(StatusCode::BAD_REQUEST, m, "invalid"));
    let obj = parsed.as_object().ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "patch must be a JSON object",
            "badRequest",
        ))
    })?;
    if obj.get("recurrence").is_some_and(|v| !v.is_null()) {
        return Err(bad(
            "an instance of a recurring event carries no recurrence",
        ));
    }
    if obj.contains_key("organizer") {
        return Err(bad("an instance cannot change its series' organizer"));
    }
    // A time edit, or any edit of a mixed floating / zoned series, first
    // commits the series in its calendar zone (`recurrence::floating`):
    // the client edits the reading it was served, and the slot it names
    // is re-resolved there.
    let original = &fix.events[idx];
    let timing = obj.contains_key("start") || obj.contains_key("end");
    let (base, resolved) = if crate::recurrence::floating::must_concretize(original, timing) {
        let mut b = original.clone();
        let zone = calendar_frame(fix, original);
        let stamp = crate::recurrence::floating::concretize_at(&mut b, &zone, occ.stamp())
            .map_err(|m| bad(&m))?;
        let o = crate::recurrence::Series::of(&b)
            .occurrence_at(&stamp)
            .ok_or_else(|| bad("the instance left its series"))?;
        (b, o)
    } else {
        (original.clone(), occ.clone())
    };
    let (master, occ) = (&base, &resolved);
    let mut body = obj.clone();
    body.remove("recurrence");
    let mut eff = master.materialize(occ);
    apply_event_patch(&mut eff, &Value::Object(body), fix.quirks.gcal)?;
    if eff.is_all_day != master.is_all_day {
        return Err(bad("an instance cannot switch between timed and all-day"));
    }
    let stamp = occ.stamp();
    let mut ov = master.overrides.get(&stamp).cloned().unwrap_or_default();
    let (start_given, end_given) = (obj.contains_key("start"), obj.contains_key("end"));
    if start_given {
        ov.start = Some(eff.start);
        ov.start_spelling = Default::default();
        // A written clock is kept only when read in the series' zone.
        ov.written_start = eff
            .written_start
            .filter(|_| eff.time_zone == master.time_zone);
    }
    if start_given || end_given {
        ov.end = Some(OverrideEnd::Instant(eff.end, eff.end_spelling));
    }
    if obj.contains_key("visibility") {
        return Err(bad("an instance cannot change its series' visibility"));
    }
    if obj.contains_key("transparency") {
        ov.availability = Some(eff.availability.unwrap_or_default());
    }
    if obj.contains_key("status") {
        ov.status = Some(eff.status.unwrap_or_default());
    }
    if obj.contains_key("summary") {
        ov.subject = Some(eff.subject.clone());
    }
    if obj.contains_key("description") {
        ov.body_text = Some(eff.body_text.clone());
    }
    if obj.contains_key("location") {
        ov.location = Some(eff.location.clone());
    }
    if obj.get("attendees").is_some_and(Value::is_array) {
        // The replacement list carries each attendee's own status.
        ov.participants = Some(eff.participants.clone());
        ov.statuses.clear();
    }
    let mut next = master.clone();
    next.overrides.insert(stamp, ov);
    next.settle_overrides_with_span_policy(master, fix.quirks.gcal.allow_reversed_spans)
        .map_err(|m| bad(&m))?;
    let master_id = next.id.clone();
    let _ = fix.mutate(|f| {
        f.events[idx] = next;
        MutationDiff {
            event_updated: vec![master_id.clone()],
            ..Default::default()
        }
    });
    let e = &fix.events[idx];
    let now = crate::recurrence::Series::of(e)
        .occurrence_at(&stamp)
        .ok_or_else(|| bad("the instance left its series"))?;
    // A floating series a time edit concretized has re-keyed the slot: the
    // response names it by its new (zoned) instance id.
    Ok(serialize_instance(
        fix,
        e,
        &now,
        &crate::recurrence::instance_id(&e.id, &now),
    ))
}

// ── single-event get ────────────────────────────────────────────────

/// `GET /calendar/v3/calendars/{calendar}/events/{event}` returns 404
/// (`notFound`) when the event is absent from the calendar.
async fn get_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((calendar, event_id)): Path<(String, String)>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "get_event", |_| Ok(())) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    // An instance id serves that instance; a deleted (excluded) one the
    // cancelled stub, as Google does.
    match resolve_target(&fixture, &account_id, &calendar, &event_id) {
        Ok(Target::Stored(i)) => ok_json(serialize_event(&fixture, &fixture.events[i])),
        Ok(Target::Instance { master, occ }) => {
            let e = &fixture.events[master];
            ok_json(if occ.excluded {
                cancelled_instance(&fixture, e, &occ, &event_id)
            } else {
                serialize_instance(&fixture, e, &occ, &event_id)
            })
        }
        Err(resp) => *resp,
    }
}

// ── mutations ───────────────────────────────────────────────────────

async fn create_event(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    Path(calendar): Path<String>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: crate::web::Body,
) -> Response {
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("POST {}", uri.path()),
        crate::request_log::body_detail(&parsed),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "create_event", |s| {
        crate::lua::req_set_str(s, "calendar", &calendar)
    }) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    if !fix.calendar_listed(&account_id, &calendar) {
        return error(
            StatusCode::NOT_FOUND,
            &format!("calendar {calendar:?} not declared in fixture"),
            "notFound",
        );
    }
    if let Err(resp) = require_writable(&fix, &account_id, &calendar) {
        return resp;
    }
    let event = match build_event_from_create(&mut fix, &calendar, &parsed) {
        Ok(e) => e,
        Err(resp) => return *resp,
    };
    if let Err(m) = event.check_series() {
        return error(StatusCode::BAD_REQUEST, &m, "invalid");
    }
    let server_id = event.id.clone();
    let view = event.clone();
    let _ = fix.mutate(|f| {
        f.events.push(event);
        MutationDiff {
            event_created: vec![server_id.clone()],
            ..Default::default()
        }
    });
    (
        StatusCode::OK,
        crate::web::Json(serialize_event(&fix, &view)),
    )
        .into_response()
}

async fn patch_event(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    Path((calendar, event_id)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: crate::web::Body,
) -> Response {
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("PATCH {}", uri.path()),
        crate::request_log::body_detail(&parsed),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "patch_event", |s| {
        crate::lua::req_set_str(s, "calendar", &calendar)?;
        crate::lua::req_set_str(s, "event", &event_id)
    }) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);

    // Placement is checked under the same write guard that commits, so
    // a concurrent `move` cannot let a PATCH addressed to the source
    // calendar land on the event after it left.
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let (idx, occ) = match resolve_target(&fix, &account_id, &calendar, &event_id) {
        Ok(Target::Stored(i)) => (i, None),
        Ok(Target::Instance { master, occ }) => (master, Some(occ)),
        Err(resp) => return *resp,
    };
    // Role, then version, under the guard that commits (a field patch and an RSVP
    // both send `If-Match`). An instance's version is
    // its series' (the etag it is served with).
    if let Err(resp) = require_writable(&fix, &account_id, &calendar)
        .and_then(|()| check_if_match(&headers, &fix, &fix.events[idx]))
    {
        return resp;
    }
    if let Some(occ) = occ {
        if occ.excluded {
            return error(StatusCode::GONE, "Resource has been deleted", "deleted");
        }
        return match patch_instance(&mut fix, idx, &occ, &parsed) {
            Ok(v) => ok_json(v),
            Err(resp) => *resp,
        };
    }
    // A timing write to a floating event first commits the projection the
    // client saw: the event as it reads in its calendar's zone
    // (`recurrence::floating`). A metadata-only patch keeps the kind.
    let mut base = fix.events[idx].clone();
    let timing = ["start", "end", "recurrence"]
        .iter()
        .any(|k| parsed.get(*k).is_some());
    let zone = calendar_frame(&fix, &base);
    // A supplied `recurrence` replaces the whole schedule, so the dates it
    // replaces never block the conversion (its edits still carry).
    let replaces = parsed
        .as_object()
        .is_some_and(|o| o.contains_key("recurrence"));
    if crate::recurrence::floating::must_concretize(&base, timing)
        && let Err(m) = crate::recurrence::floating::concretize_for(&mut base, &zone, replaces)
    {
        return error(StatusCode::BAD_REQUEST, &m, "invalid");
    }
    let mut clone = base.clone();
    if let Err(resp) = apply_event_patch(&mut clone, &parsed, fix.quirks.gcal) {
        return *resp;
    }
    // A flip between timed and all-day that keeps the exclusions or
    // inclusions would carry them into the other value kind; the write
    // must restate them.
    if clone.is_all_day != base.is_all_day
        && (!clone.recurrence_exdates.is_empty() || !clone.recurrence_rdates.is_empty())
        && !replaces
    {
        return error(
            StatusCode::BAD_REQUEST,
            "switching a series between timed and all-day must restate its recurrence",
            "invalid",
        );
    }
    if let Err(m) = clone.check_series() {
        return error(StatusCode::BAD_REQUEST, &m, "invalid");
    }
    if let Err(m) =
        clone.settle_overrides_with_span_policy(&base, fix.quirks.gcal.allow_reversed_spans)
    {
        return error(StatusCode::BAD_REQUEST, &m, "invalid");
    }
    let view = clone.clone();
    let id_for_diff = event_id.clone();
    let _ = fix.mutate(|f| {
        f.events[idx] = clone;
        MutationDiff {
            event_updated: vec![id_for_diff.clone()],
            ..Default::default()
        }
    });
    ok_json(serialize_event(&fix, &view))
}

async fn delete_event(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    Path((calendar, event_id)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("DELETE {}", uri.path()),
        json!({"id": event_id}),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "delete_event", |s| {
        crate::lua::req_set_str(s, "calendar", &calendar)?;
        crate::lua::req_set_str(s, "event", &event_id)
    }) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let (idx, occ) = match resolve_target(&fix, &account_id, &calendar, &event_id) {
        Ok(Target::Stored(i)) => (i, None),
        Ok(Target::Instance { master, occ }) => (master, Some(occ)),
        Err(resp) => return *resp,
    };
    // An instance's version is its series' (the etag it is served with).
    if let Err(resp) = require_writable(&fix, &account_id, &calendar)
        .and_then(|()| check_if_match(&headers, &fix, &fix.events[idx]))
    {
        return resp;
    }
    // Deleting one instance cancels it: an exclusion on the series, one
    // `event_updated` on the master. A second delete finds it gone.
    if let Some(occ) = occ {
        if occ.excluded {
            return error(StatusCode::GONE, "Resource has been deleted", "deleted");
        }
        let master_id = fix.events[idx].id.clone();
        // `occ` is the unframed slot: a floating series excludes its
        // civil label.
        let stamp = occ.stamp();
        let _ = fix.mutate(|f| {
            // An edited instance becomes an exclusion: one state per slot.
            f.events[idx].overrides.remove(&stamp);
            let ex = &mut f.events[idx].recurrence_exdates;
            ex.push(occ.slot);
            ex.sort();
            MutationDiff {
                event_updated: vec![master_id.clone()],
                ..Default::default()
            }
        });
        return StatusCode::NO_CONTENT.into_response();
    }
    let _ = fix.mutate(|f| {
        f.events.remove(idx);
        MutationDiff {
            event_destroyed: vec![event_id.clone()],
            event_destroyed_parents: vec![calendar.clone()],
            ..Default::default()
        }
    });
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize)]
struct MoveParams {
    destination: Option<String>,
}

/// `POST /calendar/v3/calendars/{calendar}/events/{event}/move?destination=X`
/// returns the moved event with the same id.
///
/// The id is kept (it is unique within the account, the fixture's event
/// key). A cross-calendar move is one `event_updated` transition: the
/// change log's presence ledger reads it as an update account-wide and
/// as a tombstone in the source plus a create in the destination for the
/// per-calendar walks (gcal sync tokens, Graph `calendarView/delta`).
/// A same-calendar move is answered with the event and records no
/// change-log transition (it is still request-logged, and its Lua hook
/// still fires). The organizer rule below applies to it too.
///
/// Google lets only the organizer move an event, and the move hands the
/// event to the destination calendar's owner. Every calendar here
/// belongs to one account principal, so a move between two of them
/// keeps the organizer; an event whose explicit organizer is someone
/// else (an attendee copy, as `calendar-rsvp-small.toml` stages) is
/// refused 403 `cannotChangeOrganizer`, as Google refuses it. An event
/// with no organizer is the account's own.
async fn move_event(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    Path((calendar, event_id)): Path<(String, String)>,
    Query(params): Query<MoveParams>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let Some(destination) = params.destination.filter(|d| !d.is_empty()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "missing required parameter destination",
            "required",
        );
    };
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("POST {}", uri.path()),
        json!({"id": event_id, "destination": destination}),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "move_event", |s| {
        crate::lua::req_set_str(s, "calendar", &calendar)?;
        crate::lua::req_set_str(s, "event", &event_id)?;
        crate::lua::req_set_str(s, "destination", &destination)
    }) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let idx = match resolve_target(&fix, &account_id, &calendar, &event_id) {
        Ok(Target::Stored(i)) => i,
        // Moving one instance to another calendar would split it from
        // its series, which the model does not hold (a time move is a
        // PATCH). The role is judged first, as for every write.
        Ok(Target::Instance { .. }) => {
            if let Err(resp) = require_writable(&fix, &account_id, &calendar) {
                return resp;
            }
            return error(
                StatusCode::BAD_REQUEST,
                "an instance of a recurring event cannot move to another calendar",
                "invalid",
            );
        }
        Err(resp) => return *resp,
    };
    if !fix.calendar_listed(&account_id, &destination) {
        return error(
            StatusCode::NOT_FOUND,
            &format!("destination calendar {destination:?} not found"),
            "notFound",
        );
    }
    // A move removes the event from one calendar and adds it to the
    // other, so both ends need write access.
    if let Err(resp) = require_writable(&fix, &account_id, &calendar)
        .and_then(|()| require_writable(&fix, &account_id, &destination))
    {
        return resp;
    }
    let owner = fix.account(&account_id).map(|a| a.name.clone());
    if let Some(org) = fix.events[idx].organizer()
        && owner
            .as_deref()
            .is_none_or(|o| !org.address.matches_account(o))
    {
        return error(
            StatusCode::FORBIDDEN,
            "only the organizer's copy of an event can be moved",
            "cannotChangeOrganizer",
        );
    }
    if destination == calendar {
        return ok_json(serialize_event(&fix, &fix.events[idx]));
    }
    let _ = fix.mutate(|f| {
        f.events[idx].calendar_id = destination.clone();
        MutationDiff {
            event_updated: vec![event_id.clone()],
            ..Default::default()
        }
    });
    ok_json(serialize_event(&fix, &fix.events[idx]))
}

/// Index of the event `event_id` in `calendar` of `account_id`, read
/// under the caller's guard.
fn event_index(fix: &Fixture, account_id: &str, calendar: &str, event_id: &str) -> Option<usize> {
    fix.events
        .iter()
        .position(|e| e.account_id == account_id && e.id == event_id && e.calendar_id == calendar)
}

fn event_not_found(calendar: &str, event_id: &str) -> Response {
    error(
        StatusCode::NOT_FOUND,
        &format!("event {event_id:?} not in calendar {calendar:?}"),
        "notFound",
    )
}

// ── parsing helpers ─────────────────────────────────────────────────

fn build_event_from_create(
    fix: &mut Fixture,
    calendar: &str,
    body: &Value,
) -> Result<Event, Box<Response>> {
    let obj = body.as_object().ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "create body must be a JSON object",
            "badRequest",
        ))
    })?;
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let location = obj
        .get("location")
        .and_then(Value::as_str)
        .map(str::to_string);

    let (start_when, end_when) =
        parse_event_times(obj.get("start"), obj.get("end")).ok_or_else(|| {
            Box::new(error(
                StatusCode::BAD_REQUEST,
                "start / end missing, malformed or mixing timed and all-day values",
                "badRequest",
            ))
        })?;
    let is_all_day = start_when.all_day;
    let quirks = fix.quirks.gcal;
    check_interval(start_when.at, end_when.at, is_all_day, quirks)?;
    let time_zone = start_when.zone.clone().filter(|_| !is_all_day);

    let organizer = parse_organizer(&body["organizer"], quirks)?;
    let attendees = parse_attendees(obj.get("attendees"), quirks)?.unwrap_or_default();

    let id = fix.mint_event_id();
    let account_id = fix
        .calendars
        .iter()
        .find(|c| c.id == calendar)
        .map(|c| c.account_id.clone())
        .unwrap_or_else(|| fix.primary_account().id.clone());
    let recurrence = match obj.get("recurrence") {
        None | Some(Value::Null) => GcalRecurrence {
            rule: None,
            exdates: Vec::new(),
            rdates: Vec::new(),
        },
        Some(v) => parse_gcal_recurrence(v, is_all_day).map_err(|m| invalid(&m))?,
    };
    let mut event = Event {
        id,
        account_id,
        calendar_id: calendar.to_string(),
        status: obj.get("status").map(parse_status).transpose()?.flatten(),
        availability: google_availability(&body["transparency"], None)?,
        privacy: google_privacy(&body["visibility"], None)?,
        subject: summary,
        body_preview: None,
        body_text: description,
        start: start_when.at,
        end: end_when.at,
        location,
        participants: crate::fixture::join_organizer(
            attendees,
            organizer.map(EventParticipant::organizer),
        ),
        is_all_day,
        recurrence_rule: recurrence.rule,
        recurrence_exdates: recurrence.exdates,
        recurrence_rdates: recurrence.rdates,
        // The written zone anchors the event (`Event::time_zone`). No
        // reminder / raw-ical authoring on this path; the static
        // `[[event]]` fixture shape is the way to stage those.
        time_zone,
        // Google writes an end instant, never a duration.
        duration: None,
        start_spelling: Default::default(),
        end_spelling: Default::default(),
        written_start: None,
        reminders: Vec::new(),
        raw_ical: None,
        overrides: Default::default(),
    };
    // The start's written clock is the series anchor when it fell in a
    // gap of the zone the event keeps (the start's own).
    event.set_written_start(start_when.at, start_when.written);
    Ok(event)
}

/// Read Google Calendar's `recurrence: ["RRULE:...", "EXDATE:...",
/// "RDATE:..."]` array, each entry one iCalendar content line, for an
/// event that is `all_day`. The RRULE is stored as written (CalDAV and
/// the fixture both keep the canonical form) after the RFC 5545 checks
/// against the start's kind (`recurrence::check_written_rule`: a DATE
/// start takes a DATE `UNTIL`, a timed one a UTC `UNTIL`). EXDATE lines
/// are read with their parameters, `TZID` and `VALUE=DATE` included
/// (`recurrence::parse_exdate`); RDATE lines the same way, a bare timed
/// value read as UTC digits like a bare EXDATE. A malformed RRULE, EXDATE
/// or RDATE refuses the write, as do an RDATE `VALUE=PERIOD`, an EXDATE
/// with no RRULE or
/// RDATE to exclude from, and an entry that is not exactly one
/// well-formed content line.
fn parse_gcal_recurrence(v: &Value, all_day: bool) -> Result<GcalRecurrence, String> {
    use crate::recurrence::StartKind;
    let arr = v
        .as_array()
        .ok_or("recurrence must be an array of iCalendar lines")?;
    let mut rrule: Option<String> = None;
    let mut exdates: Vec<jiff::Timestamp> = Vec::new();
    let mut rdates: Vec<jiff::Timestamp> = Vec::new();
    for entry in arr {
        let s = entry.as_str().ok_or("recurrence entries must be strings")?;
        if s.contains(['\r', '\n']) {
            return Err(format!("recurrence line {s:?} spans more than one line"));
        }
        crate::caldav::ical::check_content_line(s.trim())
            .map_err(|why| format!("recurrence line {s:?} {why}"))?;
        let cl = crate::caldav::ical::split_content_line(s.trim())
            .ok_or_else(|| format!("recurrence line {s:?} is not an iCalendar property"))?;
        match cl.name.as_str() {
            "RRULE" => {
                if rrule.is_some() {
                    return Err("recurrence carries more than one RRULE".into());
                }
                let kind = if all_day {
                    StartKind::Date
                } else {
                    StartKind::Utc
                };
                crate::recurrence::check_written_rule(cl.value.trim(), kind)?;
                rrule = Some(cl.value.trim().to_string());
            }
            "EXDATE" => {
                // A Google event is never floating; a bare value keeps
                // its UTC-digit reading, as it always has here.
                exdates.extend(crate::recurrence::parse_exdate(
                    &cl.params, cl.value, all_day, None,
                )?);
            }
            "RDATE" => {
                rdates.extend(crate::recurrence::parse_date_list(
                    "RDATE", &cl.params, cl.value, all_day, None,
                )?);
            }
            other => return Err(format!("recurrence property {other} is not stored")),
        }
    }
    rdates.sort_unstable();
    rdates.dedup();
    if rrule.is_none() && rdates.is_empty() && !exdates.is_empty() {
        return Err("EXDATE needs an RRULE or RDATE to exclude from".into());
    }
    Ok(GcalRecurrence {
        rule: rrule,
        exdates,
        rdates,
    })
}

/// A Google `recurrence` array as the event stores it.
struct GcalRecurrence {
    rule: Option<String>,
    exdates: Vec<jiff::Timestamp>,
    rdates: Vec<jiff::Timestamp>,
}

fn apply_event_patch(
    event: &mut Event,
    body: &Value,
    quirks: super::Quirks,
) -> Result<(), Box<Response>> {
    let obj = body.as_object().ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "patch must be a JSON object",
            "badRequest",
        ))
    })?;
    if let Some(value) = obj.get("transparency") {
        event.availability = google_availability(value, event.availability)?;
    }
    if let Some(value) = obj.get("visibility") {
        event.privacy = google_privacy(value, event.privacy)?;
    }
    if let Some(value) = obj.get("status") {
        crate::fixture::EventStatus::apply_json(&mut event.status, parse_status(value)?);
    }
    if let Some(s) = obj.get("summary").and_then(Value::as_str) {
        event.subject = s.to_string();
    }
    if let Some(v) = obj.get("description") {
        event.body_text = v.as_str().map(str::to_string);
    }
    if let Some(v) = obj.get("location") {
        event.location = v.as_str().map(str::to_string);
    }
    // PATCH semantics: each supplied half replaces its side, an absent
    // half keeps the stored one. A supplied half that does not parse
    // is refused, as on create - silently keeping the old time would
    // report success for a write that did not happen. The halves must
    // agree on timed vs all-day.
    if obj.contains_key("start") || obj.contains_key("end") {
        let bad = |what: &str| {
            Box::new(error(
                StatusCode::BAD_REQUEST,
                &format!("{what} malformed"),
                "badRequest",
            ))
        };
        let start = match obj.get("start") {
            Some(v) => Some(parse_when(v).ok_or_else(|| bad("start"))?),
            None => None,
        };
        let end = match obj.get("end") {
            Some(v) => Some(parse_when(v).ok_or_else(|| bad("end"))?),
            None => None,
        };
        let all_day = start
            .as_ref()
            .or(end.as_ref())
            .map_or(event.is_all_day, |w| w.all_day);
        if start.as_ref().is_some_and(|w| w.all_day != all_day)
            || end.as_ref().is_some_and(|w| w.all_day != all_day)
            || (start.is_none() || end.is_none()) && all_day != event.is_all_day
        {
            return Err(bad("start / end (mixed timed and all-day)"));
        }
        // The event keeps one zone (`Event::time_zone`). A supplied start
        // that names a `timeZone` replaces it (`UTC` = none); one spelled
        // with only an offset keeps it, since an absolute instant says
        // nothing about the zone a series recurs in. An end in another
        // zone resolves to its own instant.
        let zone = match &start {
            Some(w) if w.named => w.zone.clone(),
            _ => event.time_zone.clone(),
        };
        let zone_moved = zone != event.time_zone || all_day != event.is_all_day;
        // An all-day event keeps the frame a Graph write gave its dates
        // (`Event::time_zone`); Google dates carry no zone to replace it.
        // A flip to all-day starts with none.
        event.time_zone = match (all_day, event.is_all_day) {
            // A timed event never stores UTC as a zone; an all-day frame
            // carried into a flip back may be one.
            (false, _) => zone.filter(|z| z != "UTC"),
            (true, true) => event.time_zone.clone(),
            (true, false) => None,
        };
        if event.is_all_day != all_day {
            event.end_spelling = Default::default();
        }
        event.is_all_day = all_day;
        // Google writes ends as instants: an end in the patch replaces a
        // written duration; a start moved alone carries it along.
        if let Some(w) = &end {
            event.end = w.at;
            event.duration = None;
            event.end_spelling = Default::default();
        }
        match start {
            // A written clock is kept only in the zone the event keeps
            // (a named start sets that zone).
            Some(w) => event.set_written_start(w.at, w.written.filter(|_| w.named)),
            // A zone or kind change re-reads the start in its new frame.
            None if zone_moved => {
                event.written_start = None;
                event.start_spelling = Default::default();
            }
            None => {}
        }
        if end.is_none() && event.recompute_end().is_none() {
            return Err(bad("start (duration out of range)"));
        }
        check_interval(event.start, event.end, event.is_all_day, quirks)?;
    }
    if let Some(attendees) = parse_attendees(obj.get("attendees"), quirks)? {
        event.participants = crate::fixture::replace_mailbox_attendees(
            attendees,
            &event.participants,
            |row, old| row.graph_type() == old.graph_type(),
            |new, old| new.as_google() == old.as_google(),
        );
    }
    // The calendar PATCH accepts an organizer in the same address
    // shape as event creation.
    if let Some(value) = obj.get("organizer") {
        if let Some(mut organizer) = parse_organizer(value, quirks)? {
            if let Some(prior) = event.organizer() {
                organizer.carry_dav_spelling(&prior.address);
            }
            if let Some(old) = event.participants.iter_mut().find(|row| row.owner) {
                if old.address.key() == organizer.key() {
                    old.address = organizer;
                } else {
                    old.owner = false;
                    event.participants.retain(EventParticipant::attends);
                    event.participants = crate::fixture::join_organizer(
                        std::mem::take(&mut event.participants),
                        Some(EventParticipant::organizer(organizer)),
                    );
                }
            } else {
                event.participants = crate::fixture::join_organizer(
                    std::mem::take(&mut event.participants),
                    Some(EventParticipant::organizer(organizer)),
                );
            }
        } else if event
            .organizer()
            .is_some_and(|row| row.address.mailbox().is_some())
        {
            for row in &mut event.participants {
                row.owner = false;
            }
            event.participants.retain(EventParticipant::attends);
        }
    }
    // A null clears recurrence, an array replaces it and omission keeps it.
    if let Some(v) = obj.get("recurrence") {
        if v.is_null() {
            event.recurrence_rule = None;
            event.recurrence_exdates.clear();
            event.recurrence_rdates.clear();
        } else {
            let r = parse_gcal_recurrence(v, event.is_all_day).map_err(|m| invalid(&m))?;
            event.recurrence_rule = r.rule;
            event.recurrence_exdates = r.exdates;
            event.recurrence_rdates = r.rdates;
        }
    }
    Ok(())
}

fn invalid(message: &str) -> Box<Response> {
    Box::new(error(StatusCode::BAD_REQUEST, message, "invalid"))
}

/// Compare resolved instants (date labels for all-day events). On PATCH
/// the end may have moved with a duration inherited from another protocol.
fn check_interval(
    start: jiff::Timestamp,
    end: jiff::Timestamp,
    all_day: bool,
    quirks: super::Quirks,
) -> Result<(), Box<Response>> {
    if end < start && !quirks.allow_reversed_spans {
        return Err(invalid("the event ends before it starts"));
    }
    if all_day && end == start && !quirks.allow_zero_day_events {
        return Err(invalid("an all-day event must span at least one day"));
    }
    Ok(())
}

/// A create's `start` / `end`: both instants, the all-day flag, and the
/// zone the event stores (`Event::time_zone`). The fixture keeps one
/// zone per event where Google has one per half; the start's is the one
/// Google expands a recurrence in, so it is the one kept, and an end in
/// another zone still resolves to its own instant. `None` when either
/// half is missing or malformed or the halves disagree on timed vs
/// all-day.
fn parse_event_times(start: Option<&Value>, end: Option<&Value>) -> Option<(When, When)> {
    let s = parse_when(start?)?;
    let e = parse_when(end?)?;
    if s.all_day != e.all_day {
        return None;
    }
    Some((s, e))
}

/// One parsed `EventDateTime`.
struct When {
    at: jiff::Timestamp,
    all_day: bool,
    /// The stored zone name its `timeZone` names (`None`: absent or UTC).
    zone: Option<String>,
    /// Whether it carried a `timeZone` at all.
    named: bool,
    /// The written wall clock when it fell in a gap of `zone` (no offset
    /// given, so the digits were read in the named zone).
    written: Option<jiff::civil::DateTime>,
}

/// One `EventDateTime`: a timed `dateTime` (see [`parse_date_time`])
/// or an all-day `date` (midnight UTC), with the all-day flag.
fn parse_when(v: &Value) -> Option<When> {
    if v.get("dateTime").is_some() {
        let (at, tz, written) = parse_date_time(v)?;
        let zone = tz.as_ref().and_then(crate::timeutil::stored_zone_name);
        return Some(When {
            at,
            all_day: false,
            zone,
            named: tz.is_some(),
            written,
        });
    }
    let d = v.get("date").and_then(Value::as_str)?;
    let at = crate::timeutil::utc_midnight(jiff::civil::Date::strptime("%Y-%m-%d", d).ok()?)?;
    Some(When {
        at,
        all_day: true,
        zone: None,
        named: false,
        written: None,
    })
}

/// A Google `EventDateTime`'s instant. Per the Calendar v3 contract
/// `dateTime` is RFC 3339 and "a time zone offset is required unless a
/// time zone is explicitly specified in `timeZone`": an offset on
/// `dateTime` wins, else the wall-clock reading is placed in the IANA
/// `timeZone` (resolved through the bundled tzdb). Neither, or an
/// unknown zone, is `None` - never a silent UTC reading. The fraction
/// is kept. Returns the named zone alongside, for the event to store,
/// and the written wall clock when it fell in a gap of that zone.
type GcalDateTime = (
    jiff::Timestamp,
    Option<jiff::tz::TimeZone>,
    Option<jiff::civil::DateTime>,
);

fn parse_date_time(v: &Value) -> Option<GcalDateTime> {
    let s = v.get("dateTime")?.as_str()?;
    let p = crate::timeutil::parse_wire_parts(s).ok()?;
    // A present `timeZone` must be a known IANA id string even when the
    // offset wins, so a bad zone is never accepted just because unused.
    let tz = match v.get("timeZone") {
        None => None,
        Some(z) => Some(crate::timeutil::resolve_zone(
            z.as_str()?,
            crate::timeutil::ZoneIds::Iana,
        )?),
    };
    if let Some(ts) = p.instant() {
        return Some((ts, tz, None));
    }
    let (at, written) = crate::timeutil::written_instant(p.civil, Some(tz.as_ref()?))?;
    Some((at, tz, written))
}

fn parse_address(v: &Value) -> Option<CalendarAddress> {
    let email = v.get("email").and_then(Value::as_str)?.to_string();
    let name = v
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::to_string);
    CalendarAddress::from_mailbox(email, name)
}

fn parse_organizer(
    value: &Value,
    quirks: super::Quirks,
) -> Result<Option<CalendarAddress>, Box<Response>> {
    let address = parse_address(value);
    if address.is_none() && !value.is_null() && !quirks.drop_invalid_organizer {
        return Err(invalid("organizer requires a valid email address"));
    }
    Ok(address)
}

/// None leaves a PATCH roster inherited or unchanged. Even an array
/// whose entries are all skipped is a replacement.
fn parse_attendees(
    value: Option<&Value>,
    quirks: super::Quirks,
) -> Result<Option<Vec<EventParticipant>>, Box<Response>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(entries) = value.as_array() else {
        if quirks.ignore_non_array_attendees {
            return Ok(None);
        }
        return Err(invalid("attendees must be an array"));
    };
    let mut attendees = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        if let Some(row) = parse_attendee(entry) {
            attendees.push(row);
        } else if !quirks.skip_invalid_attendees {
            return Err(invalid(&format!(
                "attendees[{i}] requires a valid email address"
            )));
        }
    }
    Ok(Some(attendees))
}

/// Parse a Google Calendar attendee: the `{email, displayName}`
/// address plus `responseStatus` (`needsAction` / `accepted` /
/// `declined` / `tentative`).
fn parse_attendee(v: &Value) -> Option<EventParticipant> {
    let address = parse_address(v)?;
    let status = v
        .get("responseStatus")
        .and_then(Value::as_str)
        .and_then(ParticipationStatus::parse)
        .unwrap_or_default();
    let mut row = EventParticipant {
        status,
        ..EventParticipant::new(address)
    };
    if v.get("optional") == Some(&Value::Bool(true)) {
        row.roles = std::collections::BTreeSet::from(["optional".into()]);
    }
    if v.get("resource") == Some(&Value::Bool(true)) {
        row.kind = Some("resource".into());
    }
    Some(row)
}

// Err is a `Response` (large); boxing would force every `?`
// caller to unbox. Allow rather than reshape the helper.
#[allow(clippy::result_large_err)]
async fn parse_json_body(body: crate::web::Body) -> Result<Value, Response> {
    let bytes = match crate::web::to_bytes(body, 1_048_576).await {
        Ok(b) => b,
        Err(e) => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                &format!("failed to read body: {e}"),
                "badRequest",
            ));
        }
    };
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        error(
            StatusCode::BAD_REQUEST,
            &format!("body is not JSON: {e}"),
            "invalidRequest",
        )
    })
}

// ── shared helpers ──────────────────────────────────────────────────

fn encode_page_token(offset: usize) -> String {
    format!("p.{offset}")
}

fn parse_page_token(t: Option<&str>) -> Option<usize> {
    t?.strip_prefix("p.")?.parse().ok()
}
