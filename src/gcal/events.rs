//! Google Calendar v3 calendar list + events handlers.
//!
//! Projection follows
//! `<ratatoskr>/crates/calendar/src/google.rs`'s deserialiser
//! shape (camelCase `dateTime` / `timeZone`, etc.). Mutations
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
//! - Token unknown / evicted: HTTP 410 (`reason:
//!   "fullSyncRequired"`). ratatoskr's `google_calendar_sync_
//!   events_impl` matches on `"410"` or `"sync token"` to fall
//!   back to a full re-sync.

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete as delete_route, get},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{
    Address, Calendar, Event, EventAttendee, Fixture, MutationDiff, ParticipationStatus,
};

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
            get(get_event)
                .patch(patch_event)
                .delete(delete_event_route()),
        )
        .route(
            "/calendar/v3/calendars/{calendar}/events/{event}/move",
            axum::routing::post(move_event),
        )
}

// Workaround: axum's `MethodRouter::delete` re-exports clash with
// our `delete_route` rename above. Wrap the handler so the axum
// re-export resolves correctly via the `routing` import.
fn delete_event_route() -> axum::routing::MethodRouter<AppState> {
    delete_route(delete_event)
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
    _single_events: Option<bool>,
    #[serde(default, rename = "maxResults")]
    max_results: Option<usize>,
    #[serde(default, rename = "orderBy")]
    order_by: Option<String>,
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
    Value::Object(obj)
}

/// 403 for a write the calendar's `accessRole` does not allow (Google
/// answers `requiredAccessLevel`). bifrost derives its own write
/// capability from the role, so a mock that accepted the write would
/// let a test pass that the real server fails.
fn require_writable(fix: &Fixture, account_id: &str, calendar: &str) -> Result<(), Response> {
    let writable = fix
        .calendars_for(account_id)
        .find(|c| c.id == calendar)
        .is_none_or(|c| c.access_role.can_write_events());
    if writable {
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
/// the event through any protocol and never returns to an old value. It
/// is what bifrost hands back as `If-Match` on PATCH and DELETE.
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
        Ok(())
    }) {
        return o;
    }

    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    if !fixture.calendars_for(&account_id).any(|c| c.id == calendar) {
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
    //   ratatoskr's `:189-200` cancelled-routing branch reads
    //   these to drop deleted events from local DB.
    // - unknown / evicted token: HTTP 410 with reason
    //   `fullSyncRequired`. ratatoskr's recovery path matches on
    //   `"410"` or `"sync token"` substrings to drop the saved
    //   token and retry without it.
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

    // Non-delta windowed pull (bifrost's `events_in_range`): no
    // syncToken, `timeMin` / `timeMax` bound the window and
    // `orderBy=startTime` requests start-ordered results. Keep events
    // overlapping `[timeMin, timeMax)`; an absent bound is open on that
    // side. The overlap stays coarse (bifrost re-filters client-side),
    // matching the Graph / JMAP calendar mocks. A supplied bound that
    // is not RFC 3339 with an offset is a 400, as Google answers -
    // reading it as open would widen the result and hide the client's
    // bad timestamp.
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
    let mut all: Vec<&Event> = fixture
        .events_for(&account_id)
        .filter(|e| e.calendar_id == calendar)
        .filter(|e| event_in_window(e, time_min, time_max))
        .collect();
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
    let items: Vec<Value> = all[offset..end]
        .iter()
        .map(|e| serialize_event(&fixture, e))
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
    } else {
        body.insert(
            "nextSyncToken".into(),
            Value::String(fixture.state_for(&account_id).to_string()),
        );
    }
    ok_json(Value::Object(body))
}

/// Google Calendar tombstone shape: a calendar#event with
/// `status: "cancelled"` and only the id present. Per
/// `<ratatoskr>/crates/calendar/src/google.rs:189-200`, the
/// cancelled-status branch routes the id to deleted_remote_ids
/// and drops the row.
fn cancelled_tombstone(id: &str) -> Value {
    json!({
        "kind": "calendar#event",
        "id": id,
        "status": "cancelled",
    })
}

