//! Microsoft Graph calendar endpoints.
//!
//! Implements the subset of `/v1.0/me/calendars/...` and
//! `/v1.0/me/events/...` (plus the parallel
//! `/v1.0/users/{userId}/...` paths) ratatoskr's Graph calendar
//! client exercises. v0 covers:
//!
//! - `GET    /calendars` (list).
//! - `GET    /calendars/{id}` (single).
//! - `GET    /calendars/{id}/events` (list events).
//! - `GET    /calendars/{id}/calendarView/delta`.
//! - `GET    /events/{id}` (single).
//! - `POST   /calendars/{id}/events` (create).
//! - `PATCH  /events/{id}` (update).
//! - `DELETE /events/{id}` (drop).
//!
//! Stage 3 of the multi-account refactor routes per-account on
//! this surface: `/v1.0/me/...` scopes to the primary;
//! `/v1.0/users/{userId}/...` scopes to the named declared
//! account (`me` aliases primary; unknown user returns 404).
//! Folder-agnostic `/events/{id}` looks up the event within the
//! resolved account; mutations land on the calendar's account.
//!
//! Mutations land via `Fixture::mutate` and record
//! `event_created` / `event_updated` / `event_destroyed`
//! transitions so subsequent `calendarView/delta` calls walk
//! them.

use axum::{
    Router,
    body::Body as AxumBody,
    extract::{Path, RawQuery, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Map, Value, json};

use super::{AppState, error, odata, ok_json};
use crate::fixture::{
    Calendar, CalendarAddress, Event, EventParticipant, Fixture, MutationDiff, ParticipationStatus,
};

const EVENTS_DEFAULT_TOP: u32 = 50;
const EVENTS_MAX_TOP: u32 = 256;

pub fn router() -> Router<AppState> {
    Router::new()
        // /me/...
        .route("/v1.0/me/calendars", get(list_calendars_me))
        .route("/v1.0/me/calendars/{calendar}", get(get_calendar_me))
        .route(
            "/v1.0/me/calendars/{calendar}/events",
            get(list_events_me).post(create_event_me),
        )
        .route(
            "/v1.0/me/calendars/{calendar}/calendarView/delta",
            get(delta_events_me),
        )
        .route(
            "/v1.0/me/calendars/{calendar}/calendarView",
            get(calendar_view_me),
        )
        .route(
            "/v1.0/me/events/{event}",
            get(get_event_me)
                .patch(patch_event_me)
                .delete(delete_event_me),
        )
        .route("/v1.0/me/events/{event}/{action}", post(rsvp_me))
        // Calendar-scoped event addressing. The client's event
        // updates, deletes and RSVPs target the
        // calendar-scoped URL, so these mirror the mailbox-scoped
        // routes above. The inner handlers resolve the event by id
        // within the account, so the `{calendar}` segment is
        // informational.
        .route(
            "/v1.0/me/calendars/{calendar}/events/{event}",
            get(get_event_cal_me)
                .patch(patch_event_cal_me)
                .delete(delete_event_cal_me),
        )
        .route(
            "/v1.0/me/calendars/{calendar}/events/{event}/{action}",
            post(rsvp_cal_me),
        )
        // /users/{user}/...
        .route("/v1.0/users/{user}/calendars", get(list_calendars_user))
        .route(
            "/v1.0/users/{user}/calendars/{calendar}",
            get(get_calendar_user),
        )
        .route(
            "/v1.0/users/{user}/calendars/{calendar}/events",
            get(list_events_user).post(create_event_user),
        )
        .route(
            "/v1.0/users/{user}/calendars/{calendar}/calendarView/delta",
            get(delta_events_user),
        )
        .route(
            "/v1.0/users/{user}/calendars/{calendar}/calendarView",
            get(calendar_view_user),
        )
        .route(
            "/v1.0/users/{user}/events/{event}",
            get(get_event_user)
                .patch(patch_event_user)
                .delete(delete_event_user),
        )
        .route(
            "/v1.0/users/{user}/events/{event}/{action}",
            post(rsvp_user),
        )
        .route(
            "/v1.0/users/{user}/calendars/{calendar}/events/{event}",
            get(get_event_cal_user)
                .patch(patch_event_cal_user)
                .delete(delete_event_cal_user),
        )
        .route(
            "/v1.0/users/{user}/calendars/{calendar}/events/{event}/{action}",
            post(rsvp_cal_user),
        )
}

// ── /me/ wrappers ───────────────────────────────────────────────────

async fn list_calendars_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_calendars_impl(state, &account_id, headers, q).await
}

async fn get_calendar_me(State(state): State<AppState>, Path(calendar): Path<String>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_calendar_impl(state, &account_id, &calendar).await
}

async fn list_events_me(
    State(state): State<AppState>,
    Path(calendar): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_events_impl(state, &account_id, &calendar, raw_query, true).await
}

async fn calendar_view_me(
    State(state): State<AppState>,
    Path(calendar): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    calendar_view_impl(state, &account_id, &calendar, raw_query, true).await
}

async fn delta_events_me(
    State(state): State<AppState>,
    Path(calendar): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delta_events_impl(state, &account_id, &calendar, headers, raw_query, true).await
}

async fn rsvp_me(
    State(state): State<AppState>,
    Path((event, action)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    rsvp_impl(
        state,
        &account_id,
        None,
        &event,
        &action,
        true,
        connection_id,
    )
    .await
}

async fn rsvp_user(
    State(state): State<AppState>,
    Path((user, event, action)): Path<(String, String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    rsvp_impl(
        state,
        &account_id,
        None,
        &event,
        &action,
        false,
        connection_id,
    )
    .await
}

/// Calendar-scoped RSVP wrapper. The client addresses
/// event actions at the calendar-scoped URL
/// (`/calendars/{cal}/events/{id}/{action}`), not the mailbox-scoped
/// one. The event must live in that calendar (`resolve_target`).
async fn rsvp_cal_me(
    State(state): State<AppState>,
    Path((calendar, event, action)): Path<(String, String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    rsvp_impl(
        state,
        &account_id,
        Some(&calendar),
        &event,
        &action,
        true,
        connection_id,
    )
    .await
}

async fn rsvp_cal_user(
    State(state): State<AppState>,
    Path((user, calendar, event, action)): Path<(String, String, String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    rsvp_impl(
        state,
        &account_id,
        Some(&calendar),
        &event,
        &action,
        false,
        connection_id,
    )
    .await
}

/// `POST /v1.0/me/events/{id}/{accept|decline|tentativelyAccept}` (and
/// the calendar-scoped `/calendars/{cal}/events/{id}/{action}` form) -
/// RSVP to a meeting invite. Durably
/// records the authenticated user's participation status against its
/// own attendee record (the attendee whose address is the account's
/// own, `account.name` per the Graph `mail` convention), so a
/// follow-up read observes both `attendees[].status.response` and
/// the caller's top-level `responseStatus.response`. Records an
/// `event_updated` transition when the status actually moves. Returns
/// 202 Accepted. Unknown action -> 400, unknown event -> 404.
async fn rsvp_impl(
    state: AppState,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
    action: &str,
    me_path: bool,
    connection_id: Option<u64>,
) -> Response {
    let target = match action {
        "accept" => ParticipationStatus::Accepted,
        "decline" => ParticipationStatus::Declined,
        "tentativelyAccept" => ParticipationStatus::Tentative,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "ErrorInvalidRequest",
                &format!("unsupported event action {action:?}"),
            );
        }
    };
    let event_owned = event.to_string();
    if let Some(o) = super::maybe_override(&state, "rsvp", move |s| {
        crate::lua::req_set_str(s, "event", &event_owned)
    }) {
        return o;
    }

    let log_path = if me_path {
        format!("POST /v1.0/me/events/{event}/{action}")
    } else {
        format!("POST /v1.0/users/{account_id}/events/{event}/{action}")
    };
    state.shared.request_log.record_with_conn(
        "graph",
        log_path,
        json!({ "event": event, "action": action, "response": target.as_graph() }),
        connection_id,
    );

    let self_email = state
        .fixture()
        .account(account_id)
        .map(|a| a.name.clone())
        .unwrap_or_default();

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let idx = match resolve_write_target(&fix, account_id, calendar, event) {
        Ok(Target::Stored(i)) => i,
        // Answering one occurrence sets the caller's status on that slot
        // only (an exception on Graph). An address absent from the
        // occurrence's effective attendee list answers nothing, as for a
        // stored event.
        Ok(Target::Instance { master, occ }) => {
            // An exception on a mixed floating / zoned series would
            // inherit a frame-dependent end: the series is committed in
            // its calendar zone first (`recurrence::floating`).
            let mut base = fix.events[master].clone();
            let mut stamp = occ.stamp();
            if crate::recurrence::floating::must_concretize(&base, false) {
                let zone = calendar_zone(&fix, &base);
                stamp = match crate::recurrence::floating::concretize_at(&mut base, &zone, stamp) {
                    Ok(s) => s,
                    Err(m) => return error(StatusCode::BAD_REQUEST, "ErrorInvalidRequest", &m),
                };
            }
            let Some(occ) = crate::recurrence::Series::of(&base).occurrence_at(&stamp) else {
                return event_not_found(event);
            };
            let e = &base;
            let materialized = e.materialize(&occ);
            let me = match account_attendee(&materialized, &self_email) {
                Ok(index) => index.map(|index| materialized.participants[index].address.key()),
                Err(response) => return *response,
            };
            if let Some(me) = me
                && e.overrides
                    .get(&stamp)
                    .and_then(|edit| edit.statuses.get(&me))
                    != Some(&target)
            {
                let mut next = e.clone();
                next.overrides
                    .entry(stamp)
                    .or_default()
                    .statuses
                    .insert(me, target);
                let id = next.id.clone();
                let _ = fix.mutate(|f| {
                    f.events[master] = next;
                    MutationDiff {
                        event_updated: vec![id.clone()],
                        ..Default::default()
                    }
                });
            }
            return StatusCode::ACCEPTED.into_response();
        }
        Err(resp) => return resp,
    };
    // Set the authenticated user's own attendee status. Real Graph
    // applies the action to the caller's attendee record; the mock
    // matches the attendee by the account's own address.
    let mut clone = fix.events[idx].clone();
    let index = match account_attendee(&clone, &self_email) {
        Ok(index) => index,
        Err(response) => return *response,
    };
    if let Some(index) = index
        && clone.participants[index].status != target
    {
        clone.participants[index].status = target;
        let id = clone.id.clone();
        let _ = fix.mutate(|f| {
            f.events[idx] = clone;
            MutationDiff {
                event_updated: vec![id.clone()],
                ..Default::default()
            }
        });
    }
    StatusCode::ACCEPTED.into_response()
}

fn account_attendee(event: &Event, account: &str) -> Result<Option<usize>, Box<Response>> {
    let mut matches = event
        .participants
        .iter()
        .enumerate()
        .filter(|(_, row)| row.attends() && row.address.matches_account(account));
    let index = matches.next().map(|(index, _)| index);
    if matches.next().is_some() {
        return Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "more than one attendee matches the account's scheduling address",
        )));
    }
    Ok(index)
}

async fn get_event_me(
    State(state): State<AppState>,
    Path(event): Path<String>,
    headers: HeaderMap,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_event_impl(state, &account_id, None, &event, headers).await
}

async fn create_event_me(
    State(state): State<AppState>,
    Path(calendar): Path<String>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: AxumBody,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    create_event_impl(state, &account_id, &calendar, body, true, connection_id).await
}

async fn patch_event_me(
    State(state): State<AppState>,
    Path(event): Path<String>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    request: Request,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    patch_event_impl(
        state,
        &account_id,
        None,
        &event,
        request,
        true,
        connection_id,
    )
    .await
}

async fn delete_event_me(
    State(state): State<AppState>,
    Path(event): Path<String>,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delete_event_impl(
        state,
        &account_id,
        None,
        &event,
        headers,
        true,
        connection_id,
    )
    .await
}

// ── Calendar-scoped /me/ wrappers ───────────────────────────────────
//
// The client addresses events this way. The `{calendar}` segment scopes
// the lookup (`resolve_target`): an event, or an occurrence, of another
// calendar is 404 here. The calendar-scoped GET serves the same body
// the mailbox-scoped GET does. The client uses this read for event content
// and its changeKey before writing.

