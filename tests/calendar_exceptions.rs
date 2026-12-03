#![allow(clippy::unwrap_used)]

//! Edited single occurrences (recurrence exceptions) across every
//! calendar listener, against `fixtures/calendar-occurrences.toml`'s
//! `ev-night` (an Oslo weekly series of four Saturday 23:00 shifts from
//! 14 March 2026, the last excluded). bifrost's Graph inventory holds
//! occurrence ids, so it edits, answers and time-moves occurrences by
//! those ids; Google instance PATCH is the same flow. Every surface must
//! then serve the one edited occurrence: Graph `type: exception` with the
//! slot as `originalStart`, Google `originalStartTime`, a CalDAV
//! `RECURRENCE-ID` VEVENT and a JMAP `recurrenceOverrides` patch.

use std::path::Path;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{caldav, fixture, gcal, graph, routes, smtp};

const FIXTURE: &str = "fixtures/calendar-occurrences.toml";
/// The second shift: Saturday 21 March, 23:00 Oslo (CET).
const OCC: &str = "ev-night_20260321T220000Z";

struct Routers {
    gcal: axum::Router,
    graph: axum::Router,
    jmap: axum::Router,
    caldav: axum::Router,
}

fn routers() -> Routers {
    let fix = fixture::load(Path::new(FIXTURE)).unwrap();
    let handles = SharedHandles::for_test(fix);
    Routers {
        gcal: gcal::router(gcal::AppState {
            shared: handles.clone(),
        }),
        graph: graph::router(graph::AppState {
            shared: handles.clone(),
        }),
        caldav: caldav::router(caldav::AppState::for_test(handles.clone())),
        jmap: routes::router(routes::AppState {
            shared: handles,
            submission_log: smtp::SubmissionLog::default(),
            base_url: "http://localhost".into(),
        }),
    }
}