fn serialize_event(fix: &Fixture, e: &Event) -> Value {
    let mut obj = Map::new();
    obj.insert("kind".into(), Value::String("calendar#event".into()));
    obj.insert("id".into(), Value::String(e.id.clone()));
    obj.insert(
        "iCalUID".into(),
        Value::String(format!("{}@saehrimnir.test", e.id)),
    );
    obj.insert("etag".into(), Value::String(event_etag(fix, e)));
    obj.insert("status".into(), Value::String("confirmed".into()));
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

    if let Some(org) = &e.organizer {
        let mut o = Map::new();
        o.insert("email".into(), Value::String(org.email.clone()));
        if let Some(n) = &org.name {
            o.insert("displayName".into(), Value::String(n.clone()));
        }
        obj.insert("organizer".into(), Value::Object(o));
    }
    if !e.attendees.is_empty() {
        let attendees: Vec<Value> = e
            .attendees
            .iter()
            .map(|a| {
                let mut m = Map::new();
                m.insert("email".into(), Value::String(a.address.email.clone()));
                if let Some(n) = &a.address.name {
                    m.insert("displayName".into(), Value::String(n.clone()));
                }
                m.insert(
                    "responseStatus".into(),
                    Value::String(a.status.as_google().into()),
                );
                Value::Object(m)
            })
            .collect();
        obj.insert("attendees".into(), Value::Array(attendees));
    }
    // Google Calendar v3 emits a `recurrence` array carrying the
    // full iCal RRULE / EXDATE / RDATE lines verbatim (per
    // developers.google.com/calendar/api/v3/reference/events). v0
    // emits RRULE first, then one EXDATE per excluded date so the
    // wire ordering is stable for byte-deterministic snapshots. The
    // RRULE UNTIL is lowered to the kind of the event's start
    // (`recurrence::lower_rrule`). Google echoes recurrence lines as the
    // client wrote them, and bifrost writes (and reads back, by literal
    // `EXDATE:` prefix) parameter-less values, so an exclusion is served
    // in that form: a bare date for an all-day series, else UTC, which is
    // exact for a zoned series too. The parameterised forms are accepted
    // on write.
    if e.recurrence_rule.is_some() || !e.recurrence_exdates.is_empty() {
        let zone = e.zone();
        let mut rec: Vec<Value> = Vec::new();
        if let Some(r) = &e.recurrence_rule {
            let lowered = crate::recurrence::lower_rrule(r, e.is_all_day, zone.as_ref());
            rec.push(Value::String(format!("RRULE:{lowered}")));
        }
        for ex in &e.recurrence_exdates {
            let value = if e.is_all_day {
                ex.strftime("%Y%m%d").to_string()
            } else {
                ex.strftime("%Y%m%dT%H%M%SZ").to_string()
            };
            rec.push(Value::String(format!("EXDATE:{value}")));
        }
        obj.insert("recurrence".into(), Value::Array(rec));
    }
    Value::Object(obj)
}

fn serialize_event_times(e: &Event) -> (Value, Value) {
    if e.is_all_day {
        let start = json!({"date": e.start.strftime("%Y-%m-%d").to_string()});
        let end = json!({"date": e.end.strftime("%Y-%m-%d").to_string()});
        (start, end)
    } else {
        // `dateTime` is an absolute RFC 3339 instant; `timeZone` is the
        // zone the event was written in, the one Google expands a
        // recurrence in (so a weekly 09:00 Oslo series keeps 09:00
        // across DST). UTC for an event that has none.
        let zone = e.time_zone.as_deref().unwrap_or("UTC");
        // A stored fraction is printed (the write paths keep it).
        let start = json!({
            "dateTime": e.start.to_string(),
            "timeZone": zone,
        });
        let end = json!({
            "dateTime": e.end.to_string(),
            "timeZone": zone,
        });
        (start, end)
    }
}