async fn get_event_cal_me(
    State(state): State<AppState>,
    Path((calendar, event)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_event_impl(state, &account_id, Some(&calendar), &event, headers).await
}

async fn patch_event_cal_me(
    State(state): State<AppState>,
    Path((calendar, event)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    request: Request,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    patch_event_impl(
        state,
        &account_id,
        Some(&calendar),
        &event,
        request,
        true,
        connection_id,
    )
    .await
}

async fn delete_event_cal_me(
    State(state): State<AppState>,
    Path((calendar, event)): Path<(String, String)>,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delete_event_impl(
        state,
        &account_id,
        Some(&calendar),
        &event,
        headers,
        true,
        connection_id,
    )
    .await
}

// ── /users/{user}/ wrappers ─────────────────────────────────────────

async fn list_calendars_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_calendars_impl(state, &account_id, headers, q).await
}

async fn get_calendar_user(
    State(state): State<AppState>,
    Path((user, calendar)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_calendar_impl(state, &account_id, &calendar).await
}

async fn list_events_user(
    State(state): State<AppState>,
    Path((user, calendar)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_events_impl(state, &account_id, &calendar, raw_query, false).await
}

async fn calendar_view_user(
    State(state): State<AppState>,
    Path((user, calendar)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    calendar_view_impl(state, &account_id, &calendar, raw_query, false).await
}

async fn delta_events_user(
    State(state): State<AppState>,
    Path((user, calendar)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delta_events_impl(state, &account_id, &calendar, headers, raw_query, false).await
}

async fn get_event_user(
    State(state): State<AppState>,
    Path((user, event)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_event_impl(state, &account_id, None, &event, headers).await
}

async fn create_event_user(
    State(state): State<AppState>,
    Path((user, calendar)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: AxumBody,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    create_event_impl(state, &account_id, &calendar, body, false, connection_id).await
}

async fn patch_event_user(
    State(state): State<AppState>,
    Path((user, event)): Path<(String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    request: Request,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    patch_event_impl(
        state,
        &account_id,
        None,
        &event,
        request,
        false,
        connection_id,
    )
    .await
}

async fn delete_event_user(
    State(state): State<AppState>,
    Path((user, event)): Path<(String, String)>,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delete_event_impl(
        state,
        &account_id,
        None,
        &event,
        headers,
        false,
        connection_id,
    )
    .await
}

// ── Calendar-scoped /users/{user}/ wrappers ─────────────────────────

async fn get_event_cal_user(
    State(state): State<AppState>,
    Path((user, calendar, event)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_event_impl(state, &account_id, Some(&calendar), &event, headers).await
}

async fn patch_event_cal_user(
    State(state): State<AppState>,
    Path((user, calendar, event)): Path<(String, String, String)>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    request: Request,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    patch_event_impl(
        state,
        &account_id,
        Some(&calendar),
        &event,
        request,
        false,
        connection_id,
    )
    .await
}

async fn delete_event_cal_user(
    State(state): State<AppState>,
    Path((user, calendar, event)): Path<(String, String, String)>,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delete_event_impl(
        state,
        &account_id,
        Some(&calendar),
        &event,
        headers,
        false,
        connection_id,
    )
    .await
}

// ── Inner handlers ──────────────────────────────────────────────────

async fn list_calendars_impl(
    state: AppState,
    account_id: &str,
    headers: HeaderMap,
    _q: Option<String>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_calendars", |_| Ok(())) {
        return o;
    }
    let _ = headers;
    let fixture = state.fixture();
    let value: Vec<Value> = fixture
        .calendars_for(account_id)
        .map(|c| serialize_calendar(&fixture, c))
        .collect();
    ok_json(json!({
        "@odata.context": "https://graph.microsoft.com/v1.0/$metadata#me/calendars",
        "value": value,
    }))
}

async fn get_calendar_impl(state: AppState, account_id: &str, calendar: &str) -> Response {
    let cal_owned = calendar.to_string();
    if let Some(o) = super::maybe_override(&state, "get_calendar", move |s| {
        crate::lua::req_set_str(s, "calendar", &cal_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    match resolve_calendar(&fixture, calendar, account_id) {
        Some(c) => ok_json(serialize_calendar(&fixture, c)),
        None => error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("calendar {calendar:?} not declared in fixture"),
        ),
    }
}

async fn list_events_impl(
    state: AppState,
    account_id: &str,
    calendar: &str,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    let cal_owned = calendar.to_string();
    if let Some(o) = super::maybe_override(&state, "list_events", move |s| {
        crate::lua::req_set_str(s, "calendar", &cal_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    // The `default` alias resolves to the calendar it names before the
    // events are filtered by it.
    let Some(calendar_id) = resolve_calendar(&fixture, calendar, account_id).map(|c| c.id.clone())
    else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("calendar {calendar:?} not declared in fixture"),
        );
    };
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let top = q.top.unwrap_or(EVENTS_DEFAULT_TOP).clamp(1, EVENTS_MAX_TOP);
    let skip = parse_skiptoken(q.skiptoken.as_deref())
        .or(q.skip)
        .unwrap_or(0);

    let page: Vec<Value> = fixture
        .events_for(account_id)
        .filter(|e| e.calendar_id == calendar_id)
        .skip(skip as usize)
        .take(top as usize)
        .map(|e| versioned_event(&fixture, e, serialize_event(&fixture, e)))
        .collect();
    let next_skip = (skip as usize) + page.len();
    let has_more = fixture
        .events_for(account_id)
        .filter(|e| e.calendar_id == calendar_id)
        .nth(next_skip)
        .is_some();
    let next_link = if has_more {
        let base = if me_path {
            format!("https://graph.microsoft.com/v1.0/me/calendars/{calendar}/events")
        } else {
            format!(
                "https://graph.microsoft.com/v1.0/users/{account_id}/calendars/{calendar}/events"
            )
        };
        Some(format!("{base}?$skiptoken=s.{next_skip}"))
    } else {
        None
    };

    let mut envelope = Map::new();
    envelope.insert(
        "@odata.context".to_string(),
        Value::String(format!(
            "https://graph.microsoft.com/v1.0/$metadata#me/calendars(\"{calendar}\")/events"
        )),
    );
    envelope.insert("value".to_string(), Value::Array(page));
    if let Some(link) = next_link {
        envelope.insert("@odata.nextLink".to_string(), Value::String(link));
    }
    ok_json(Value::Object(envelope))
}

/// `GET /v1.0/me/calendars/{id}/calendarView` with `startDateTime` /
/// `endDateTime` - the non-delta time-range read the client drives via
/// `events_in_range`. Serves every single
/// event and every live OCCURRENCE of every series that ends after
/// `startDateTime` and starts before `endDateTime`, start-ordered and
/// offset-paged; series masters themselves are not listed, as on Graph
/// (`serialize_occurrence` for the occurrence shape).
async fn calendar_view_impl(
    state: AppState,
    account_id: &str,
    calendar: &str,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    let cal_owned = calendar.to_string();
    if let Some(o) = super::maybe_override(&state, "list_events", move |s| {
        crate::lua::req_set_str(s, "calendar", &cal_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    let Some(calendar_id) = resolve_calendar(&fixture, calendar, account_id).map(|c| c.id.clone())
    else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("calendar {calendar:?} not declared in fixture"),
        );
    };
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let (start, end) = match view_bounds(raw_query.as_deref()) {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let top = q.top.unwrap_or(EVENTS_DEFAULT_TOP).clamp(1, EVENTS_MAX_TOP);
    let skip = parse_skiptoken(q.skiptoken.as_deref())
        .or(q.skip)
        .unwrap_or(0);
    let matching = match window_rows(&fixture, account_id, &calendar_id, start, end) {
        Ok(rows) => rows,
        Err(resp) => return *resp,
    };
    let page: Vec<Value> = matching
        .iter()
        .skip(skip as usize)
        .take(top as usize)
        .map(|(_, _, v)| v.clone())
        .collect();
    let next_skip = (skip as usize) + page.len();
    let next_link = if matching.len() > next_skip {
        let (cal, acct) = (encode_segment(calendar), encode_segment(account_id));
        let base = if me_path {
            format!("https://graph.microsoft.com/v1.0/me/calendars/{cal}/calendarView")
        } else {
            format!("https://graph.microsoft.com/v1.0/users/{acct}/calendars/{cal}/calendarView")
        };
        // The continuation replays the same query (bounds, page size,
        // projection) at the next offset against the current fixture:
        // every request parameter is kept as sent except the offset.
        let mut parts: Vec<&str> = raw_query
            .as_deref()
            .unwrap_or("")
            .split('&')
            .filter(|seg| {
                !seg.is_empty()
                    && !odata::parse_query_pairs(seg)
                        .iter()
                        .any(|(k, _)| k == "$skip" || k == "$skiptoken")
            })
            .collect();
        let skiptoken = format!("$skiptoken=s.{next_skip}");
        parts.push(&skiptoken);
        Some(format!("{base}?{}", parts.join("&")))
    } else {
        None
    };

    let mut envelope = Map::new();
    envelope.insert(
        "@odata.context".to_string(),
        Value::String(format!(
            "https://graph.microsoft.com/v1.0/$metadata#me/calendars(\"{calendar}\")/calendarView"
        )),
    );
    envelope.insert("value".to_string(), Value::Array(page));
    if let Some(link) = next_link {
        envelope.insert("@odata.nextLink".to_string(), Value::String(link));
    }
    ok_json(Value::Object(envelope))
}

/// The `startDateTime` / `endDateTime` window a `calendarView` (and the
/// initial `calendarView/delta`) names. Both are required, as on real
/// Graph; a missing or malformed bound, or an empty window, is a 400
/// rather than an open or widened result that would hide the client's
/// bad request.
fn view_bounds(
    raw_query: Option<&str>,
) -> Result<(jiff::Timestamp, jiff::Timestamp), Box<Response>> {
    let bound = |name: &str| {
        let Some(s) = odata::query_param(raw_query, name) else {
            return Err(Box::new(error(
                StatusCode::BAD_REQUEST,
                "ErrorInvalidParameter",
                &format!("{name} is required"),
            )));
        };
        parse_view_dt(&s).ok_or_else(|| {
            Box::new(error(
                StatusCode::BAD_REQUEST,
                "ErrorInvalidParameter",
                &format!("{name} is not a valid date-time: {s:?}"),
            ))
        })
    };
    let (start, end) = (bound("startDateTime")?, bound("endDateTime")?);
    if end <= start {
        return Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidParameter",
            "endDateTime must be later than startDateTime",
        )));
    }
    Ok((start, end))
}

/// The zone whose midnights place an all-day event's dates on a Graph
/// range read: the zone the event was written in (`UTC` kept explicit),
/// else its calendar's zone, else UTC (`Event::time_zone`).
fn all_day_frame(fix: &Fixture, e: &Event) -> jiff::tz::TimeZone {
    e.time_zone
        .as_deref()
        .and_then(|z| crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana))
        .unwrap_or_else(|| calendar_zone(fix, e))
}

/// The frame a floating time is read in on Graph, which has no floating
/// time of its own: the calendar's zone.
fn calendar_zone(fix: &Fixture, e: &Event) -> jiff::tz::TimeZone {
    crate::recurrence::floating::calendar_zone(fix, e)
}

/// Every row a `calendarView` window `[lo, hi)` holds, in start order
/// (ties by id): each single event, and each live occurrence of each
/// series, ending after `lo` and starting before `hi` (an all-day one
/// placed in [`all_day_frame`]); series masters never appear, as on
/// Graph, and excluded occurrences are absent. Each row is `(start, id,
/// value)`. A stored id in the instance namespace is a loud 500: it
/// would be published here and then routed as an occurrence on lookup.
fn window_rows(
    fix: &Fixture,
    account_id: &str,
    calendar_id: &str,
    lo: jiff::Timestamp,
    hi: jiff::Timestamp,
) -> Result<Vec<(jiff::Timestamp, String, Value)>, Box<Response>> {
    // A date label sits within a day of the instant its frame makes it.
    let day = jiff::SignedDuration::from_hours(26);
    let mut rows = Vec::new();
    for e in fix
        .events_for(account_id)
        .filter(|e| e.calendar_id == calendar_id)
    {
        if crate::recurrence::is_reserved_instance_id(&e.id) {
            return Err(Box::new(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "ErrorInternalServerError",
                &format!(
                    "fixture event {:?} sits in the recurrence instance namespace",
                    e.id
                ),
            )));
        }
        let frame = all_day_frame(fix, e);
        let series = crate::recurrence::Series::of(e).in_frame(&calendar_zone(fix, e));
        let from = series
            .max_span()
            .and_then(|span| lo.checked_sub(span).ok())
            .and_then(|t| t.checked_sub(day).ok());
        for occ in series.occurrences(from) {
            if occ.start.checked_sub(day).is_ok_and(|s| s >= hi) {
                break;
            }
            let span = crate::recurrence::framed(&occ, e.is_all_day, &frame);
            if occ.excluded || !crate::recurrence::overlaps(span, Some(lo), Some(hi)) {
                continue;
            }
            if !e.recurs() {
                rows.push((span.0, e.id.clone(), serialize_event(fix, e)));
                continue;
            }
            let id = crate::recurrence::instance_id(&e.id, &occ);
            rows.push((span.0, id, serialize_occurrence(fix, e, &occ)));
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(rows)
}

/// Parse a Graph `calendarView` range bound: a strict RFC 3339
/// date-time with an offset (`2026-01-01T00:00:00Z`), or without one
/// (`2026-01-01T00:00:00`), which Graph documents as UTC for these
/// bounds (`Prefer: outlook.timezone` shapes the response, not the
/// bounds). The fraction is kept so the bound compares at the
/// precision sent.
fn parse_view_dt(s: &str) -> Option<jiff::Timestamp> {
    let p = crate::timeutil::parse_wire_parts(s).ok()?;
    p.instant().or_else(|| crate::timeutil::utc(p.civil))
}

/// `calendarView/delta`: the rows `calendarView` serves for the window,
/// walked as frozen rounds over server-side sync state
/// ([`crate::delta_rounds`]).
///
/// - Initial walk: both bounds required (400 otherwise); every row of
///   the window, paged out of the frozen round.
/// - `$deltatoken=s.{snapshot}`: the rows that are new or changed since
///   that snapshot, then an `@removed` tombstone for each id that left
///   the window (deleted, excluded, moved out, or reissued under another
///   instance id by a rule change). Bounds come from the token; a
///   request naming other bounds is 400.
/// - `$skiptoken=r.{round}.{position}`: the next page of a frozen round,
///   at the page size fixed when the round was built.
///
/// An unknown or evicted token is 410 `syncStateNotFound` (the client
/// restarts the scope through inventory); a full re-walk answered in its
/// place would leave ids the client holds and the server no longer
/// serves without a tombstone. A round that can never fit the retention
/// budget is 507. Occurrence rows only, never a series master, as on
/// real Graph. Graph's own extra tombstones for activity outside the
/// window and its replays of intermediate changes are not modelled: a
/// round reports the net difference between two snapshots. That is the
/// contract for checkpoint-based reconciliation, which is what the client
/// does: a client that holds the previous round's window and applies the
/// whole new round reaches the same final rows either way. What it does
/// not exercise is the client's change STREAM (an extra tombstone or a
/// remove / re-add pair is a client-visible event) nor a tombstone for an
/// id the client holds from another source; deliberately not built.
async fn delta_events_impl(
    state: AppState,
    account_id: &str,
    calendar: &str,
    headers: HeaderMap,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    use crate::delta_rounds::{Round, Scope, Snapshot};
    let cal_owned = calendar.to_string();
    if let Some(o) = super::maybe_override(&state, "delta_events", move |s| {
        crate::lua::req_set_str(s, "calendar", &cal_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    let Some(calendar_id) = resolve_calendar(&fixture, calendar, account_id).map(|c| c.id.clone())
    else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("calendar {calendar:?} not declared in fixture"),
        );
    };
    let store = fixture.calendar_delta.clone();
    let raw = raw_query.as_deref();
    let host = host_or_default(&headers);
    // Route parameters arrive decoded; the links re-encode them so an id
    // holding `/`, `?` or `#` stays one path segment.
    let (cal_seg, acct_seg) = (encode_segment(calendar), encode_segment(account_id));
    let path = if me_path {
        format!("/v1.0/me/calendars/{cal_seg}/calendarView/delta")
    } else {
        format!("/v1.0/users/{acct_seg}/calendars/{cal_seg}/calendarView/delta")
    };
    let context = format!(
        "https://graph.microsoft.com/v1.0/$metadata#me/calendars(\"{calendar}\")/calendarView"
    );
    let gone = || {
        error(
            StatusCode::GONE,
            "syncStateNotFound",
            "the sync state this link names is unknown or expired; restart without a token",
        )
    };
    // A continuation carries its scope; bounds the request also names
    // must be the same window.
    let check_scope = |scope: &Scope| -> Result<(), Response> {
        if scope.account_id != account_id || scope.calendar_id != calendar_id {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "ErrorInvalidParameter",
                "the token belongs to another calendar",
            ));
        }
        let named = ["startDateTime", "endDateTime"].map(|n| odata::query_param(raw, n));
        if named.iter().any(Option::is_some) {
            match view_bounds(raw) {
                Ok((s, e)) if s == scope.start && e == scope.end => {}
                Ok(_) => {
                    return Err(error(
                        StatusCode::BAD_REQUEST,
                        "ErrorInvalidParameter",
                        "startDateTime / endDateTime differ from the window this token was issued for",
                    ));
                }
                Err(resp) => return Err(*resp),
            }
        }
        Ok(())
    };

    let skip = odata::query_param(raw, "$skiptoken");
    if skip.is_some() && odata::query_param(raw, "$deltatoken").is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidParameter",
            "a request carries $skiptoken or $deltatoken, not both",
        );
    }
    let (round_id, round, position) = if let Some(skip) = skip {
        let mut parts = skip.strip_prefix("r.").unwrap_or("").split('.');
        let (Some(id), Some(pos), Some(tag), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return gone();
        };
        let (id, Ok(pos)) = (id.to_string(), pos.parse::<usize>()) else {
            return gone();
        };
        // The tag binds the position to the round (`Round::page_tag`): an
        // edited position would let a caller skip rows and still reach
        // the delta link.
        if tag != Round::page_tag(&id, pos) {
            return gone();
        }
        let Some(round) = store.round(&id) else {
            return gone();
        };
        if pos >= round.rows.len() {
            return gone();
        }
        if let Err(resp) = check_scope(&round.target.scope) {
            return resp;
        }
        (id, round, pos)
    } else {
        let base = match odata::query_param(raw, "$deltatoken") {
            None => None,
            Some(token) => {
                let Some(snap) = token.strip_prefix("s.").and_then(|id| store.snapshot(id)) else {
                    return gone();
                };
                if let Err(resp) = check_scope(&snap.scope) {
                    return resp;
                }
                Some(snap)
            }
        };
        let scope = match &base {
            Some(b) => b.scope.clone(),
            None => match view_bounds(raw) {
                Ok((start, end)) => Scope {
                    account_id: account_id.to_string(),
                    calendar_id: calendar_id.clone(),
                    start,
                    end,
                },
                Err(resp) => return *resp,
            },
        };
        let current: Vec<(String, Value)> =
            match window_rows(&fixture, account_id, &calendar_id, scope.start, scope.end) {
                Ok(rows) => rows.into_iter().map(|(_, id, v)| (id, v)).collect(),
                Err(resp) => return *resp,
            };
        let target = std::sync::Arc::new(Snapshot::of(scope, &current));
        let target_id = target.id();
        let rows: Vec<Value> = match &base {
            None => current.into_iter().map(|(_, v)| v).collect(),
            Some(b) => {
                let before: std::collections::HashMap<&str, &str> = b
                    .rows
                    .iter()
                    .map(|(id, d)| (id.as_str(), d.as_str()))
                    .collect();
                let mut out: Vec<Value> = current
                    .iter()
                    .zip(&target.rows)
                    .filter(|((id, _), (_, d))| before.get(id.as_str()) != Some(&d.as_str()))
                    .map(|((_, v), _)| v.clone())
                    .collect();
                let now: std::collections::HashSet<&str> =
                    target.rows.iter().map(|(id, _)| id.as_str()).collect();
                let mut left: Vec<&str> = b
                    .rows
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .filter(|id| !now.contains(id))
                    .collect();
                left.sort_unstable();
                out.extend(left.into_iter().map(graph_event_tombstone));
                out
            }
        };
        let page_size = delta_page_size(&headers, raw);
        let base_id = base.as_ref().map(|b| b.id());
        let id = Round::id(base_id.as_deref(), &target_id, page_size);
        let round = Round {
            target,
            target_id,
            rows,
            page_size,
        };
        match store.admit_round(&id, round) {
            Ok(round) => (id, round, 0),
            Err(_) => return too_large(),
        }
    };

    let end = position
        .saturating_add(round.page_size)
        .min(round.rows.len());
    let page: Vec<Value> = round.rows.get(position..end).unwrap_or_default().to_vec();
    let mut envelope = Map::new();
    envelope.insert("@odata.context".to_string(), Value::String(context));
    envelope.insert("value".to_string(), Value::Array(page));
    if end < round.rows.len() {
        let tag = Round::page_tag(&round_id, end);
        envelope.insert(
            "@odata.nextLink".to_string(),
            Value::String(format!(
                "http://{host}{path}?$skiptoken=r.{round_id}.{end}.{tag}"
            )),
        );
    } else {
        // The delta link names the round's target, re-admitted first so
        // the link is never handed out for a state already evicted.
        let Ok(target_id) = store.publish(&round) else {
            return too_large();
        };
        envelope.insert(
            "@odata.deltaLink".to_string(),
            Value::String(format!("http://{host}{path}?$deltatoken=s.{target_id}")),
        );
    }
    ok_json(Value::Object(envelope))
}

/// Percent-encode one URL path segment: everything but RFC 3986
/// unreserved characters.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The page size a delta round is built with: `Prefer:
/// odata.maxpagesize=N` (what the client sends), else `$top`, else the
/// default, clamped to the events maximum.
fn delta_page_size(headers: &HeaderMap, raw: Option<&str>) -> usize {
    let prefer = headers
        .get_all("prefer")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|p| {
            p.trim()
                .strip_prefix("odata.maxpagesize=")?
                .trim()
                .parse()
                .ok()
        });
    let top = odata::query_param(raw, "$top").and_then(|t| t.parse().ok());
    prefer
        .or(top)
        .unwrap_or(EVENTS_DEFAULT_TOP)
        .clamp(1, EVENTS_MAX_TOP) as usize
}

/// 507: a delta round that can never fit the server's retained sync
/// state (Graph's storage-quota status, which the client does not read as
/// an invalid cursor and so does not loop on).
fn too_large() -> Response {
    error(
        StatusCode::INSUFFICIENT_STORAGE,
        "ErrorQuotaExceeded",
        "the delta round is larger than this server retains",
    )
}

/// What an event id addresses: a stored event, or a live occurrence of
/// a stored recurring event (`recurrence::instance_id`).
enum Target {
    Stored(usize),
    Instance {
        master: usize,
        occ: crate::recurrence::Occurrence,
    },
}

fn event_not_found(event: &str) -> Response {
    error(
        StatusCode::NOT_FOUND,
        "ResourceNotFound",
        &format!("event {event:?} not declared in fixture"),
    )
}

/// Resolve `event` in `account_id`. A reserved-shape id routes ONLY
/// through instance lookup, so a stale occurrence id never reaches a
/// stored record; a stored record holding such an id is an inconsistent
/// fixture (a loud 500). An excluded (deleted) occurrence is gone: Graph
/// models a deleted occurrence as absent.
fn resolve_target(
    fix: &Fixture,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
) -> Result<Target, Response> {
    // A calendar-scoped route (`/calendars/{cal}/events/{id}`) addresses
    // the event only inside that calendar (the `default` alias resolved).
    let calendar_id = match calendar {
        None => None,
        Some(c) => Some(
            resolve_calendar(fix, c, account_id)
                .map(|c| c.id.clone())
                .ok_or_else(|| event_not_found(event))?,
        ),
    };
    let placed = |e: &Event| calendar_id.as_ref().is_none_or(|c| &e.calendar_id == c);
    let stored = || {
        fix.events
            .iter()
            .position(|e| e.account_id == account_id && e.id == event)
    };
    let Some((master_id, stamp)) = crate::recurrence::split_instance_id(event) else {
        return stored()
            .filter(|i| placed(&fix.events[*i]))
            .map(Target::Stored)
            .ok_or_else(|| event_not_found(event));
    };
    if stored().is_some() {
        return Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "ErrorInternalServerError",
            &format!("fixture event {event:?} sits in the recurrence instance namespace"),
        ));
    }
    let master = fix
        .events
        .iter()
        .position(|e| e.account_id == account_id && e.id == master_id && e.recurs() && placed(e))
        .ok_or_else(|| event_not_found(event))?;
    let occ = crate::recurrence::Series::of(&fix.events[master])
        .occurrence_at(&stamp)
        .filter(|o| !o.excluded)
        .ok_or_else(|| event_not_found(event))?;
    Ok(Target::Instance { master, occ })
}

/// 403 for an event write in a calendar the account's role does not
/// let it write (`CalendarRole::can_write_events`, the rule `canEdit`
/// projects). The client reads `canEdit` as its write capability, so a mock
/// that accepted the write would let a test pass the real server fails.
fn deny_unwritable(fix: &Fixture, account_id: &str, calendar_id: &str) -> Result<(), Response> {
    if fix.calendar_writes_events(account_id, calendar_id) {
        Ok(())
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            "ErrorAccessDenied",
            &format!("calendar {calendar_id:?} is read-only for this user"),
        ))
    }
}

/// [`resolve_target`] for a write: the target (a stored event, or an
/// occurrence through its series) must sit in a calendar the account
/// may write. Judged before any occurrence refusal, so a read-only
/// calendar is denied for every target shape.
fn resolve_write_target(
    fix: &Fixture,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
) -> Result<Target, Response> {
    let target = resolve_target(fix, account_id, calendar, event)?;
    let idx = match &target {
        Target::Stored(i) => *i,
        Target::Instance { master, .. } => *master,
    };
    deny_unwritable(fix, account_id, &fix.events[idx].calendar_id)?;
    Ok(target)
}

fn resolve_conditional_target(
    fix: &Fixture,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
    headers: &HeaderMap,
) -> Result<Target, Response> {
    let target = resolve_write_target(fix, account_id, calendar, event)?;
    let idx = match &target {
        Target::Stored(i) => *i,
        Target::Instance { master, .. } => *master,
    };
    let if_match = super::version::if_match_header(headers);
    if !super::version::matches(if_match.as_deref(), || {
        super::version::etag(&event_change_key(fix, &fix.events[idx], event))
    }) {
        return Err(error(
            StatusCode::PRECONDITION_FAILED,
            "ErrorPreconditionFailed",
            &format!("If-Match precondition failed for event {event:?}"),
        ));
    }
    Ok(target)
}

/// PATCH of one occurrence (`occ`, of the series at `idx`): makes or
/// extends the slot's exception ([`crate::recurrence::EventOverride`]).
/// The body is applied to the materialized occurrence through the same
/// [`apply_event_patch`] a stored event uses, and only the properties
/// the body NAMES are recorded as overridden, so an unnamed one keeps
/// inheriting from the master. A start moved without an end keeps the
/// occurrence's end instant, as a stored Graph event's PATCH does. An
/// occurrence cannot leave its series' kind (`isAllDay`) nor carry a
/// `recurrence`, and a time move must stay strictly between the days of
/// the adjacent occurrences (Graph's `ErrorOccurrenceCrossingBoundary`).
/// The instance id names the slot, so it survives the move.
fn patch_occurrence(
    fix: &mut Fixture,
    idx: usize,
    occ: &crate::recurrence::Occurrence,
    parsed: &Value,
) -> Result<Value, Box<Response>> {
    use crate::recurrence::OverrideEnd;
    let bad = |code: &str, m: &str| Box::new(error(StatusCode::BAD_REQUEST, code, m));
    let obj = parsed
        .as_object()
        .ok_or_else(|| bad("BadRequest", "patch body must be a JSON object"))?;
    // A time edit, or any edit of a mixed floating / zoned series, first
    // commits the series in its calendar zone (`recurrence::floating`):
    // the client edits the reading it was served, and the slot it names
    // is re-resolved there.
    let original = &fix.events[idx];
    let timing = obj.contains_key("start") || obj.contains_key("end");
    let (base, resolved) = if crate::recurrence::floating::must_concretize(original, timing) {
        let mut b = original.clone();
        let zone = calendar_zone(fix, original);
        let stamp = crate::recurrence::floating::concretize_at(&mut b, &zone, occ.stamp())
            .map_err(|m| bad("ErrorInvalidRequest", &m))?;
        let o = crate::recurrence::Series::of(&b)
            .occurrence_at(&stamp)
            .filter(|o| !o.excluded)
            .ok_or_else(|| bad("ErrorInvalidRequest", "the occurrence left its series"))?;
        (b, o)
    } else {
        (original.clone(), occ.clone())
    };
    let (master, occ) = (&base, &resolved);
    if obj
        .get("isAllDay")
        .is_some_and(|v| v.as_bool() != Some(master.is_all_day))
    {
        return Err(bad(
            "ErrorInvalidRequest",
            "an occurrence cannot switch between timed and all-day",
        ));
    }
    if obj.get("recurrence").is_some_and(|v| !v.is_null()) {
        return Err(bad(
            "ErrorInvalidRequest",
            "an occurrence of a series carries no recurrence",
        ));
    }
    let mut body = obj.clone();
    body.remove("isAllDay");
    body.remove("recurrence");
    let calendar_zone = fix
        .calendars
        .iter()
        .find(|c| c.id == master.calendar_id && c.account_id == master.account_id)
        .and_then(|c| c.time_zone.clone());
    let mut eff = master.materialize(occ);
    apply_event_patch(&mut eff, &Value::Object(body), calendar_zone)?;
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
    if obj.contains_key("sensitivity") {
        return Err(bad(
            "sensitivity",
            "an instance cannot change its series' sensitivity",
        ));
    }
    if obj.contains_key("showAs") {
        ov.availability = Some(eff.availability.unwrap_or_default());
    }
    if obj.contains_key("subject") {
        ov.subject = Some(eff.subject.clone());
    }
    if obj.contains_key("body") {
        ov.body_text = Some(eff.body_text.clone());
    }
    if obj.contains_key("location") {
        ov.location = Some(eff.location.clone());
    }
    if obj.contains_key("attendees") {
        // The replacement list carries each attendee's own status.
        ov.participants = Some(eff.participants.clone());
        ov.statuses.clear();
    }
    // Judged only when the start actually moves (the rule reads start
    // days; an end-only edit cannot cross into a neighbour's day).
    if eff.start != occ.start {
        // A time edit of a floating series concretized it above, so the
        // series and the new start share one zone here.
        let series = crate::recurrence::Series::of(master);
        let day = |ts: jiff::Timestamp| master.local(ts).date();
        let (prev, next) = series.neighbours(&stamp);
        let new_day = day(eff.start);
        if prev.is_some_and(|p| day(p.start) >= new_day)
            || next.is_some_and(|n| day(n.start) <= new_day)
        {
            return Err(bad(
                "ErrorOccurrenceCrossingBoundary",
                "an occurrence cannot move to or beyond the day of an adjacent occurrence",
            ));
        }
    }
    let mut next_event = master.clone();
    next_event.overrides.insert(stamp, ov);
    next_event
        .settle_overrides(master)
        .map_err(|m| bad("ErrorInvalidRequest", &m))?;
    let master_id = next_event.id.clone();
    let _ = fix.mutate(|f| {
        f.events[idx] = next_event;
        MutationDiff {
            event_updated: vec![master_id.clone()],
            ..Default::default()
        }
    });
    let e = &fix.events[idx];
    let now = crate::recurrence::Series::of(e)
        .occurrence_at(&stamp)
        .ok_or_else(|| bad("ErrorInvalidRequest", "the occurrence left its series"))?;
    Ok(versioned_event(fix, e, serialize_occurrence(fix, e, &now)))
}

/// The merged-record series checks every Graph event write runs: the
/// shared ones (`recurrence::check_series`), a flip between timed and
/// all-day that would carry exclusions into the other kind, and a series
/// whose start is not an occurrence of its pattern (Graph would move the
/// first occurrence; the mock refuses instead of injecting the start).
fn check_graph_series(before: Option<&Event>, after: &Event) -> Result<(), Response> {
    let bad = |m: &str| error(StatusCode::BAD_REQUEST, "ErrorInvalidRequest", m);
    if let Some(b) = before
        && b.is_all_day != after.is_all_day
        && !after.recurrence_exdates.is_empty()
    {
        return Err(bad(
            "a series with deleted occurrences cannot switch between timed and all-day",
        ));
    }
    if let Some(b) = before
        && b.is_all_day != after.is_all_day
        && !after.recurrence_rdates.is_empty()
    {
        return Err(bad(
            "a series with extra occurrences cannot switch between timed and all-day",
        ));
    }
    after.check_series().map_err(|m| bad(&m))?;
    // Judged only when the write shapes the series, so an unrelated edit
    // to an authored series is not refused for its authoring.
    let reshaped = before.is_none_or(|b| {
        b.recurrence_rule != after.recurrence_rule
            || b.start != after.start
            || b.time_zone != after.time_zone
            || b.is_all_day != after.is_all_day
            || b.written_start != after.written_start
    });
    // Judged at the clock the series is anchored to (a gap start's
    // written clock), the one the expander generates from.
    if reshaped
        && let Some(rule) = after.recurrence_rule.as_deref()
        && !crate::recurrence::rule_generates_start(rule, after.anchor_civil(), after.is_all_day)
    {
        return Err(bad(
            "the series start is not an occurrence of its recurrence pattern",
        ));
    }
    Ok(())
}

async fn get_event_impl(
    state: AppState,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
    headers: HeaderMap,
) -> Response {
    let event_owned = event.to_string();
    if let Some(o) = super::maybe_override(&state, "get_event", move |s| {
        crate::lua::req_set_str(s, "event", &event_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    let (stored, mut row) = match resolve_target(&fixture, account_id, calendar, event) {
        Ok(Target::Stored(i)) => {
            let e = &fixture.events[i];
            (e, serialize_event(&fixture, e))
        }
        Ok(Target::Instance { master, occ }) => {
            let e = &fixture.events[master];
            (e, serialize_occurrence(&fixture, e, &occ))
        }
        Err(resp) => return resp,
    };
    apply_all_day_preference(&mut row, &headers);
    ok_json(versioned_event(&fixture, stored, row))
}

async fn create_event_impl(
    state: AppState,
    account_id: &str,
    calendar: &str,
    body: AxumBody,
    me_path: bool,
    connection_id: Option<u64>,
) -> Response {
    let calendar_known = {
        let fixture = state.fixture();
        resolve_calendar(&fixture, calendar, account_id).is_some()
    };
    if !calendar_known {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("calendar {calendar:?} not declared in fixture"),
        );
    }
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let log_path = if me_path {
        format!("POST /v1.0/me/calendars/{calendar}/events")
    } else {
        format!("POST /v1.0/users/{account_id}/calendars/{calendar}/events")
    };
    state.shared.request_log.record_with_conn(
        "graph",
        log_path,
        crate::request_log::body_detail(&parsed),
        connection_id,
    );

    let result: Result<Value, Response> = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        let calendar_id = match resolve_calendar(&fix, calendar, account_id) {
            Some(c) => c.id.clone(),
            None => {
                return error(
                    StatusCode::NOT_FOUND,
                    "ResourceNotFound",
                    &format!("calendar {calendar:?} not declared in fixture"),
                );
            }
        };
        if let Err(resp) = deny_unwritable(&fix, account_id, &calendar_id) {
            return resp;
        }
        let event = match build_event_from_create(&mut fix, account_id, &calendar_id, &parsed) {
            Ok(e) => e,
            Err(resp) => return *resp,
        };
        if let Err(resp) = check_graph_series(None, &event) {
            return resp;
        }
        let server_id = event.id.clone();
        let event_for_serialize = event.clone();
        let _ = fix.mutate(|f| {
            f.events.push(event);
            MutationDiff {
                event_created: vec![server_id.clone()],
                ..Default::default()
            }
        });
        Ok(versioned_event(
            &fix,
            &event_for_serialize,
            serialize_event(&fix, &event_for_serialize),
        ))
    };
    match result {
        Ok(v) => (StatusCode::CREATED, axum::Json(v)).into_response(),
        Err(resp) => resp,
    }
}

async fn patch_event_impl(
    state: AppState,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
    request: Request,
    me_path: bool,
    connection_id: Option<u64>,
) -> Response {
    if let Err(resp) = resolve_write_target(&state.fixture(), account_id, calendar, event) {
        return resp;
    }
    let (parts, body) = request.into_parts();
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let log_path = if me_path {
        format!("PATCH /v1.0/me/events/{event}")
    } else {
        format!("PATCH /v1.0/users/{account_id}/events/{event}")
    };
    state.shared.request_log.record_with_conn(
        "graph",
        log_path,
        crate::request_log::body_detail(&parsed),
        connection_id,
    );

    let result: Result<Value, Response> = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        let idx =
            match resolve_conditional_target(&fix, account_id, calendar, event, &parts.headers) {
                Ok(Target::Stored(i)) => i,
                Ok(Target::Instance { master, occ }) => {
                    return match patch_occurrence(&mut fix, master, &occ, &parsed) {
                        Ok(v) => ok_json(v),
                        Err(resp) => *resp,
                    };
                }
                Err(resp) => return resp,
            };
        // A timing write to a floating event (any write to a mixed one)
        // first commits the projection the client saw: the event as it
        // reads in its calendar's zone (`recurrence::floating`). A
        // metadata-only patch of a uniformly floating event keeps the kind.
        let mut base = fix.events[idx].clone();
        let timing = ["start", "end", "isAllDay", "recurrence"]
            .iter()
            .any(|k| parsed.get(*k).is_some());
        let zone = calendar_zone(&fix, &base);
        // A supplied `recurrence` replaces the schedule's dates, so they
        // never block the conversion (its edits still carry).
        let replaces = parsed.get("recurrence").is_some();
        if crate::recurrence::floating::must_concretize(&base, timing)
            && let Err(m) = crate::recurrence::floating::concretize_for(&mut base, &zone, replaces)
        {
            return error(StatusCode::BAD_REQUEST, "ErrorInvalidRequest", &m);
        }
        let mut clone = base.clone();
        let zone_name = fix
            .calendars
            .iter()
            .find(|c| c.id == clone.calendar_id && c.account_id == clone.account_id)
            .and_then(|c| c.time_zone.clone());
        if let Err(resp) = apply_event_patch(&mut clone, &parsed, zone_name) {
            return *resp;
        }
        if let Err(resp) = check_graph_series(Some(&base), &clone) {
            return resp;
        }
        if let Err(m) = clone.settle_overrides(&base) {
            return error(StatusCode::BAD_REQUEST, "ErrorInvalidRequest", &m);
        }
        let updated_id = clone.id.clone();
        let view = clone.clone();
        let _ = fix.mutate(|f| {
            f.events[idx] = clone;
            MutationDiff {
                event_updated: vec![updated_id.clone()],
                ..Default::default()
            }
        });
        Ok(versioned_event(&fix, &view, serialize_event(&fix, &view)))
    };
    match result {
        Ok(v) => ok_json(v),
        Err(resp) => resp,
    }
}

async fn delete_event_impl(
    state: AppState,
    account_id: &str,
    calendar: Option<&str>,
    event: &str,
    headers: HeaderMap,
    me_path: bool,
    connection_id: Option<u64>,
) -> Response {
    if let Err(resp) = resolve_write_target(&state.fixture(), account_id, calendar, event) {
        return resp;
    }
    let log_path = if me_path {
        format!("DELETE /v1.0/me/events/{event}")
    } else {
        format!("DELETE /v1.0/users/{account_id}/events/{event}")
    };
    state.shared.request_log.record_with_conn(
        "graph",
        log_path,
        json!({ "id": event }),
        connection_id,
    );

    {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        // Deleting an occurrence removes it from the series (an exclusion
        // on the master, one `event_updated`), Graph's only way to drop
        // one; a second delete finds nothing.
        match resolve_conditional_target(&fix, account_id, calendar, event, &headers) {
            Ok(Target::Stored(_)) => {}
            Ok(Target::Instance { master, occ }) => {
                let master_id = fix.events[master].id.clone();
                // `occ` is the unframed slot: a floating series excludes
                // its civil label.
                let stamp = occ.stamp();
                let _ = fix.mutate(|f| {
                    // An edited occurrence becomes an exclusion: the slot
                    // holds one state.
                    f.events[master].overrides.remove(&stamp);
                    let ex = &mut f.events[master].recurrence_exdates;
                    ex.push(occ.slot);
                    ex.sort();
                    MutationDiff {
                        event_updated: vec![master_id.clone()],
                        ..Default::default()
                    }
                });
                return StatusCode::NO_CONTENT.into_response();
            }
            Err(resp) => return resp,
        }
        let event_id = event.to_string();
        let acct = account_id.to_string();
        // Snapshot the parent calendar BEFORE retain, so the
        // tombstone the change_log records carries the right
        // parent for per-calendar delta filtering.
        let parent = fix
            .events
            .iter()
            .find(|e| e.account_id == acct && e.id == event_id)
            .map(|e| e.calendar_id.clone());
        let _ = fix.mutate(|f| {
            let len_before = f.events.len();
            f.events
                .retain(|e| !(e.account_id == acct && e.id == event_id));
            if f.events.len() < len_before {
                MutationDiff {
                    event_destroyed: vec![event_id.clone()],
                    event_destroyed_parents: vec![parent.clone().unwrap_or_default()],
                    ..Default::default()
                }
            } else {
                MutationDiff::default()
            }
        });
    }
    StatusCode::NO_CONTENT.into_response()
}

// ── Mutation helpers ────────────────────────────────────────────────

fn graph_availability(value: &Value) -> Result<Option<crate::fixture::EventAvailability>, String> {
    use crate::fixture::EventAvailability::*;
    Ok(Some(match value.as_str() {
        Some("free") => Free,
        Some("tentative") => Tentative,
        Some("busy") => Busy,
        Some("oof") => OutOfOffice,
        Some("workingElsewhere") => WorkingElsewhere,
        Some("unknown") => Unknown,
        _ if value.is_null() => return Ok(None),
        _ => return Err("invalid showAs".into()),
    }))
}

fn graph_privacy(value: &Value) -> Result<Option<crate::fixture::EventPrivacy>, String> {
    use crate::fixture::EventPrivacy::*;
    Ok(Some(match value.as_str() {
        Some("normal") => Public,
        Some("personal") => Personal,
        Some("private") => Private,
        Some("confidential") => Secret,
        _ if value.is_null() => return Ok(None),
        _ => return Err("invalid sensitivity".into()),
    }))
}

fn build_event_from_create(
    fix: &mut Fixture,
    account_id: &str,
    calendar_id: &str,
    body: &Value,
) -> Result<Event, Box<Response>> {
    let obj = body.as_object().ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "BadRequest",
            "create body must be a JSON object",
        ))
    })?;
    let subject = obj
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let bad = |e: String| Box::new(error(StatusCode::BAD_REQUEST, "BadRequest", &e));
    let is_all_day = obj
        .get("isAllDay")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let start = parse_graph_datetime(obj.get("start"), "start").map_err(bad)?;
    let end = parse_graph_datetime(obj.get("end"), "end").map_err(bad)?;
    let recurrence_zone = graph_recurrence_zone(obj.get("recurrence")).map_err(bad)?;
    let times = resolve_graph_times(GraphTimeWrite {
        start: Some(start),
        end: Some(end),
        recurrence_zone,
        is_all_day,
        prior_zone: None,
        recurs: false,
    })
    .map_err(bad)?;
    let (Some(start), Some(end)) = (times.start, times.end) else {
        return Err(bad("start / end missing".into()));
    };
    if is_all_day && end <= start {
        return Err(bad("an all-day end must fall after its start".into()));
    }
    let time_zone = times.zone;
    let body_text = obj
        .get("body")
        .and_then(|v| v.get("content"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let location = obj
        .get("location")
        .and_then(|v| v.get("displayName"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let attendees = obj
        .get("attendees")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_graph_attendee).collect())
        .unwrap_or_default();
    let id = fix.mint_event_id();
    let recurrence_rule = match obj.get("recurrence") {
        None | Some(Value::Null) => None,
        Some(v) => parse_graph_recurrence(v).map_err(bad)?,
    };
    Ok(Event {
        id,
        account_id: account_id.to_string(),
        calendar_id: calendar_id.to_string(),
        status: None,
        availability: graph_availability(&body["showAs"]).map_err(bad)?,
        privacy: graph_privacy(&body["sensitivity"]).map_err(bad)?,
        subject,
        body_preview: None,
        body_text,
        start,
        end,
        location,
        participants: attendees,
        is_all_day,
        recurrence_rule,
        // Graph models exceptions as exception-event resources
        // rather than EXDATE arrays, so the create body has no
        // place to author EXDATEs. The fixture's static authoring
        // shape keeps the field accessible if needed.
        recurrence_exdates: vec![],
        recurrence_rdates: vec![],
        // The written zone anchors the event (`Event::time_zone`), and
        // frames an all-day event's dates. Graph writes an end instant,
        // never a duration.
        time_zone,
        duration: None,
        start_spelling: Default::default(),
        end_spelling: Default::default(),
        written_start: times.written,
        reminders: Vec::new(),
        raw_ical: None,
        overrides: Default::default(),
    })
}

/// `calendar_zone` is the event's calendar's `time_zone`, the frame of
/// an all-day event that names none of its own.
fn apply_event_patch(
    event: &mut Event,
    body: &Value,
    calendar_zone: Option<String>,
) -> Result<(), Box<Response>> {
    let obj = body.as_object().ok_or_else(|| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "BadRequest",
            "patch body must be a JSON object",
        ))
    })?;
    let bad = |e: String| Box::new(error(StatusCode::BAD_REQUEST, "BadRequest", &e));
    // Times resolve as one unit, after `isAllDay` (which decides whether
    // they are instants or date labels) and against the zone the event
    // already has (`resolve_graph_times`). A flip to all-day first turns
    // the stored instants into the date labels they fall on locally, so a
    // side the patch leaves alone is never an instant beside a label; a
    // flip back keeps the UTC-midnight values as instants.
    if let Some(v) = obj.get("isAllDay") {
        let all_day = v.as_bool().unwrap_or(false);
        if all_day != event.is_all_day {
            if all_day {
                // The labels are read in the timed event's zone, which
                // then frames them.
                (event.start, event.end) = event.all_day_labels();
                event.time_zone = Some(event.time_zone.clone().unwrap_or_else(|| "UTC".into()));
            } else {
                // A flip back keeps the labels as UTC instants.
                event.time_zone = None;
            }
            event.written_start = None;
            event.start_spelling = Default::default();
            event.duration = None;
            event.end_spelling = Default::default();
        }
        event.is_all_day = all_day;
    }
    // Whether the event is ALREADY a series: an existing series keeps its
    // anchor on a UTC-spelled start, a one-off (or one becoming a series
    // in this patch) takes the supplied start's zone.
    let recurs = event.recurs();
    let start = obj
        .get("start")
        .map(|v| parse_graph_datetime(Some(v), "start"))
        .transpose()
        .map_err(bad)?;
    let end = obj
        .get("end")
        .map(|v| parse_graph_datetime(Some(v), "end"))
        .transpose()
        .map_err(bad)?;
    let recurrence_zone = graph_recurrence_zone(obj.get("recurrence")).map_err(bad)?;
    if start.is_some() || end.is_some() || recurrence_zone.is_some() {
        let start_given = start.is_some();
        let times = resolve_graph_times(GraphTimeWrite {
            start,
            end,
            recurrence_zone,
            is_all_day: event.is_all_day,
            // An all-day event's untouched half sits in its EFFECTIVE
            // frame: its own zone, else its calendar's, else UTC.
            prior_zone: Some(if event.is_all_day {
                Some(
                    event
                        .time_zone
                        .clone()
                        .or(calendar_zone)
                        .unwrap_or_else(|| "UTC".into()),
                )
            } else {
                event.time_zone.clone()
            }),
            recurs,
        })
        .map_err(bad)?;
        let zone_moved = times.zone != event.time_zone;
        event.time_zone = times.zone;
        if let Some(s) = times.start {
            event.set_written_start(s, times.written);
        } else if zone_moved {
            event.written_start = None;
            event.start_spelling = Default::default();
        }
        // Graph writes ends as instants: one in the patch replaces a
        // written duration, a start moved alone carries it along.
        match times.end {
            Some(e) => {
                event.end = e;
                event.duration = None;
                event.end_spelling = Default::default();
            }
            None if start_given || zone_moved => {
                event
                    .recompute_end()
                    .ok_or_else(|| bad("start (duration out of range)".into()))?;
            }
            None => {}
        }
    }
    // An all-day event spans at least one day: a supplied start label on
    // or past the KEPT end moves the end to the day after it; a supplied
    // end on or before the start is refused, never rewritten.
    if event.is_all_day && event.end <= event.start && obj.contains_key("end") {
        return Err(bad("an all-day end must fall after its start".into()));
    }
    if event.is_all_day && event.end <= event.start {
        event.end = event
            .start
            .checked_add(jiff::SignedDuration::from_hours(24))
            .unwrap_or(event.start);
    }
    for (k, v) in obj {
        match k.as_str() {
            "showAs" => event.availability = graph_availability(v).map_err(bad)?,
            "sensitivity" => event.privacy = graph_privacy(v).map_err(bad)?,
            "subject" => {
                event.subject = v.as_str().unwrap_or("").to_string();
            }
            "start" | "end" | "isAllDay" => {
                // Applied above.
            }
            "body" => {
                event.body_text = v.get("content").and_then(Value::as_str).map(str::to_string);
            }
            "location" => {
                event.location = v
                    .get("displayName")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            "attendees" => {
                let incoming = v
                    .as_array()
                    .map(|arr| arr.iter().filter_map(parse_graph_attendee).collect())
                    .unwrap_or_default();
                event.participants = crate::fixture::replace_mailbox_attendees(
                    incoming,
                    &event.participants,
                    |row, old| row.graph_type() == old.graph_type(),
                    |_, _| true,
                );
            }
            "recurrence" => {
                // A PATCH carrying `recurrence: null` clears
                // recurrence; a structured pattern/range replaces
                // it. A pattern the RRULE model cannot hold is refused
                // 400 (`parse_graph_recurrence`), never stored as a
                // different series or silently dropped.
                if v.is_null() {
                    event.recurrence_rule = None;
                } else {
                    event.recurrence_rule = parse_graph_recurrence(v).map_err(bad)?;
                }
                // A Graph recurrence is the whole schedule: the dates it
                // does not say go (edits on surviving slots carry).
                event.recurrence_exdates.clear();
                event.recurrence_rdates.clear();
            }
            _ => {
                // Quietly ignore properties v0 doesn't model.
            }
        }
    }
    Ok(())
}