async fn http(
    r: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    let body = body.map_or_else(Body::empty, |v| Body::from(serde_json::to_vec(&v).unwrap()));
    let resp = r.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

async fn dav(r: &axum::Router, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:0")
        .header("Depth", "1")
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = r.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn view(lo: &str, hi: &str) -> String {
    format!("/v1.0/me/calendars/cal-1/calendarView?startDateTime={lo}&endDateTime={hi}&$top=100")
}

/// The `ev-night` rows of a listing (the calendar also holds an endless
/// daily series).
fn ids(v: &Value, key: &str) -> Vec<String> {
    v[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .filter(|id| id.starts_with("ev-night"))
        .collect()
}

fn query(after: &str, before: &str, text: Option<&str>) -> Value {
    let mut conditions = vec![
        json!({"inCalendar": "cal-1"}),
        json!({"after": after}),
        json!({"before": before}),
    ];
    if let Some(t) = text {
        conditions.push(json!({"text": t}));
    }
    json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
        "methodCalls": [["CalendarEvent/query", {
            "accountId": "account-1",
            "filter": {"operator": "AND", "conditions": conditions},
        }, "q"]],
    })
}

/// A Graph time move keeps the occurrence id and the slot as
/// `originalStart`; range reads find it at its new time and not at its
/// slot; a move onto an adjacent occurrence's day is refused.
#[tokio::test]
async fn graph_time_move_keeps_the_occurrence_id() {
    let r = routers();
    let (status, v) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({
            "start": {"dateTime": "2026-03-22T10:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-22T12:00:00", "timeZone": "UTC"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["id"], OCC);
    assert_eq!(v["type"], "exception");
    assert_eq!(v["seriesMasterId"], "ev-night");
    assert_eq!(v["originalStart"], "2026-03-21T22:00:00Z");
    assert_eq!(v["start"]["dateTime"], "2026-03-22T10:00:00Z");
    assert!(v.get("recurrence").is_none());

    let (_, at_new) = http(
        &r.graph,
        "GET",
        &view("2026-03-22T09:00:00Z", "2026-03-22T11:00:00Z"),
        None,
    )
    .await;
    assert_eq!(ids(&at_new, "value"), vec![OCC.to_string()]);
    let (_, at_slot) = http(
        &r.graph,
        "GET",
        &view("2026-03-21T21:00:00Z", "2026-03-21T23:00:00Z"),
        None,
    )
    .await;
    assert!(ids(&at_slot, "value").is_empty(), "{at_slot}");

    // Onto the next shift's day (Saturday 28 March, Oslo).
    let (status, v) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({
            "start": {"dateTime": "2026-03-28T08:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-28T09:00:00", "timeZone": "UTC"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "ErrorOccurrenceCrossingBoundary");
    // An occurrence cannot leave its series' kind.
    let (status, _) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({"isAllDay": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A field the exception does not set follows later master edits; one it
/// sets does not.
#[tokio::test]
async fn graph_exception_inherits_unset_fields_from_the_master() {
    let r = routers();
    let (status, _) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({"subject": "Swapped shift"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-night",
        Some(json!({"subject": "Late shift", "location": {"displayName": "Dock 4"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = http(&r.graph, "GET", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(v["subject"], "Swapped shift");
    assert_eq!(v["location"]["displayName"], "Dock 4");
    let (_, v) = http(
        &r.graph,
        "GET",
        "/v1.0/me/events/ev-night_20260314T220000Z",
        None,
    )
    .await;
    assert_eq!(v["subject"], "Late shift");
    assert_eq!(v["type"], "occurrence");
}

/// Answering one occurrence sets the caller's status on that slot only;
/// deleting an edited occurrence turns it into an exclusion.
#[tokio::test]
async fn graph_rsvp_and_delete_of_one_occurrence() {
    let r = routers();
    let me =
        json!({"emailAddress": {"address": "test@example.com", "name": "Me"}, "type": "required"});
    let (status, _) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-night",
        Some(json!({"attendees": [me]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = http(
        &r.graph,
        "POST",
        &format!("/v1.0/me/events/{OCC}/decline"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, v) = http(&r.graph, "GET", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(v["type"], "exception");
    assert_eq!(v["attendees"][0]["status"]["response"], "declined");
    let (_, v) = http(
        &r.graph,
        "GET",
        "/v1.0/me/events/ev-night_20260314T220000Z",
        None,
    )
    .await;
    assert_eq!(v["attendees"][0]["status"]["response"], "notResponded");

    let (status, _) = http(&r.graph, "DELETE", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = http(&r.graph, "GET", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, body) = dav(
        &r.caldav,
        "GET",
        "/calendars/account-1/cal-1/ev-night.ics",
        "",
    )
    .await;
    assert!(!body.contains("RECURRENCE-ID"), "{body}");
    assert!(body.contains("EXDATE"), "{body}");
}

/// A master write that moves the series drops every exception whose
/// slot the new series no longer generates.
#[tokio::test]
async fn reshaping_the_series_prunes_orphaned_exceptions() {
    let r = routers();
    let (status, _) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({"subject": "Swapped shift"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, v) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-night",
        Some(json!({
            "start": {"dateTime": "2026-03-15T22:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-16T06:00:00", "timeZone": "UTC"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, _) = http(&r.graph, "GET", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, body) = dav(
        &r.caldav,
        "GET",
        "/calendars/account-1/cal-1/ev-night.ics",
        "",
    )
    .await;
    assert!(!body.contains("RECURRENCE-ID"), "{body}");
    // The exclusions of vanished slots went with them: shifting the
    // series back brings every slot back plain, none revived as deleted
    // or edited.
    let (status, _) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-night",
        Some(json!({
            "start": {"dateTime": "2026-03-14T22:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-15T06:00:00", "timeZone": "UTC"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, v) = http(&r.graph, "GET", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["type"], "occurrence");
    assert_eq!(v["subject"], "Night shift");
    let (status, _) = http(
        &r.graph,
        "GET",
        "/v1.0/me/events/ev-night_20260404T210000Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// An answer equal to the inherited one is still the slot's own: a later
/// master answer does not reach it.
#[tokio::test]
async fn graph_rsvp_equal_to_the_inherited_answer_is_kept() {
    let r = routers();
    let me = json!({"emailAddress": {"address": "test@example.com"}, "type": "required"});
    let (status, _) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-night",
        Some(json!({"attendees": [me]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for uri in [
        "/v1.0/me/events/ev-night/accept",
        &format!("/v1.0/me/events/{OCC}/accept"),
    ] {
        let (status, _) = http(&r.graph, "POST", uri, Some(json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let (status, _) = http(
        &r.graph,
        "POST",
        "/v1.0/me/events/ev-night/decline",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, v) = http(&r.graph, "GET", &format!("/v1.0/me/events/{OCC}"), None).await;
    assert_eq!(v["attendees"][0]["status"]["response"], "accepted");
    let (_, v) = http(
        &r.graph,
        "GET",
        "/v1.0/me/events/ev-night_20260314T220000Z",
        None,
    )
    .await;
    assert_eq!(v["attendees"][0]["status"]["response"], "declined");
}

/// A Google instance PATCH moves the instance; its rows keep the slot as
/// `originalStartTime` and the id.
#[tokio::test]
async fn google_instance_patch_moves_the_instance() {
    let r = routers();
    let base = "/calendar/v3/calendars/cal-1/events";
    let (status, v) = http(
        &r.gcal,
        "PATCH",
        &format!("{base}/{OCC}"),
        Some(json!({
            "summary": "Swapped",
            "start": {"dateTime": "2026-03-22T10:00:00Z"},
            "end": {"dateTime": "2026-03-22T12:00:00Z"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["id"], OCC);
    assert_eq!(v["summary"], "Swapped");
    assert_eq!(v["originalStartTime"]["dateTime"], "2026-03-21T22:00:00Z");
    assert_eq!(v["start"]["dateTime"], "2026-03-22T10:00:00Z");
    let (_, list) = http(
        &r.gcal,
        "GET",
        &format!("{base}?singleEvents=true&orderBy=startTime&timeMin=2026-03-22T09:00:00Z&timeMax=2026-03-22T11:00:00Z"),
        None,
    )
    .await;
    assert_eq!(ids(&list, "items"), vec![OCC.to_string()]);
    let (_, got) = http(&r.gcal, "GET", &format!("{base}/{OCC}"), None).await;
    assert_eq!(got["summary"], "Swapped");
    assert_eq!(got["originalStartTime"], v["originalStartTime"]);
    // Recurrence and kind stay the series'.
    let (status, _) = http(
        &r.gcal,
        "PATCH",
        &format!("{base}/{OCC}"),
        Some(json!({"recurrence": ["RRULE:FREQ=DAILY"]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// CalDAV serves the exception as a detached `RECURRENCE-ID` VEVENT and
/// judges a calendar-query's prop-filter and time-range on the same
/// VEVENT; JMAP serves it as a `recurrenceOverrides` patch and finds a
/// retitled occurrence by `text`.
#[tokio::test]
async fn caldav_and_jmap_project_the_exception() {
    let r = routers();
    let (status, _) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({"subject": "Swapped shift"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = dav(
        &r.caldav,
        "GET",
        "/calendars/account-1/cal-1/ev-night.ics",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("RECURRENCE-ID;TZID=Europe/Oslo:20260321T230000"),
        "{body}"
    );
    assert!(body.contains("SUMMARY:Swapped shift"), "{body}");
    assert_eq!(body.matches("BEGIN:VEVENT").count(), 2, "{body}");

    let report = |start: &str, end: &str| {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
    <C:time-range start="{start}" end="{end}"/>
    <C:prop-filter name="SUMMARY"><C:text-match>Swapped</C:text-match></C:prop-filter>
  </C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#
        )
    };
    let (_, s) = dav(
        &r.caldav,
        "REPORT",
        "/calendars/account-1/cal-1/",
        &report("20260321T230000Z", "20260321T233000Z"),
    )
    .await;
    assert!(s.contains("ev-night"), "the detached VEVENT matches: {s}");
    let (_, s) = dav(
        &r.caldav,
        "REPORT",
        "/calendars/account-1/cal-1/",
        &report("20260314T230000Z", "20260314T233000Z"),
    )
    .await;
    assert!(
        !s.contains("ev-night"),
        "the master's occurrence does not borrow the title: {s}"
    );

    let (_, v) = http(
        &r.jmap,
        "POST",
        "/jmap/api",
        Some(json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [["CalendarEvent/get", {"accountId": "account-1", "ids": ["ev-night"]}, "g"]],
        })),
    )
    .await;
    let ev = &v["methodResponses"][0][1]["list"][0];
    assert_eq!(
        ev["recurrenceOverrides"]["2026-03-21T23:00:00"],
        json!({"title": "Swapped shift"}),
        "{ev}"
    );
    assert_eq!(
        ev["recurrenceOverrides"]["2026-04-04T23:00:00"],
        json!({"excluded": true})
    );

    let (_, v) = http(
        &r.jmap,
        "POST",
        "/jmap/api",
        Some(query(
            "2026-03-01T00:00:00",
            "2026-05-01T00:00:00",
            Some("Swapped"),
        )),
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["ids"], json!(["ev-night"]));
}

/// A frozen `calendarView/delta` round reports the edited occurrence as
/// one changed row under its unchanged id.
#[tokio::test]
async fn graph_delta_sees_one_changed_row() {
    let r = routers();
    let lo = "2026-03-10T00:00:00Z";
    let hi = "2026-04-10T00:00:00Z";
    let mut uri =
        format!("/v1.0/me/calendars/cal-1/calendarView/delta?startDateTime={lo}&endDateTime={hi}");
    let delta_link = loop {
        let (status, v) = http(&r.graph, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        if let Some(d) = v["@odata.deltaLink"].as_str() {
            break d.to_string();
        }
        uri = v["@odata.nextLink"].as_str().unwrap().to_string();
    };
    let (status, _) = http(
        &r.graph,
        "PATCH",
        &format!("/v1.0/me/events/{OCC}"),
        Some(json!({"subject": "Swapped shift"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let path = delta_link
        .split_once("/v1.0/")
        .map_or(delta_link.clone(), |(_, p)| format!("/v1.0/{p}"));
    let (status, v) = http(&r.graph, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let rows = v["value"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(rows[0]["id"], OCC);
    assert_eq!(rows[0]["type"], "exception");
}