/// Parse a Google Calendar range bound (`timeMin` / `timeMax`) as a
/// strict RFC 3339 instant; Google requires the offset here, and
/// bifrost always sends one (`Z` or `+HH:MM`). `None` - which the
/// caller turns into a 400 - for an offsetless value or any shape
/// outside strict RFC 3339. Google documents that milliseconds on these
/// bounds are ignored, so the fraction is dropped here (unlike the
/// other client bounds, which keep theirs).
fn parse_range_bound(s: &str) -> Option<jiff::Timestamp> {
    let ts = crate::timeutil::parse_wire_instant(s).ok()?;
    jiff::Timestamp::from_second(ts.as_second()).ok()
}

/// Half-open overlap test against `[min, max)`; an absent bound is open
/// on that side.
fn event_in_window(e: &Event, min: Option<jiff::Timestamp>, max: Option<jiff::Timestamp>) -> bool {
    if let Some(m) = min
        && e.end <= m
    {
        return false;
    }
    if let Some(m) = max
        && e.start >= m
    {
        return false;
    }
    true
}

// ── single-event get ────────────────────────────────────────────────

/// `GET /calendar/v3/calendars/{calendar}/events/{event}` - the
/// per-event read bifrost's `event_get` drives. 404 (`notFound`) when
/// the event is absent from the calendar.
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
    match fixture
        .events_for(&account_id)
        .find(|e| e.id == event_id && e.calendar_id == calendar)
    {
        Some(e) => ok_json(serialize_event(&fixture, e)),
        None => error(
            StatusCode::NOT_FOUND,
            &format!("event {event_id:?} not in calendar {calendar:?}"),
            "notFound",
        ),
    }
}

// ── mutations ───────────────────────────────────────────────────────

async fn create_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(calendar): Path<String>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: axum::body::Body,
) -> Response {
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("POST /calendar/v3/calendars/{calendar}/events"),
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
    if !fix.calendars_for(&account_id).any(|c| c.id == calendar) {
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
    let server_id = event.id.clone();
    let view = event.clone();
    let _ = fix.mutate(|f| {
        f.events.push(event);
        MutationDiff {
            event_created: vec![server_id.clone()],
            ..Default::default()
        }
    });
    (StatusCode::OK, axum::Json(serialize_event(&fix, &view))).into_response()
}

async fn patch_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((calendar, event_id)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: axum::body::Body,
) -> Response {
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("PATCH /calendar/v3/calendars/{calendar}/events/{event_id}"),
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
    let Some(idx) = event_index(&fix, &account_id, &calendar, &event_id) else {
        return event_not_found(&calendar, &event_id);
    };
    // Role, then version, under the guard that commits (bifrost's field
    // patch and its RSVP both send `If-Match`).
    if let Err(resp) = require_writable(&fix, &account_id, &calendar)
        .and_then(|()| check_if_match(&headers, &fix, &fix.events[idx]))
    {
        return resp;
    }
    let mut clone = fix.events[idx].clone();
    if let Err(resp) = apply_event_patch(&mut clone, &parsed) {
        return *resp;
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
    headers: HeaderMap,
    Path((calendar, event_id)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    state.shared.request_log.record_with_conn(
        "gcal",
        format!("DELETE /calendar/v3/calendars/{calendar}/events/{event_id}"),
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
    let Some(idx) = event_index(&fix, &account_id, &calendar, &event_id) else {
        return event_not_found(&calendar, &event_id);
    };
    if let Err(resp) = require_writable(&fix, &account_id, &calendar)
        .and_then(|()| check_if_match(&headers, &fix, &fix.events[idx]))
    {
        return resp;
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

/// `POST /calendar/v3/calendars/{calendar}/events/{event}/move?destination=X`,
/// Google `events.move`, which bifrost issues when an update names a
/// different calendar, then PATCHes the event at the destination under
/// the SAME event id. Returns the moved event.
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
        format!("POST /calendar/v3/calendars/{calendar}/events/{event_id}/move"),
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
    let Some(idx) = event_index(&fix, &account_id, &calendar, &event_id) else {
        return event_not_found(&calendar, &event_id);
    };
    if !fix.calendars_for(&account_id).any(|c| c.id == destination) {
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
    if let Some(org) = &fix.events[idx].organizer
        && owner
            .as_deref()
            .is_none_or(|o| !o.eq_ignore_ascii_case(&org.email))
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

    let (start, end, is_all_day, time_zone) = parse_event_times(obj.get("start"), obj.get("end"))
        .ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "start / end missing, malformed or in different time zones",
            "badRequest",
        ))
    })?;

    let organizer = obj.get("organizer").and_then(parse_address);
    let attendees: Vec<EventAttendee> = obj
        .get("attendees")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_attendee).collect())
        .unwrap_or_default();

    let id = fix.mint_event_id();
    let account_id = fix
        .calendars
        .iter()
        .find(|c| c.id == calendar)
        .map(|c| c.account_id.clone())
        .unwrap_or_else(|| fix.primary_account().id.clone());
    let (recurrence_rule, recurrence_exdates) = match obj.get("recurrence") {
        None | Some(Value::Null) => (None, Vec::new()),
        Some(v) => parse_gcal_recurrence(v, is_all_day)
            .map_err(|m| Box::new(error(StatusCode::BAD_REQUEST, &m, "invalid")))?,
    };
    Ok(Event {
        id,
        account_id,
        calendar_id: calendar.to_string(),
        subject: summary,
        body_preview: None,
        body_text: description,
        start,
        end,
        location,
        organizer,
        attendees,
        is_all_day,
        recurrence_rule,
        recurrence_exdates,
        // The written zone anchors the event (`Event::time_zone`). No
        // reminder / raw-ical authoring on this path; the static
        // `[[event]]` fixture shape is the way to stage those.
        time_zone,
        reminders: Vec::new(),
        raw_ical: None,
    })
}