/// Resolve a Graph `dateTimeTimeZone` (`{ dateTime, timeZone }`) to an
/// instant. Graph sends `dateTime` offsetless (`2026-03-02T10:00:00`,
/// often with a seven-digit fraction) and names the zone separately,
/// as a Windows id (`W. Europe Standard Time`) or an IANA id. So: an
/// explicit offset on `dateTime` wins; otherwise the wall-clock
/// reading is placed in `timeZone` (absent = UTC), resolved through
/// the bundled tzdb. A zone neither vocabulary knows is refused rather
/// than read as UTC, which would store a wrong instant. The fraction
/// is kept. `field` names the property for the error text.
/// One parsed Graph `dateTimeTimeZone`.
struct GraphWhen {
    /// The instant it names.
    at: jiff::Timestamp,
    /// The `dateTime` digits as written: an all-day value's date label
    /// is read from these, never from the instant (Oslo midnight is the
    /// previous day in UTC).
    civil: jiff::civil::DateTime,
    /// The zone `timeZone` names, as the event stores it (a Windows id
    /// mapped to its IANA zone; `None` for absent or UTC).
    zone: Option<String>,
    /// The same zone as an all-day event frames its dates in: the IANA
    /// name, `UTC` kept explicit (`Event::time_zone` on all-day).
    frame: String,
    /// The written digits when, read in the named zone, they fell in a
    /// gap (no offset given).
    written: Option<jiff::civil::DateTime>,
}

/// A create or patch's resolved times and the zone the event keeps.
/// `start` / `end` are `None` when the body leaves that half alone.
///
/// The fixture keeps ONE zone per event (`Event::time_zone`), where
/// Graph has `originalStartTimeZone`, `originalEndTimeZone` and the
/// series' `recurrence.range.recurrenceTimeZone`. The one kept is the
/// zone a client expands the event in:
///
/// - a `recurrenceTimeZone` the body names wins (it is the series
///   anchor);
/// - else on create, the start's zone;
/// - else on a patch, a supplied start's zone when the event is not
///   already a series, and the prior zone when it is. A PATCH can
///   express the new start in UTC or another zone. The start determines
///   the instant, while the series keeps its recurrence time zone
///   unless the body explicitly changes it.
///
/// An end in another zone still resolves to its own instant; only the
/// kept zone is single. All-day values become UTC-midnight date labels
/// read from the written digits; both must be midnight, in one zone,
/// and an all-day event keeps that zone as the frame of its dates
/// (`UTC` explicit), the zone Graph range reads place them in.
struct ResolvedTimes {
    start: Option<jiff::Timestamp>,
    end: Option<jiff::Timestamp>,
    zone: Option<String>,
    /// The start's written clock when it fell in a gap of the kept zone.
    written: Option<jiff::civil::DateTime>,
}