/// Read Google Calendar's `recurrence: ["RRULE:...", "EXDATE:...",
/// "RDATE:..."]` array, each entry one iCalendar content line, for an
/// event that is `all_day`. The RRULE is stored as written (CalDAV and
/// the fixture both keep the canonical form) after the RFC 5545 checks
/// against the start's kind (`recurrence::check_written_rule`: a DATE
/// start takes a DATE `UNTIL`, a timed one a UTC `UNTIL`). EXDATE lines
/// are read with their parameters, `TZID` and `VALUE=DATE` included
/// (`recurrence::parse_exdate`). A malformed RRULE or EXDATE refuses the
/// write; an RDATE, which the model has no slot for, is refused too
/// rather than dropped.
fn parse_gcal_recurrence(
    v: &Value,
    all_day: bool,
) -> Result<(Option<String>, Vec<jiff::Timestamp>), String> {
    use crate::recurrence::StartKind;
    let arr = v
        .as_array()
        .ok_or("recurrence must be an array of iCalendar lines")?;
    let mut rrule: Option<String> = None;
    let mut exdates: Vec<jiff::Timestamp> = Vec::new();
    for entry in arr {
        let s = entry.as_str().ok_or("recurrence entries must be strings")?;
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
                exdates.extend(crate::recurrence::parse_exdate(
                    &cl.params, cl.value, all_day,
                )?);
            }
            other => return Err(format!("recurrence property {other} is not stored")),
        }
    }
    Ok((rrule, exdates))
}