struct GraphTimeWrite {
    start: Option<GraphWhen>,
    end: Option<GraphWhen>,
    recurrence_zone: Option<Option<String>>,
    is_all_day: bool,
    /// The event's zone before the write; `None` on create.
    prior_zone: Option<Option<String>>,
    /// Whether the event was already a series before the write.
    recurs: bool,
}

fn resolve_graph_times(w: GraphTimeWrite) -> Result<ResolvedTimes, String> {
    let GraphTimeWrite {
        start,
        end,
        recurrence_zone,
        is_all_day,
        prior_zone,
        recurs,
    } = w;
    if is_all_day {
        // Graph requires an all-day start and end at midnight in one
        // zone; that zone frames the dates (`Event::time_zone`).
        let frames: Vec<&String> = start.iter().chain(end.iter()).map(|w| &w.frame).collect();
        if start
            .iter()
            .chain(end.iter())
            .any(|w| w.civil.time() != jiff::civil::Time::midnight())
        {
            return Err("an all-day start and end must be midnight".into());
        }
        // A patch naming one half is judged with the half it keeps: that
        // half's frame is the event's.
        let kept = match (frames.len(), &prior_zone) {
            (1, Some(Some(prior))) => Some(canonical_frame(prior)),
            _ => None,
        };
        if frames.windows(2).any(|p| p[0] != p[1]) || kept.is_some_and(|k| k != *frames[0]) {
            return Err("an all-day start and end must name the same time zone".into());
        }
        let zone = match frames.first() {
            Some(f) => Some((*f).clone()),
            None => prior_zone.flatten(),
        };
        let label = |w: &GraphWhen| {
            crate::timeutil::utc_midnight(w.civil.date())
                .ok_or_else(|| "all-day date out of range".to_string())
        };
        return Ok(ResolvedTimes {
            start: start.as_ref().map(label).transpose()?,
            end: end.as_ref().map(label).transpose()?,
            zone,
            written: None,
        });
    }
    let zone = match (recurrence_zone, prior_zone, &start) {
        (Some(rz), _, _) => rz,
        (None, None, Some(s)) => s.zone.clone(),
        (None, Some(_), Some(s)) if !recurs => s.zone.clone(),
        (None, Some(prior), _) => prior,
        (None, None, None) => None,
    };
    // The written clock is the anchor only in the zone the event keeps.
    let written = start
        .as_ref()
        .filter(|s| s.zone == zone)
        .and_then(|s| s.written);
    Ok(ResolvedTimes {
        start: start.map(|w| w.at),
        end: end.map(|w| w.at),
        zone,
        written,
    })
}

/// `recurrence.range.recurrenceTimeZone` as the event would store it:
/// `None` when absent, `Some(None)` for UTC.
fn graph_recurrence_zone(recurrence: Option<&Value>) -> Result<Option<Option<String>>, String> {
    let Some(z) = recurrence
        .and_then(|r| r.get("range"))
        .and_then(|r| r.get("recurrenceTimeZone"))
        .filter(|z| !z.is_null())
    else {
        return Ok(None);
    };
    let z = z
        .as_str()
        .ok_or("recurrence.range.recurrenceTimeZone must be a string")?;
    let tz = crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::IanaAndWindows)
        .ok_or_else(|| format!("unknown recurrence.range.recurrenceTimeZone '{z}'"))?;
    Ok(Some(crate::timeutil::stored_zone_name(&tz)))
}

fn parse_graph_datetime(v: Option<&Value>, field: &str) -> Result<GraphWhen, String> {
    let s = v
        .and_then(|v| v.get("dateTime"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {field}.dateTime"))?;
    let parts = crate::timeutil::parse_wire_parts(s)
        .map_err(|e| format!("malformed {field}.dateTime: {e}"))?;
    // Absent = UTC; present must be a string naming a known zone (a
    // null or other JSON type is malformed input, not an omission to
    // default). Validated even when the offset wins below, so a bad
    // zone is never accepted just because it went unused.
    let zone = match v.and_then(|v| v.get("timeZone")) {
        None => "UTC",
        Some(Value::String(z)) => z.as_str(),
        Some(_) => return Err(format!("{field}.timeZone must be a string")),
    };
    let tz = crate::timeutil::resolve_zone(zone, crate::timeutil::ZoneIds::IanaAndWindows)
        .ok_or_else(|| format!("unknown {field}.timeZone '{zone}'"))?;
    let (at, written) = match parts.instant() {
        Some(ts) => (ts, None),
        None => crate::timeutil::written_instant(parts.civil, Some(&tz))
            .ok_or_else(|| format!("{field}.dateTime out of range"))?,
    };
    Ok(GraphWhen {
        at,
        civil: parts.civil,
        zone: crate::timeutil::stored_zone_name(&tz),
        frame: frame_name(&tz),
        written,
    })
}

/// The name an all-day frame is stored and compared under: the zone's
/// IANA name, every UTC spelling (`UTC`, `Etc/UTC`, a Windows UTC id)
/// as `UTC`.
fn frame_name(tz: &jiff::tz::TimeZone) -> String {
    crate::timeutil::stored_zone_name(tz).unwrap_or_else(|| "UTC".into())
}

/// [`frame_name`] of a stored zone name; the name itself when it no
/// longer resolves.
fn canonical_frame(name: &str) -> String {
    crate::timeutil::resolve_zone(name, crate::timeutil::ZoneIds::IanaAndWindows)
        .map_or_else(|| name.to_string(), |tz| frame_name(&tz))
}

fn parse_graph_attendee(v: &Value) -> Option<EventParticipant> {
    let email = v
        .get("emailAddress")
        .and_then(|e| e.get("address"))
        .and_then(Value::as_str)?;
    let name = v
        .get("emailAddress")
        .and_then(|e| e.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|n| !n.is_empty());
    // Graph carries the attendee's RSVP under `status.response`
    // (`notResponded` / `accepted` / `declined` / `tentativelyAccepted`).
    // An absent / unrecognised value defaults to needs-action.
    let status = v
        .get("status")
        .and_then(|s| s.get("response"))
        .and_then(Value::as_str)
        .and_then(ParticipationStatus::parse)
        .unwrap_or_default();
    let mut row = EventParticipant {
        status,
        ..EventParticipant::new(CalendarAddress::from_mailbox(email.to_owned(), name)?)
    };
    match v.get("type").and_then(Value::as_str) {
        Some("optional") => row.roles = std::collections::BTreeSet::from(["optional".into()]),
        Some("resource") => row.kind = Some("resource".into()),
        _ => {}
    }
    Some(row)
}

// Err is an axum `Response` (large); allow rather than box (every `?`
// caller would otherwise have to unbox).
#[allow(clippy::result_large_err)]
async fn parse_json_body(body: AxumBody) -> Result<Value, Response> {
    let bytes = match axum::body::to_bytes(body, 1_048_576).await {
        Ok(b) => b,
        Err(e) => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "BadRequest",
                &format!("failed to read body: {e}"),
            ));
        }
    };
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            &format!("body is not JSON: {e}"),
        )
    })
}

// ── Serialisation ───────────────────────────────────────────────────

/// Resolve a calendar within one account. `default` resolves to that
/// account's default calendar (or its first if none is flagged
/// default). Scoping prevents the alias from leaking across accounts.
fn resolve_calendar<'a>(
    fixture: &'a Fixture,
    id_or_alias: &str,
    account_id: &'a str,
) -> Option<&'a Calendar> {
    if id_or_alias == "default" {
        let mut iter = fixture.calendars_for(account_id);
        let first = iter.next();
        return fixture
            .calendars_for(account_id)
            .find(|c| c.is_default)
            .or(first);
    }
    fixture
        .calendars_for(account_id)
        .find(|c| c.id == id_or_alias)
}

fn serialize_calendar(_fixture: &Fixture, c: &Calendar) -> Value {
    json!({
        "id": c.id,
        "name": c.name,
        "color": c.color,
        "isDefaultCalendar": c.is_default,
        // The fixture role's event-write rule; every event write in the
        // calendar is refused 403 when it is false (`deny_unwritable`).
        "canEdit": c.access_role.can_write_events(),
        "canShare": false,
        "canViewPrivateItems": true,
    })
}

fn event_change_key(fix: &Fixture, stored: &Event, id: &str) -> String {
    super::version::change_key(
        fix,
        &stored.account_id,
        crate::fixture::RecordKind::Event,
        &stored.id,
        id,
    )
}