fn apply_event_patch(event: &mut Event, body: &Value) -> Result<(), Box<Response>> {
    let obj = body.as_object().ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "patch must be a JSON object",
            "badRequest",
        ))
    })?;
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
        if let Some(w) = start {
            event.start = w.at;
        }
        if let Some(w) = end {
            event.end = w.at;
        }
        event.is_all_day = all_day;
        event.time_zone = zone.filter(|_| !all_day);
    }
    if let Some(arr) = obj.get("attendees").and_then(Value::as_array) {
        event.attendees = arr.iter().filter_map(parse_attendee).collect();
    }
    // Real Google Calendar clients can repoint `organizer` on a
    // PATCH (with appropriate ACLs); ratatoskr does not currently
    // exercise this, but parsing it through keeps the gcal patch
    // surface symmetric with create. Graph deliberately ignores
    // `organizer` on patch (Microsoft Graph clients can't
    // repoint), so the divergence between the two surfaces is
    // intentional.
    if let Some(v) = obj.get("organizer") {
        event.organizer = parse_address(v);
    }
    // A PATCH carrying `recurrence: null` clears recurrence on the
    // event; an array replaces it; any other shape silently leaves
    // the existing fields alone (matches real gcal's PATCH semantics
    // where absent / null clears).
    if let Some(v) = obj.get("recurrence") {
        if v.is_null() {
            event.recurrence_rule = None;
            event.recurrence_exdates.clear();
        } else {
            let (rrule, exdates) = parse_gcal_recurrence(v, event.is_all_day)
                .map_err(|m| Box::new(error(StatusCode::BAD_REQUEST, &m, "invalid")))?;
            event.recurrence_rule = rrule;
            event.recurrence_exdates = exdates;
        }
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
type ParsedTimes = (jiff::Timestamp, jiff::Timestamp, bool, Option<String>);

fn parse_event_times(start: Option<&Value>, end: Option<&Value>) -> Option<ParsedTimes> {
    let s = parse_when(start?)?;
    let e = parse_when(end?)?;
    if s.all_day != e.all_day {
        return None;
    }
    let zone = s.zone.filter(|_| !s.all_day);
    Some((s.at, e.at, s.all_day, zone))
}

/// One parsed `EventDateTime`.
struct When {
    at: jiff::Timestamp,
    all_day: bool,
    /// The stored zone name its `timeZone` names (`None`: absent or UTC).
    zone: Option<String>,
    /// Whether it carried a `timeZone` at all.
    named: bool,
}

/// One `EventDateTime`: a timed `dateTime` (see [`parse_date_time`])
/// or an all-day `date` (midnight UTC), with the all-day flag.
fn parse_when(v: &Value) -> Option<When> {
    if v.get("dateTime").is_some() {
        let (at, tz) = parse_date_time(v)?;
        let zone = tz.as_ref().and_then(crate::timeutil::stored_zone_name);
        return Some(When {
            at,
            all_day: false,
            zone,
            named: tz.is_some(),
        });
    }
    let d = v.get("date").and_then(Value::as_str)?;
    let at = crate::timeutil::utc_midnight(jiff::civil::Date::strptime("%Y-%m-%d", d).ok()?)?;
    Some(When {
        at,
        all_day: true,
        zone: None,
        named: false,
    })
}

/// A Google `EventDateTime`'s instant. Per the Calendar v3 contract
/// `dateTime` is RFC 3339 and "a time zone offset is required unless a
/// time zone is explicitly specified in `timeZone`": an offset on
/// `dateTime` wins, else the wall-clock reading is placed in the IANA
/// `timeZone` (resolved through the bundled tzdb). Neither, or an
/// unknown zone, is `None` - never a silent UTC reading. The fraction
/// is kept. Returns the named zone alongside, for the event to store.
fn parse_date_time(v: &Value) -> Option<(jiff::Timestamp, Option<jiff::tz::TimeZone>)> {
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
        return Some((ts, tz));
    }
    let at = crate::timeutil::local_to_instant(p.civil, tz.as_ref()?)?;
    Some((at, tz))
}

fn parse_address(v: &Value) -> Option<Address> {
    let email = v.get("email").and_then(Value::as_str)?.to_string();
    let name = v
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(Address { email, name })
}

/// Parse a Google Calendar attendee: the `{email, displayName}`
/// address plus `responseStatus` (`needsAction` / `accepted` /
/// `declined` / `tentative`). This is the slot bifrost's RSVP round
/// trip mutates: it GETs the event, flips the self attendee's
/// `responseStatus`, and PATCHes the whole `attendees[]` back.
fn parse_attendee(v: &Value) -> Option<EventAttendee> {
    let address = parse_address(v)?;
    let status = v
        .get("responseStatus")
        .and_then(Value::as_str)
        .and_then(ParticipationStatus::parse)
        .unwrap_or_default();
    Some(EventAttendee { address, status })
}

// Err is an axum `Response` (large); boxing would force every `?`
// caller to unbox. Allow rather than reshape the helper.
#[allow(clippy::result_large_err)]
async fn parse_json_body(body: axum::body::Body) -> Result<Value, Response> {
    let bytes = match axum::body::to_bytes(body, 1_048_576).await {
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