/// Window rows stay content-only so a series touch does not re-emit
/// its unchanged slots or invalidate an otherwise identical frozen round.
fn versioned_event(fix: &Fixture, stored: &Event, mut row: Value) -> Value {
    let id = row["id"].as_str().expect("projected event id");
    let key = event_change_key(fix, stored, id);
    row["@odata.etag"] = Value::String(super::version::etag(&key));
    row["changeKey"] = Value::String(key);
    row
}

/// Use a Windows spelling only when the write resolver returns the
/// same stored frame and the spelling is usable on writeback.
fn all_day_zone_name(frame: &str) -> &str {
    crate::windows_zones::WINDOWS_TO_IANA
        .iter()
        .find(|(windows, iana)| *iana == frame && windows.contains(' '))
        .map_or(frame, |(windows, _)| *windows)
}

fn apply_all_day_preference(row: &mut Value, headers: &HeaderMap) {
    if row["isAllDay"] != true {
        return;
    }
    let zone = row["originalStartTimeZone"]
        .as_str()
        .expect("projected event zone");
    let wants_own_zone = headers
        .get_all("prefer")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|item| item.split_once('='))
        .any(|(name, value)| {
            name.trim().eq_ignore_ascii_case("outlook.timezone")
                && value
                    .trim()
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    == Some(zone)
        });
    if wants_own_zone {
        let zone = zone.to_owned();
        for bound in ["start", "end"] {
            // These UTC timestamps store date labels. Echo the civil
            // midnight digits directly, including on DST gap dates.
            let date = row[bound]["dateTime"]
                .as_str()
                .expect("projected event bound");
            row[bound] = json!({ "dateTime": date.trim_end_matches('Z'), "timeZone": zone });
        }
    }
}

fn serialize_event(fixture: &Fixture, e: &Event) -> Value {
    // Graph has no floating time: a floating event reads as it does in
    // its calendar's zone (`recurrence::floating`).
    let e = &*crate::recurrence::floating::projected(e, &calendar_zone(fixture, e));
    let mut out = Map::new();
    out.insert("id".to_string(), Value::String(e.id.clone()));
    out.insert(
        "calendarId".to_string(),
        Value::String(e.calendar_id.clone()),
    );
    out.insert("subject".to_string(), Value::String(e.subject.clone()));
    out.insert(
        "isCancelled".into(),
        Value::Bool(e.status == Some(crate::fixture::EventStatus::Cancelled)),
    );
    if let Some(availability) = e.availability {
        use crate::fixture::EventAvailability::*;
        out.insert(
            "showAs".into(),
            json!(match availability {
                Free => "free",
                Tentative => "tentative",
                Busy => "busy",
                OutOfOffice => "oof",
                WorkingElsewhere => "workingElsewhere",
                Unknown => "unknown",
            }),
        );
    }
    if let Some(privacy) = e.privacy {
        use crate::fixture::EventPrivacy::*;
        out.insert(
            "sensitivity".into(),
            json!(match privacy {
                Public => "normal",
                Private => "private",
                Personal => "personal",
                Secret => "confidential",
            }),
        );
    }
    if let Some(p) = &e.body_preview {
        out.insert("bodyPreview".to_string(), Value::String(p.clone()));
    }
    out.insert(
        "body".to_string(),
        json!({
            "contentType": "text",
            "content": e.body_text.clone().unwrap_or_default(),
        }),
    );
    out.insert(
        "start".to_string(),
        json!({
            "dateTime": e.start.to_string(),
            "timeZone": "UTC",
        }),
    );
    out.insert(
        "end".to_string(),
        json!({
            "dateTime": e.end.to_string(),
            "timeZone": "UTC",
        }),
    );
    let frame;
    let zone = if e.is_all_day {
        frame = frame_name(&all_day_frame(fixture, e));
        all_day_zone_name(&frame)
    } else {
        e.time_zone.as_deref().unwrap_or("UTC")
    };
    out.insert(
        "originalStartTimeZone".to_string(),
        Value::String(zone.to_string()),
    );
    out.insert(
        "originalEndTimeZone".to_string(),
        Value::String(zone.to_string()),
    );
    out.insert("isAllDay".to_string(), Value::Bool(e.is_all_day));
    if let Some(loc) = &e.location {
        out.insert("location".to_string(), json!({ "displayName": loc }));
    }
    if let Some(org) = e.organizer()
        && let Some(email) = org.address.mailbox()
    {
        out.insert(
            "organizer".to_string(),
            json!({
                "emailAddress": {
                    "name": org.address.name.clone().unwrap_or_default(),
                    "address": email,
                }
            }),
        );
    }
    let attendees: Vec<Value> = e
        .participants
        .iter()
        .filter(|row| row.attends())
        .filter_map(|a| {
            Some(json!({
                "emailAddress": {
                    "name": a.address.name.clone().unwrap_or_default(),
                    "address": a.address.mailbox()? ,
                },
                "type": a.graph_type(),
                "status": graph_response_status(a.status),
            }))
        })
        .collect();
    out.insert("attendees".to_string(), Value::Array(attendees));
    if let Some(account) = fixture.account(&e.account_id)
        && let Ok(Some(index)) = account_attendee(e, &account.name)
    {
        out.insert(
            "responseStatus".to_string(),
            graph_response_status(e.participants[index].status),
        );
    }
    // A pattern is served only when the schedule adds no slot to it: an
    // RDATE the rule does not generate has no Graph carrier, and a pattern
    // beside its occurrences would tell the client the series is the
    // pattern alone. The occurrences (`calendarView`, delta) carry every
    // slot either way; exclusions are Graph deleted occurrences and do not
    // suppress the pattern.
    let rule_slots = crate::recurrence::Series::of(e);
    let rule_slots = rule_slots.rule_slots();
    let described = e
        .recurrence_rdates
        .iter()
        .all(|r| rule_slots.slot_at(&rule_slots.stamp_at(*r)).is_some());
    if let Some(rrule) = &e.recurrence_rule
        && described
    {
        let parsed = crate::recurrence::ParsedRule::parse(rrule);
        if let Some(recurrence) =
            graph_recurrence(&parsed, e.anchor_civil(), zone, e.zone().as_ref())
        {
            out.insert("recurrence".to_string(), recurrence);
        }
    }
    let kind = if e.recurs() {
        "seriesMaster"
    } else {
        "singleInstance"
    };
    out.insert("type".to_string(), Value::String(kind.to_string()));
    Value::Object(out)
}

fn graph_response_status(status: ParticipationStatus) -> Value {
    json!({
        "response": status.as_graph(),
        "time": "0001-01-01T00:00:00Z",
    })
}

/// One occurrence of the series `e` as `calendarView` and a GET of its
/// id serve it: the occurrence materialized from the master (its
/// override applied, [`Event::materialize`]) with the slot's instance id,
/// `type: occurrence` (`exception` when edited), `seriesMasterId`,
/// `originalStart` (the SLOT's start in UTC, which the client reads as the
/// recurrence id and which a time move leaves alone) and no
/// `recurrence`, which the client would otherwise attach to every
/// occurrence and turn a time move into a series restart.
fn serialize_occurrence(fix: &Fixture, e: &Event, occ: &crate::recurrence::Occurrence) -> Value {
    // A floating series' occurrence is served as it reads in the calendar
    // zone; its id keeps the civil slot key.
    let framed;
    let (eff, occ) = if crate::recurrence::floating::has_floating(e) {
        let zone = calendar_zone(fix, e);
        framed = crate::recurrence::Series::of(e)
            .in_frame(&zone)
            .occurrence_at(&occ.stamp())
            .unwrap_or_else(|| occ.clone());
        (
            crate::recurrence::floating::materialize_framed(e, &framed, &zone),
            &framed,
        )
    } else {
        (e.materialize(occ), occ)
    };
    let mut v = serialize_event(fix, &eff);
    if let Value::Object(out) = &mut v {
        out.remove("recurrence");
        out.insert(
            "id".to_string(),
            Value::String(crate::recurrence::instance_id(&e.id, occ)),
        );
        let kind = if occ.overridden {
            "exception"
        } else {
            "occurrence"
        };
        out.insert("type".to_string(), Value::String(kind.into()));
        out.insert("seriesMasterId".to_string(), Value::String(e.id.clone()));
        out.insert(
            "originalStart".to_string(),
            Value::String(occ.slot.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()),
        );
    }
    v
}

/// Translate a parsed RRULE into Graph's structured `recurrence`
/// object. See `reference/ratatoskr-graph-surface.md` for the schema
/// reference and Stage-1 scope. `start` is the series' LOCAL start in
/// `zone` (the event's own zone): Graph reads `range.startDate` and
/// every implicit weekday / day-of-month / month default as local
/// values, so an Oslo Monday 00:30 series is a Monday series even
/// though it starts on Sunday in UTC.
fn graph_recurrence(
    rule: &crate::recurrence::ParsedRule,
    start: jiff::civil::DateTime,
    zone: &str,
    tz: Option<&jiff::tz::TimeZone>,
) -> Option<Value> {
    use crate::recurrence::Frequency;
    let rule = &graph_shape(rule)?;
    let freq = rule.freq?;
    let interval = rule.interval.unwrap_or(1);

    let pattern = match freq {
        Frequency::Daily => json!({
            "type": "daily",
            "interval": interval,
        }),
        // Weekdays-only daily (`FREQ=DAILY;BYDAY=MO,...`) is a weekly
        // pattern on those days (`graph_shape` admits it only at
        // interval 1, where the two are the same series).
        Frequency::Weekly => {
            let days = if rule.by_day.is_empty() {
                vec![weekday_of(start).graph().to_string()]
            } else {
                rule.by_day
                    .iter()
                    .map(|d| d.weekday.graph().to_string())
                    .collect()
            };
            json!({
                "type": "weekly",
                "interval": interval,
                "daysOfWeek": days,
                // RFC 5545's default week start is Monday.
                "firstDayOfWeek": rule.wkst.unwrap_or(crate::recurrence::Weekday::Mo).graph(),
            })
        }
        // A BYDAY rule projects only as the relative pattern Graph has:
        // exactly one weekday, an ordinal Graph can name, no BYMONTHDAY
        // (and, yearly, exactly one BYMONTH: a yearly ordinal without one
        // is the nth weekday of the YEAR). Anything else - an imported
        // CalDAV / Google rule - projects no `recurrence` rather than a
        // different series.
        Frequency::Monthly if !rule.by_day.is_empty() => {
            let (day, index) = relative_day(rule)?;
            json!({
                "type": "relativeMonthly",
                "interval": interval,
                "daysOfWeek": [day],
                "index": index,
            })
        }
        Frequency::Yearly if !rule.by_day.is_empty() => {
            let (day, index) = relative_day(rule)?;
            let [month] = rule.by_month.as_slice() else {
                return None;
            };
            json!({
                "type": "relativeYearly",
                "interval": interval,
                "daysOfWeek": [day],
                "index": index,
                "month": month,
            })
        }
        Frequency::Monthly => {
            if let Some(&day) = rule.by_month_day.first().filter(|d| **d > 0) {
                json!({
                    "type": "absoluteMonthly",
                    "interval": interval,
                    "dayOfMonth": day,
                })
            } else {
                json!({
                    "type": "absoluteMonthly",
                    "interval": interval,
                    "dayOfMonth": u32::try_from(start.day()).unwrap_or(1),
                })
            }
        }
        Frequency::Yearly => {
            let month = rule
                .by_month
                .first()
                .copied()
                .unwrap_or_else(|| u8::try_from(start.month()).unwrap_or(1));
            if let Some(&day) = rule.by_month_day.first().filter(|d| **d > 0) {
                json!({
                    "type": "absoluteYearly",
                    "interval": interval,
                    "dayOfMonth": day,
                    "month": month,
                })
            } else {
                json!({
                    "type": "absoluteYearly",
                    "interval": interval,
                    "dayOfMonth": u32::try_from(start.day()).unwrap_or(1),
                    "month": month,
                })
            }
        }
    };

    let start_date = start.strftime("%Y-%m-%d").to_string();
    let range = if let Some(count) = rule.count {
        json!({
            "type": "numbered",
            "startDate": start_date,
            "numberOfOccurrences": count,
            "recurrenceTimeZone": zone,
        })
    } else if let Some(until) = rule.until {
        json!({
            "type": "endDate",
            "startDate": start_date,
            "endDate": graph_end_date(until, start, tz).strftime("%Y-%m-%d").to_string(),
            "recurrenceTimeZone": zone,
        })
    } else {
        json!({
            "type": "noEnd",
            "startDate": start_date,
            "recurrenceTimeZone": zone,
        })
    };

    Some(json!({ "pattern": pattern, "range": range }))
}

/// The rule in the shape a Graph `patternedRecurrence` can say, or
/// `None` when no pattern describes the same series (the master is then
/// served with no `recurrence`; its occurrences on `calendarView` are
/// still right). Two rewrites are equivalent and taken: a DAILY rule
/// limited by weekdays at interval 1 is the weekly pattern on those days,
/// and a single plain weekday with one BYSETPOS (1..4 or -1) in a
/// MONTHLY or YEARLY rule is that ordinal weekday. Everything Graph has
/// no field for (BYYEARDAY, BYWEEKNO, times of day, several month days
/// or months, a negative month day, other set positions) is refused.
fn graph_shape(rule: &crate::recurrence::ParsedRule) -> Option<crate::recurrence::ParsedRule> {
    use crate::recurrence::{ByDay, Frequency};
    let mut r = rule.clone();
    if !r.unmodelled.is_empty()
        || !r.by_year_day.is_empty()
        || !r.by_week_no.is_empty()
        || !r.by_hour.is_empty()
        || !r.by_minute.is_empty()
        || !r.by_second.is_empty()
        || r.by_month_day.len() > 1
        || r.by_month_day.iter().any(|d| *d < 0)
        || r.by_month.len() > 1
    {
        return None;
    }
    if !r.by_set_pos.is_empty() {
        let (
            [pos],
            [
                ByDay {
                    ordinal: None,
                    weekday,
                },
            ],
        ) = (r.by_set_pos.as_slice(), r.by_day.as_slice())
        else {
            return None;
        };
        if !matches!(r.freq, Some(Frequency::Monthly | Frequency::Yearly))
            || graph_week_index(i32::from(*pos)).is_none()
        {
            return None;
        }
        r.by_day = vec![ByDay {
            ordinal: Some(i32::from(*pos)),
            weekday: *weekday,
        }];
        r.by_set_pos.clear();
    }
    match r.freq? {
        Frequency::Daily => {
            if !r.by_month_day.is_empty() || !r.by_month.is_empty() {
                return None;
            }
            if !r.by_day.is_empty() {
                if r.interval.unwrap_or(1) != 1 {
                    return None;
                }
                r.freq = Some(Frequency::Weekly);
            }
        }
        Frequency::Weekly => {
            if !r.by_month_day.is_empty() || !r.by_month.is_empty() {
                return None;
            }
        }
        Frequency::Monthly => {
            if !r.by_month.is_empty() || (!r.by_day.is_empty() && relative_day(&r).is_none()) {
                return None;
            }
        }
        Frequency::Yearly => {
            if !r.by_day.is_empty() && relative_day(&r).is_none() {
                return None;
            }
            // A yearly month day with no month recurs every month (no
            // DTSTART default applies once a day part is given).
            if !r.by_month_day.is_empty() && r.by_month.is_empty() {
                return None;
            }
        }
    }
    if r.by_day.iter().any(|d| d.ordinal.is_some())
        && !matches!(r.freq, Some(Frequency::Monthly | Frequency::Yearly))
    {
        return None;
    }
    Some(r)
}

/// Graph `range.endDate` (an inclusive LOCAL date in the series zone)
/// for a stored `UNTIL`. A DATE bound is that date. A UTC or floating
/// cutoff names the last local day whose series start is not past it:
/// the cutoff's local date when the series clock time on that date is
/// at or before the cutoff, else the day before (a daily 09:00 Oslo
/// series cut at 08:00 local ends the day before). Exact for a
/// fixed-clock series; Graph has no finer range type.
fn graph_end_date(
    until: crate::recurrence::Until,
    start: jiff::civil::DateTime,
    tz: Option<&jiff::tz::TimeZone>,
) -> jiff::civil::Date {
    use crate::recurrence::Until;
    let place = |dt: jiff::civil::DateTime| match tz {
        Some(tz) => crate::timeutil::local_to_instant(dt, tz),
        None => crate::timeutil::utc(dt),
    };
    let (cutoff, local) = match until {
        Until::Date(d) => return d,
        // The last instant the bound admits, as the expander reads it (a
        // fold's second reading included), not one resolution of it.
        Until::Floating(dt) => (until.last_instant(tz), dt),
        Until::Utc(t) => (
            Some(t),
            match tz {
                Some(tz) => crate::timeutil::instant_to_local(t, tz),
                None => crate::timeutil::civil_utc(t),
            },
        ),
    };
    let day = local.date();
    let series_start_that_day = place(day.to_datetime(start.time()));
    match (series_start_that_day, cutoff) {
        (Some(s), Some(c)) if s > c => day.yesterday().unwrap_or(day),
        _ => day,
    }
}

fn weekday_of(dt: jiff::civil::DateTime) -> crate::recurrence::Weekday {
    use crate::recurrence::Weekday;
    match dt.weekday() {
        jiff::civil::Weekday::Monday => Weekday::Mo,
        jiff::civil::Weekday::Tuesday => Weekday::Tu,
        jiff::civil::Weekday::Wednesday => Weekday::We,
        jiff::civil::Weekday::Thursday => Weekday::Th,
        jiff::civil::Weekday::Friday => Weekday::Fr,
        jiff::civil::Weekday::Saturday => Weekday::Sa,
        jiff::civil::Weekday::Sunday => Weekday::Su,
    }
}

fn graph_week_index(ordinal: i32) -> Option<&'static str> {
    match ordinal {
        1 => Some("first"),
        2 => Some("second"),
        3 => Some("third"),
        4 => Some("fourth"),
        -1 => Some("last"),
        _ => None,
    }
}

/// The one weekday and Graph `index` of a relative (`nth weekday`) rule,
/// or `None` when the rule is not that shape (see `graph_recurrence`).
fn relative_day(rule: &crate::recurrence::ParsedRule) -> Option<(&'static str, &'static str)> {
    let [only] = rule.by_day.as_slice() else {
        return None;
    };
    if !rule.by_month_day.is_empty() {
        return None;
    }
    Some((only.weekday.graph(), graph_week_index(only.ordinal?)?))
}

fn graph_index_to_ordinal(index: &str) -> Option<i32> {
    match index.to_ascii_lowercase().as_str() {
        "first" => Some(1),
        "second" => Some(2),
        "third" => Some(3),
        "fourth" => Some(4),
        "last" => Some(-1),
        _ => None,
    }
}

/// Inverse of [`graph_recurrence`]. Read Graph's structured
/// `recurrence: { pattern, range }` body and synthesise an RFC
/// 5545 RRULE string the fixture can store. A body the RRULE model
/// cannot hold is refused (`Err`, a 400) rather than stored as a
/// different series: a missing pattern / range, an unknown
/// `pattern.type`, and a relative pattern naming several weekdays
/// (Graph picks ONE qualifying day of the set, which needs BYSETPOS the
/// model does not keep). Graph's `range.endDate` is an inclusive local
/// date and is stored as a DATE `UNTIL`; the iCalendar emitters lower
/// it to the last second of that local day (`recurrence::lower_rrule`).
///
/// Graph models exceptions as a separate seriesMaster + exception
/// event pair rather than EXDATE arrays, so this function only
/// returns the RRULE string; recurrence_exdates stays empty on
/// the write path (callers can still author EXDATEs via the
/// fixture's static authoring shape).
fn parse_graph_recurrence(v: &Value) -> Result<Option<String>, String> {
    use crate::recurrence::{ByDay, Frequency, ParsedRule, Weekday};
    let refuse = |what: &str| format!("recurrence: {what}");
    let obj = v.as_object().ok_or_else(|| refuse("must be an object"))?;
    let pattern = obj
        .get("pattern")
        .and_then(Value::as_object)
        .ok_or_else(|| refuse("pattern missing"))?;
    let range = obj
        .get("range")
        .and_then(Value::as_object)
        .ok_or_else(|| refuse("range missing"))?;
    let ptype = pattern
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| refuse("pattern.type missing"))?;
    // Every listed day must be a day name; one that is not refuses the
    // write rather than being filtered out of it.
    let days_of_week = || -> Result<Vec<Weekday>, String> {
        pattern
            .get("daysOfWeek")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|d| {
                d.as_str()
                    .and_then(Weekday::parse_long)
                    .ok_or_else(|| refuse(&format!("daysOfWeek entry {d} is not a day name")))
            })
            .collect()
    };
    let relative_day = || -> Result<ByDay, String> {
        let days = days_of_week()?;
        let [day] = days.as_slice() else {
            return Err(refuse(
                "a relative pattern must name exactly one day of the week",
            ));
        };
        let index = match pattern.get("index") {
            None => "first",
            Some(v) => v
                .as_str()
                .filter(|s| graph_index_to_ordinal(s).is_some())
                .ok_or_else(|| refuse(&format!("index {v} is not first..fourth or last")))?,
        };
        Ok(ByDay {
            ordinal: graph_index_to_ordinal(index),
            weekday: *day,
        })
    };
    let month = || {
        pattern
            .get("month")
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|m| (1..=12).contains(m))
    };
    let interval = pattern
        .get("interval")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let mut rule = ParsedRule {
        freq: None,
        interval,
        ..Default::default()
    };
    match ptype.to_ascii_lowercase().as_str() {
        "daily" => rule.freq = Some(Frequency::Daily),
        "weekly" => {
            rule.freq = Some(Frequency::Weekly);
            rule.by_day = days_of_week()?
                .into_iter()
                .map(|w| ByDay {
                    ordinal: None,
                    weekday: w,
                })
                .collect();
            // The week start decides which weeks an interval skips; it is
            // stored as written (Graph's own default is Sunday) so the
            // pattern reads back as it was sent.
            rule.wkst = Some(match pattern.get("firstDayOfWeek") {
                None => Weekday::Su,
                Some(v) => v
                    .as_str()
                    .and_then(Weekday::parse_long)
                    .ok_or_else(|| refuse(&format!("firstDayOfWeek {v} is not a day name")))?,
            });
        }
        "absolutemonthly" => {
            rule.freq = Some(Frequency::Monthly);
            if let Some(d) = pattern
                .get("dayOfMonth")
                .and_then(Value::as_i64)
                .and_then(|n| i8::try_from(n).ok())
            {
                rule.by_month_day = vec![d];
            }
        }
        "relativemonthly" => {
            rule.freq = Some(Frequency::Monthly);
            rule.by_day = vec![relative_day()?];
        }
        "relativeyearly" => {
            rule.freq = Some(Frequency::Yearly);
            rule.by_day = vec![relative_day()?];
            rule.by_month = vec![month().ok_or_else(|| refuse("relativeYearly needs a month"))?];
        }
        "absoluteyearly" => {
            rule.freq = Some(Frequency::Yearly);
            if let Some(d) = pattern
                .get("dayOfMonth")
                .and_then(Value::as_i64)
                .and_then(|n| i8::try_from(n).ok())
            {
                rule.by_month_day = vec![d];
            }
            if let Some(m) = month() {
                rule.by_month = vec![m];
            }
        }
        other => return Err(refuse(&format!("pattern.type {other:?} is not modelled"))),
    }

    let rtype = range.get("type").and_then(Value::as_str).unwrap_or("noEnd");
    match rtype.to_ascii_lowercase().as_str() {
        "noend" => {}
        "enddate" => {
            let d = range
                .get("endDate")
                .and_then(Value::as_str)
                .and_then(|s| jiff::civil::Date::strptime("%Y-%m-%d", s).ok())
                .ok_or_else(|| refuse("an endDate range needs a yyyy-MM-dd endDate"))?;
            rule.until = Some(crate::recurrence::Until::Date(d));
        }
        "numbered" => {
            if let Some(n) = range
                .get("numberOfOccurrences")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
            {
                rule.count = Some(n);
            }
        }
        other => return Err(refuse(&format!("range.type {other:?} is not modelled"))),
    }

    Ok(crate::recurrence::format_rrule(&rule))
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Graph-style deletion stub for `events/delta`.
fn graph_event_tombstone(id: &str) -> Value {
    json!({
        "id": id,
        "@removed": { "reason": "deleted" },
    })
}

fn host_or_default(headers: &HeaderMap) -> String {
    headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("graph.microsoft.com")
        .to_string()
}

fn parse_skiptoken(t: Option<&str>) -> Option<u32> {
    let s = t?;
    s.strip_prefix("s.")?.parse().ok()
}
