#![allow(clippy::unwrap_used)]

//! Occurrence expansion on every calendar listener, against
//! `fixtures/calendar-occurrences.toml` (an Oslo weekly series across
//! the 2026 spring transition with an excluded last occurrence, an
//! endless all-day daily series, a one-off) and, for the raw CalDAV
//! override path, `fixtures/calendar-pull-small.toml`'s `ev-series`.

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

/// gcal, Graph and JMAP routers over one fixture handle.
fn routers() -> (axum::Router, axum::Router, axum::Router) {
    routers_for(FIXTURE)
}

fn routers_for(path: &str) -> (axum::Router, axum::Router, axum::Router) {
    let fix = fixture::load(Path::new(path)).unwrap();
    let handles = SharedHandles::for_test(fix);
    (
        gcal::router(gcal::AppState {
            shared: handles.clone(),
        }),
        graph::router(graph::AppState {
            shared: handles.clone(),
        }),
        routes::router(routes::AppState {
            shared: handles,
            submission_log: smtp::SubmissionLog::default(),
            base_url: "http://localhost".into(),
        }),
    )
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

fn ids(v: &Value, key: &str) -> Vec<String> {
    v[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

const GCAL_RANGE: &str = "/calendar/v3/calendars/cal-1/events?singleEvents=true&orderBy=startTime\
&timeMin=2026-03-10T00:00:00Z&timeMax=2026-04-10T00:00:00Z";

#[tokio::test]
async fn google_single_events_lists_instances_keeping_the_wall_clock() {
    let (g, _, _) = routers();
    let (status, v) = http(&g, "GET", &format!("{GCAL_RANGE}&showDeleted=true"), None).await;
    assert_eq!(status, StatusCode::OK);
    let night: Vec<&Value> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["recurringEventId"] == "ev-night")
        .collect();
    let got: Vec<(&str, &str, &str)> = night
        .iter()
        .map(|e| {
            (
                e["id"].as_str().unwrap(),
                e["start"]["dateTime"].as_str().unwrap_or(""),
                e["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "ev-night_20260314T220000Z",
                "2026-03-14T22:00:00Z",
                "confirmed"
            ),
            (
                "ev-night_20260321T220000Z",
                "2026-03-21T22:00:00Z",
                "confirmed"
            ),
            (
                "ev-night_20260328T220000Z",
                "2026-03-28T22:00:00Z",
                "confirmed"
            ),
            // The excluded last one: a cancelled stub with only its
            // original start (23:00 CEST = 21:00Z).
            ("ev-night_20260404T210000Z", "", "cancelled"),
        ]
    );
    // The DST-crossing occurrence ends after the exact 8-hour span.
    assert_eq!(night[2]["end"]["dateTime"], "2026-03-29T06:00:00Z");
    assert_eq!(
        night[2]["originalStartTime"]["dateTime"],
        "2026-03-28T22:00:00Z"
    );
    assert_eq!(night[2]["originalStartTime"]["timeZone"], "Europe/Oslo");
    assert!(night[2].get("recurrence").is_none());
    assert_eq!(
        night[3]["originalStartTime"]["dateTime"],
        "2026-04-04T21:00:00Z"
    );
    // The endless all-day series: one date-labelled instance per day.
    let daily = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["recurringEventId"] == "ev-daily")
        .count();
    assert_eq!(daily, 31);
    assert!(v.get("nextSyncToken").is_none());

    // Without showDeleted the cancelled instance is absent.
    let (_, v) = http(&g, "GET", GCAL_RANGE, None).await;
    let got = ids(&v, "items");
    assert!(!got.iter().any(|i| i == "ev-night_20260404T210000Z"));
    assert!(got.iter().any(|i| i == "ev-single"));

    // Without singleEvents the master is listed once.
    let (_, v) = http(
        &g,
        "GET",
        "/calendar/v3/calendars/cal-1/events?timeMin=2026-03-29T00:00:00Z&timeMax=2026-03-30T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(ids(&v, "items"), vec!["ev-daily", "ev-night"]);

    // An expanded incremental sync is refused.
    let (status, _) = http(
        &g,
        "GET",
        "/calendar/v3/calendars/cal-1/events?singleEvents=true&syncToken=x",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn google_instance_ids_read_delete_and_refuse_patch() {
    let (g, _, _) = routers();
    let base = "/calendar/v3/calendars/cal-1/events";
    let (status, v) = http(
        &g,
        "GET",
        &format!("{base}/ev-night_20260321T220000Z"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["recurringEventId"], "ev-night");
    assert_eq!(v["start"]["dateTime"], "2026-03-21T22:00:00Z");
    // A stamp the series does not generate is no instance.
    let (status, _) = http(
        &g,
        "GET",
        &format!("{base}/ev-night_20260322T220000Z"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A single-instance PATCH edits that instance alone.
    let (status, v) = http(
        &g,
        "PATCH",
        &format!("{base}/ev-night_20260321T220000Z"),
        Some(json!({"summary": "moved"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["summary"], "moved");
    assert_eq!(v["id"], "ev-night_20260321T220000Z");
    // DELETE cancels it, edit and all: the master gains the exclusion.
    let (status, _) = http(
        &g,
        "DELETE",
        &format!("{base}/ev-night_20260321T220000Z"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, v) = http(
        &g,
        "GET",
        &format!("{base}/ev-night_20260321T220000Z"),
        None,
    )
    .await;
    assert_eq!(v["status"], "cancelled");
    let (status, _) = http(
        &g,
        "DELETE",
        &format!("{base}/ev-night_20260321T220000Z"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    let (_, master) = http(&g, "GET", &format!("{base}/ev-night"), None).await;
    assert!(
        master["recurrence"]
            .as_array()
            .unwrap()
            .contains(&json!("EXDATE:20260321T220000Z"))
    );
}

#[tokio::test]
async fn graph_calendar_view_serves_occurrences() {
    let (_, gr, _) = routers();
    let uri = "/v1.0/me/calendars/cal-1/calendarView?startDateTime=2026-03-28T00:00:00Z\
&endDateTime=2026-04-06T00:00:00Z&$top=4";
    let (status, v) = http(&gr, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK);
    let page = v["value"].as_array().unwrap();
    assert_eq!(page.len(), 4);
    let night = page
        .iter()
        .find(|e| e["seriesMasterId"] == "ev-night")
        .unwrap();
    assert_eq!(night["id"], "ev-night_20260328T220000Z");
    assert_eq!(night["type"], "occurrence");
    assert_eq!(night["originalStart"], "2026-03-28T22:00:00Z");
    assert_eq!(night["end"]["dateTime"], "2026-03-29T06:00:00Z");
    assert!(night.get("recurrence").is_none());
    // The continuation replays the window.
    let next = v["@odata.nextLink"].as_str().unwrap();
    assert!(
        next.contains("startDateTime=2026-03-28T00:00:00Z"),
        "{next}"
    );
    assert!(next.contains("endDateTime=2026-04-06T00:00:00Z"), "{next}");
    assert!(next.contains("$skiptoken=s.4"), "{next}");
    // The excluded occurrence is absent across the whole window.
    let all = "/v1.0/me/calendars/cal-1/calendarView?startDateTime=2026-03-28T00:00:00Z\
&endDateTime=2026-04-06T00:00:00Z&$top=100";
    let (_, v) = http(&gr, "GET", all, None).await;
    let got = ids(&v, "value");
    assert!(!got.iter().any(|i| i == "ev-night_20260404T210000Z"));
    assert!(!got.iter().any(|i| i == "ev-night"));
    // Occurrence reads and writes route through the instance id.
    let (status, v) = http(
        &gr,
        "GET",
        "/v1.0/me/events/ev-night_20260328T220000Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["type"], "occurrence");
    let (status, v) = http(
        &gr,
        "PATCH",
        "/v1.0/me/calendars/cal-1/events/ev-night_20260328T220000Z",
        Some(json!({"subject": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["type"], "exception");
    assert_eq!(v["subject"], "x");
    let (status, _) = http(
        &gr,
        "DELETE",
        "/v1.0/me/calendars/cal-1/events/ev-night_20260328T220000Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = http(
        &gr,
        "GET",
        "/v1.0/me/events/ev-night_20260328T220000Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, master) = http(&gr, "GET", "/v1.0/me/events/ev-night", None).await;
    assert_eq!(master["type"], "seriesMaster");
}

#[tokio::test]
async fn jmap_query_matches_series_with_independent_time_predicates() {
    let (_, _, j) = routers();
    let query = |after: &str, before: &str| {
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [["CalendarEvent/query", {
                "accountId": "account-1",
                "filter": {"operator": "AND", "conditions": [
                    {"inCalendar": "cal-1"}, {"after": after}, {"before": before}
                ]},
            }, "c0"]],
        })
    };
    let ids_of = |v: &Value| -> Vec<String> {
        v["methodResponses"][0][1]["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i.as_str().unwrap().to_string())
            .collect()
    };
    // 05:30Z on 29 March is inside the DST-crossing night only by its
    // exact span (it ends 06:00Z). The daily all-day series matches
    // every day; results sort by stored start.
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(query("2026-03-29T05:30:00", "2026-03-29T05:40:00")),
    )
    .await;
    assert_eq!(ids_of(&v), vec!["ev-daily", "ev-night"]);
    // This window falls between scheduled nights. Separate occurrences
    // can satisfy the lower and upper bounds of the unexpanded query.
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(query("2026-03-22T22:00:00", "2026-03-22T23:00:00")),
    )
    .await;
    assert_eq!(ids_of(&v), vec!["ev-daily", "ev-night"]);
    // The excluded final night cannot supply a qualifying end.
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(query("2026-04-04T22:00:00", "2026-04-04T23:00:00")),
    )
    .await;
    assert_eq!(ids_of(&v), vec!["ev-daily"]);
    // A window after COUNT ran out matches nothing but the daily series.
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(query("2026-05-02T00:00:00", "2026-05-03T00:00:00")),
    )
    .await;
    assert_eq!(ids_of(&v), vec!["ev-daily"]);
}

async fn caldav_report(fixture_path: &str, uri: &str, body: &str) -> (StatusCode, String) {
    let fix = fixture::load(Path::new(fixture_path)).unwrap();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
    let req = Request::builder()
        .method(Method::from_bytes(b"REPORT").unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:0")
        .header("Depth", "1")
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn time_range_query(start: &str, end: &str, prop: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
    <C:time-range start="{start}" end="{end}"/>{prop}
  </C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#
    )
}

/// The raw `ev-series` body moves its 8 June occurrence from 09:00 to
/// 10:00 (an override) and cancels 15 June: the moved time matches, the
/// vacated one does not, later Mondays do, and a prop-filter must hold
/// on the same VEVENT the time-range matched.
#[tokio::test]
async fn caldav_time_range_reads_raw_overrides() {
    let uri = "/calendars/account-1/cal-work/";
    let fx = "fixtures/calendar-pull-small.toml";
    let hit = |s: &str| s.contains("ev-series");
    let (status, s) = caldav_report(
        fx,
        uri,
        &time_range_query("20260608T101500Z", "20260608T102000Z", ""),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(hit(&s), "moved override time matches");
    let (_, s) = caldav_report(
        fx,
        uri,
        &time_range_query("20260608T091000Z", "20260608T092000Z", ""),
    )
    .await;
    assert!(!hit(&s), "the vacated master slot does not match");
    let (_, s) = caldav_report(
        fx,
        uri,
        &time_range_query("20260706T091000Z", "20260706T092000Z", ""),
    )
    .await;
    assert!(hit(&s), "a later Monday of the endless master matches");
    let moved_summary =
        r#"<C:prop-filter name="SUMMARY"><C:text-match>moved</C:text-match></C:prop-filter>"#;
    let (_, s) = caldav_report(
        fx,
        uri,
        &time_range_query("20260706T091000Z", "20260706T092000Z", moved_summary),
    )
    .await;
    assert!(
        !hit(&s),
        "the override's SUMMARY does not lend itself to the master's instance"
    );
    let (_, s) = caldav_report(
        fx,
        uri,
        &time_range_query("20260608T101500Z", "20260608T102000Z", moved_summary),
    )
    .await;
    assert!(hit(&s));
    // An empty window is malformed.
    let (status, _) = caldav_report(
        fx,
        uri,
        &time_range_query("20260608T101500Z", "20260608T101500Z", ""),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn caldav_time_range_expands_structured_series() {
    let uri = "/calendars/account-1/cal-1/";
    let (_, s) = caldav_report(
        FIXTURE,
        uri,
        &time_range_query("20260329T053000Z", "20260329T054000Z", ""),
    )
    .await;
    assert!(s.contains("ev-night"));
    let (_, s) = caldav_report(
        FIXTURE,
        uri,
        &time_range_query("20260404T220000Z", "20260404T230000Z", ""),
    )
    .await;
    assert!(!s.contains("ev-night"));
}

/// A DATE event is read in the REPORT's `C:timezone`: 10 May starts at
/// 22:00Z on the 9th in Oslo, and at midnight UTC by default.
#[tokio::test]
async fn caldav_dates_read_in_the_report_zone() {
    let uri = "/calendars/account-1/cal-2/";
    let range = time_range_query("20260509T223000Z", "20260509T224500Z", "");
    let (_, s) = caldav_report(FIXTURE, uri, &range).await;
    assert!(
        !s.contains("ev-allday"),
        "UTC frame: the 10th has not begun"
    );
    let oslo = range.replace("<C:filter>", &report_zone("Europe/Oslo"));
    let (status, s) = caldav_report(FIXTURE, uri, &oslo).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{s}");
    assert!(s.contains("ev-allday"), "Oslo frame: the 10th has begun");
    // A definition with no observance is no VTIMEZONE (RFC 5545 3.6.5),
    // even when its TZID names a known zone.
    let bare = range.replace(
        "<C:filter>",
        "<C:timezone>BEGIN:VCALENDAR\nBEGIN:VTIMEZONE\nTZID:Europe/Oslo\nEND:VTIMEZONE\nEND:VCALENDAR\n</C:timezone><C:filter>",
    );
    let (status, s) = caldav_report(FIXTURE, uri, &bare).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{s}");
    assert!(s.contains("valid-calendar-data"), "{s}");
}

/// A `C:timezone` element (followed by `<C:filter>`) naming `tzid`, with
/// one STANDARD observance: the shape RFC 4791 9.9 asks for.
fn report_zone(tzid: &str) -> String {
    format!(
        "<C:timezone>BEGIN:VCALENDAR\nBEGIN:VTIMEZONE\nTZID:{tzid}\nBEGIN:STANDARD\n\
         DTSTART:19700101T000000\nTZOFFSETFROM:+0000\nTZOFFSETTO:+0000\nEND:STANDARD\n\
         END:VTIMEZONE\nEND:VCALENDAR\n</C:timezone><C:filter>"
    )
}

/// A REPORT naming no `C:timezone` reads DATE values in the collection's
/// zone (RFC 4791 7.3, `Calendar::time_zone`), as REPORTs do:
/// Tokyo's 10 May has begun at 9 May 15:30Z. An explicit `C:timezone`
/// still wins.
#[tokio::test]
async fn caldav_dates_default_to_the_collection_zone() {
    let fixture = "fixtures/calendar-frames.toml";
    let uri = "/calendars/account-1/cal-tokyo/";
    let range = time_range_query("20260509T153000Z", "20260509T154500Z", "");
    let (status, s) = caldav_report(fixture, uri, &range).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{s}");
    assert!(s.contains("ev-tokyo.ics"), "collection frame: {s}");
    let utc = range.replace("<C:filter>", &report_zone("Etc/UTC"));
    let (_, s) = caldav_report(fixture, uri, &utc).await;
    assert!(!s.contains("ev-tokyo.ics"), "UTC frame: {s}");
}

#[tokio::test]
async fn graph_occurrence_routes_respect_the_calendar_segment() {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let gr = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    // ev-001 lives in cal-work, not cal-personal.
    let (status, _) = http(
        &gr,
        "DELETE",
        "/v1.0/me/calendars/cal-personal/events/ev-001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = http(
        &gr,
        "GET",
        "/v1.0/me/calendars/cal-work/events/ev-001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// A bounded window is served whole however many instances it holds.
#[tokio::test]
async fn bounded_windows_are_not_capped() {
    let (g, gr, _) = routers();
    let (status, v) = http(
        &g,
        "GET",
        "/calendar/v3/calendars/cal-1/events?singleEvents=true&maxResults=2500\
&timeMin=2026-03-01T00:00:00Z&timeMax=2029-03-01T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let daily = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["recurringEventId"] == "ev-daily")
        .count();
    assert_eq!(daily, 1096);
    let (_, v) = http(
        &gr,
        "GET",
        "/v1.0/me/calendars/cal-1/calendarView?startDateTime=2026-03-01T00:00:00Z\
&endDateTime=2029-03-01T00:00:00Z&$top=10&$skiptoken=s.1095",
        None,
    )
    .await;
    assert_eq!(v["value"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn writes_refuse_reserved_ids_and_unexpandable_rules() {
    let (g, _, _) = routers();
    let (status, _) = http(
        &g,
        "POST",
        "/calendar/v3/calendars/cal-1/events",
        Some(json!({
            "summary": "hourly",
            "start": {"dateTime": "2026-03-01T09:00:00Z"},
            "end": {"dateTime": "2026-03-01T10:00:00Z"},
            "recurrence": ["RRULE:FREQ=HOURLY"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let fix = fixture::load(Path::new(FIXTURE)).unwrap();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nDTSTART:20260301T090000Z\r\n\
DTEND:20260301T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let req = Request::builder()
        .method("PUT")
        .uri("/calendars/account-1/cal-1/ev-night_20260301T090000Z.ics")
        .header(header::HOST, "127.0.0.1:0")
        .header(header::CONTENT_TYPE, "text/calendar")
        .body(Body::from(ics))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// A GET with a delta `Prefer` (page size 2), returning the body
/// and the path of whichever link it carries.
async fn delta_page(r: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "127.0.0.1:9999")
        .header("prefer", "odata.maxpagesize=2, outlook.timezone=\"UTC\"")
        .body(Body::empty())
        .unwrap();
    let resp = r.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn link(v: &Value, key: &str) -> Option<String> {
    v[key]
        .as_str()
        .map(|l| l.strip_prefix("http://127.0.0.1:9999").unwrap().to_string())
}

/// Graph `calendarView/delta` serves the rows `calendarView` serves
/// (occurrences, never the series master), pages a frozen round so a
/// write mid-walk does not shift it, and reports that write next round
/// as a tombstone under the occurrence's instance id.
#[tokio::test]
async fn graph_delta_walks_occurrences_in_frozen_rounds() {
    let (_, gr, _) = routers();
    let start = "/v1.0/me/calendars/cal-1/calendarView/delta\
?startDateTime=2026-03-20T00:00:00Z&endDateTime=2026-03-23T00:00:00Z";
    let (status, page1) = delta_page(&gr, start).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ids(&page1, "value"),
        ["ev-daily_20260320", "ev-daily_20260321"]
    );
    let next = link(&page1, "@odata.nextLink").unwrap();
    // Delete the night occurrence the frozen second page holds.
    let (status, _) = http(
        &gr,
        "DELETE",
        "/v1.0/me/events/ev-night_20260321T220000Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, page2) = delta_page(&gr, &next).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ids(&page2, "value"),
        ["ev-night_20260321T220000Z", "ev-daily_20260322"]
    );
    assert_eq!(page2["value"][0]["type"], "occurrence");
    assert_eq!(page2["value"][0]["seriesMasterId"], "ev-night");
    // A next link replays its page, at the page size the round was
    // built with whatever a retry asks for.
    let req = Request::builder()
        .method("GET")
        .uri(&next)
        .header(header::HOST, "127.0.0.1:9999")
        .header("prefer", "odata.maxpagesize=1")
        .body(Body::empty())
        .unwrap();
    let resp = gr.clone().oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let again: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(again["value"], page2["value"]);
    let delta = link(&page2, "@odata.deltaLink").unwrap();
    // The next round: the deleted occurrence leaves under its own id.
    let (_, round) = delta_page(&gr, &delta).await;
    assert_eq!(round["value"].as_array().unwrap().len(), 1, "{round}");
    assert_eq!(round["value"][0]["id"], "ev-night_20260321T220000Z");
    assert_eq!(round["value"][0]["@removed"]["reason"], "deleted");
    let settled = link(&round, "@odata.deltaLink").unwrap();
    let (_, quiet) = delta_page(&gr, &settled).await;
    assert!(quiet["value"].as_array().unwrap().is_empty());
    assert_eq!(link(&quiet, "@odata.deltaLink").unwrap(), settled);

    // An incremental round is frozen too: renaming the daily series
    // changes its three rows; a delete during the walk does not reach the
    // second page, which a next link replays whatever page size the
    // retry asks for.
    let (status, _) = http(
        &gr,
        "PATCH",
        "/v1.0/me/events/ev-daily",
        Some(json!({"subject": "Renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, first) = delta_page(&gr, &settled).await;
    assert_eq!(
        ids(&first, "value"),
        ["ev-daily_20260320", "ev-daily_20260321"]
    );
    let next = link(&first, "@odata.nextLink").unwrap();
    let (status, _) = http(&gr, "DELETE", "/v1.0/me/events/ev-daily_20260322", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let req = Request::builder()
        .method("GET")
        .uri(&next)
        .header(header::HOST, "127.0.0.1:9999")
        .header("prefer", "odata.maxpagesize=1")
        .body(Body::empty())
        .unwrap();
    let resp = gr.clone().oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let second: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(ids(&second, "value"), ["ev-daily_20260322"]);
    assert_eq!(second["value"][0]["subject"], "Renamed");
    let (_, after) = delta_page(&gr, &link(&second, "@odata.deltaLink").unwrap()).await;
    assert_eq!(ids(&after, "value"), ["ev-daily_20260322"]);
    assert_eq!(after["value"][0]["@removed"]["reason"], "deleted");
    // A position the server never issued names no page, aligned or not.
    let token = next.split("$skiptoken=").nth(1).unwrap().to_string();
    let parts: Vec<&str> = token.split('.').collect();
    let (round_id, tag) = (parts[1], parts[3]);
    for forged in [
        format!("r.{round_id}.0.{tag}"),
        format!("r.{round_id}.1.{tag}"),
        format!("r.{round_id}.18446744073709551615.{tag}"),
        format!("r.{round_id}.2"),
        format!("r.{round_id}.2.{tag}.x"),
    ] {
        let (status, _) = delta_page(
            &gr,
            &format!("/v1.0/me/calendars/cal-1/calendarView/delta?$skiptoken={forged}"),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{forged}");
    }
    // An unknown round is gone.
    let (status, _) = delta_page(
        &gr,
        "/v1.0/me/calendars/cal-1/calendarView/delta?$skiptoken=r.nope.2",
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
}

/// A duration written as nominal days ends every occurrence by the
/// written day: the 28 March Oslo occurrence ends 12:00 CEST next day
/// (23 exact hours), the others after 24. CalDAV and JMAP serve the
/// duration back as written.
#[tokio::test]
async fn a_written_duration_ends_each_occurrence_by_its_day() {
    let (_, gr, j) = routers_for("fixtures/calendar-frames.toml");
    let (status, v) = http(
        &gr,
        "GET",
        "/v1.0/me/calendars/cal-oslo/calendarView?startDateTime=2026-03-01T00:00:00Z\
&endDateTime=2026-05-01T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ends: Vec<(&str, &str)> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["start"]["dateTime"].as_str().unwrap(),
                e["end"]["dateTime"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ends,
        [
            ("2026-03-21T11:00:00Z", "2026-03-22T11:00:00Z"),
            ("2026-03-28T11:00:00Z", "2026-03-29T10:00:00Z"),
            ("2026-04-04T10:00:00Z", "2026-04-05T10:00:00Z"),
        ]
    );
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [["CalendarEvent/get", {"accountId": "account-1", "ids": ["ev-day"]}, "c0"]],
        })),
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["list"][0]["duration"], "P1D");
    let ics = caldav_get(
        "fixtures/calendar-frames.toml",
        "/calendars/account-1/cal-oslo/ev-day.ics",
    )
    .await;
    assert!(ics.contains("DURATION:P1D\r\n"), "{ics}");
    assert!(!ics.contains("DTEND"), "{ics}");
}

async fn caldav_get(fixture_path: &str, uri: &str) -> String {
    let fix = fixture::load(Path::new(fixture_path)).unwrap();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "127.0.0.1:0")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A JMAP write at 02:30 on the Oslo spring-forward day stores the
/// resolved 03:30 but keeps the written clock: the series recurs at
/// 02:30, and `start` reads back as written.
#[tokio::test]
async fn a_gap_written_start_recurs_at_the_written_clock() {
    let (_, gr, j) = routers_for("fixtures/calendar-frames.toml");
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [["CalendarEvent/set", {
                "accountId": "account-1",
                "create": {"n1": {
                    "calendarIds": {"cal-oslo": true},
                    "title": "Early",
                    "start": "2026-03-29T02:30:00",
                    "timeZone": "Europe/Oslo",
                    "duration": "PT1H",
                    "recurrenceRules": [{"@type": "RecurrenceRule", "frequency": "weekly", "count": 2}],
                }},
            }, "c0"]],
        })),
    )
    .await;
    let id = v["methodResponses"][0][1]["created"]["n1"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
        .to_string();
    let (_, v) = http(
        &gr,
        "GET",
        "/v1.0/me/calendars/cal-oslo/calendarView?startDateTime=2026-03-28T00:00:00Z\
&endDateTime=2026-04-10T00:00:00Z",
        None,
    )
    .await;
    let starts: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["seriesMasterId"] == id.as_str())
        .map(|e| e["start"]["dateTime"].as_str().unwrap())
        .collect();
    // 03:30 CEST (01:30Z), then 02:30 CEST (00:30Z).
    assert_eq!(starts, ["2026-03-29T01:30:00Z", "2026-04-05T00:30:00Z"]);
    let (_, v) = http(
        &j,
        "POST",
        "/jmap/api",
        Some(json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [["CalendarEvent/get", {"accountId": "account-1", "ids": [id]}, "c0"]],
        })),
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["start"],
        "2026-03-29T02:30:00"
    );
}

/// A zoned series with a local UNTIL inside the autumn fold has one cutoff
/// everywhere: the served CalDAV `UNTIL` is the second 02:30 (01:30Z),
/// the instant the expander admits up to, so the first-side 02:45 slot
/// on 25 October (00:45Z) is an occurrence on Graph and in a REPORT over
/// the served body, and the next day's is on neither.
#[tokio::test]
async fn a_local_until_in_a_fold_is_one_cutoff_on_every_surface() {
    const FX: &str = "fixtures/calendar-frames.toml";
    let ics = caldav_get(FX, "/calendars/account-1/cal-oslo/ev-fold.ics").await;
    assert!(
        ics.contains("RRULE:FREQ=DAILY;UNTIL=20261025T013000Z\r\n"),
        "{ics}"
    );
    let (_, gr, _) = routers_for(FX);
    let (_, v) = http(
        &gr,
        "GET",
        "/v1.0/me/calendars/cal-oslo/calendarView?startDateTime=2026-10-23T00:00:00Z\
&endDateTime=2026-10-28T00:00:00Z",
        None,
    )
    .await;
    let starts: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["seriesMasterId"] == "ev-fold")
        .map(|e| e["start"]["dateTime"].as_str().unwrap())
        .collect();
    assert_eq!(starts, ["2026-10-24T00:45:00Z", "2026-10-25T00:45:00Z"]);
    let uri = "/calendars/account-1/cal-oslo/";
    let (_, s) = caldav_report(
        FX,
        uri,
        &time_range_query("20261025T005000Z", "20261025T005500Z", ""),
    )
    .await;
    assert!(s.contains("ev-fold"), "the first-side slot matches: {s}");
    let (_, s) = caldav_report(
        FX,
        uri,
        &time_range_query("20261026T000000Z", "20261027T000000Z", ""),
    )
    .await;
    assert!(!s.contains("ev-fold"), "nothing past the cutoff: {s}");
}

/// Google reads an all-day date in its calendar's zone, and lists that
/// zone; Graph reads it in the zone the event was written in, else the
/// calendar's. 10 May in Tokyo is 9 May 15:00Z to 10 May 15:00Z.
#[tokio::test]
async fn all_day_dates_sit_in_their_frame() {
    let (g, gr, _) = routers_for("fixtures/calendar-frames.toml");
    let (_, v) = http(&g, "GET", "/calendar/v3/users/me/calendarList", None).await;
    let tokyo = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "cal-tokyo")
        .unwrap();
    assert_eq!(tokyo["timeZone"], "Asia/Tokyo");
    // Ordered by where each starts: the 10 May dates at Tokyo midnight
    // (15:00Z, ties by id) before the 16:00Z breakfast. Expanded, the
    // weekly series is its 10 May instance; unexpanded, its master
    // starts a week earlier.
    for (single, want) in [
        (
            "true",
            vec!["ev-tokyo", "ev-tokyo-weekly_20260510", "ev-tokyo-timed"],
        ),
        (
            "false",
            vec!["ev-tokyo-weekly", "ev-tokyo", "ev-tokyo-timed"],
        ),
    ] {
        let (_, v) = http(
            &g,
            "GET",
            &format!(
                "/calendar/v3/calendars/cal-tokyo/events?orderBy=startTime&singleEvents={single}\
&timeMin=2026-05-09T00:00:00Z&timeMax=2026-05-11T00:00:00Z"
            ),
            None,
        )
        .await;
        assert_eq!(ids(&v, "items"), want, "{single}");
    }
    // Graph places the dates in Tokyo but serves the labels a client reads.
    let (_, v) = http(
        &gr,
        "GET",
        "/v1.0/me/calendars/cal-tokyo/calendarView?startDateTime=2026-05-09T00:00:00Z\
&endDateTime=2026-05-11T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(
        ids(&v, "value"),
        ["ev-tokyo", "ev-tokyo-weekly_20260510", "ev-tokyo-timed"]
    );
    assert_eq!(v["value"][0]["start"]["dateTime"], "2026-05-10T00:00:00Z");
    // 10 May in Tokyo is 9 May 15:00Z to 10 May 15:00Z.
    for (lo, hi, want) in [
        ("2026-05-09T15:00:00Z", "2026-05-09T16:00:00Z", true),
        ("2026-05-10T15:00:00Z", "2026-05-10T16:00:00Z", false),
    ] {
        let (_, v) = http(
            &g,
            "GET",
            &format!(
                "/calendar/v3/calendars/cal-tokyo/events?singleEvents=true\
&timeMin={lo}&timeMax={hi}"
            ),
            None,
        )
        .await;
        assert_eq!(
            ids(&v, "items").iter().any(|i| i == "ev-tokyo"),
            want,
            "google {lo}"
        );
        let (_, v) = http(
            &gr,
            "GET",
            &format!(
                "/v1.0/me/calendars/cal-tokyo/calendarView?startDateTime={lo}&endDateTime={hi}"
            ),
            None,
        )
        .await;
        assert_eq!(
            ids(&v, "value").iter().any(|i| i == "ev-tokyo"),
            want,
            "graph {lo}"
        );
    }
    // An end-only patch naming another frame than the event's inherited
    // Tokyo one is refused rather than moving both dates.
    let (status, _) = http(
        &gr,
        "PATCH",
        "/v1.0/me/events/ev-tokyo",
        Some(json!({"end": {"dateTime": "2026-05-12T00:00:00", "timeZone": "UTC"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A Graph all-day write naming UTC is framed in UTC, not Tokyo.
    let (status, created) = http(
        &gr,
        "POST",
        "/v1.0/me/calendars/cal-tokyo/events",
        Some(json!({
            "subject": "UTC day",
            "isAllDay": true,
            "start": {"dateTime": "2026-05-12T00:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-05-13T00:00:00", "timeZone": "UTC"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["start"]["dateTime"], "2026-05-12T00:00:00Z");
    let window = |lo: &str, hi: &str| {
        format!("/v1.0/me/calendars/cal-tokyo/calendarView?startDateTime={lo}&endDateTime={hi}")
    };
    let (_, v) = http(
        &gr,
        "GET",
        &window("2026-05-12T20:00:00Z", "2026-05-12T21:00:00Z"),
        None,
    )
    .await;
    assert_eq!(ids(&v, "value").len(), 1);
    let (_, v) = http(
        &gr,
        "GET",
        &window("2026-05-11T15:00:00Z", "2026-05-11T16:00:00Z"),
        None,
    )
    .await;
    assert!(ids(&v, "value").is_empty());
    // An all-day value off midnight, in two zones, or ending on or before
    // its start, is refused.
    for (s, e) in [
        (
            ("2026-05-12T09:00:00", "UTC"),
            ("2026-05-13T00:00:00", "UTC"),
        ),
        (
            ("2026-05-12T00:00:00", "UTC"),
            ("2026-05-13T00:00:00", "Asia/Tokyo"),
        ),
        (
            ("2026-05-12T00:00:00", "UTC"),
            ("2026-05-12T00:00:00", "UTC"),
        ),
    ] {
        let (status, _) = http(
            &gr,
            "POST",
            "/v1.0/me/calendars/cal-tokyo/events",
            Some(json!({
                "subject": "bad",
                "isAllDay": true,
                "start": {"dateTime": s.0, "timeZone": s.1},
                "end": {"dateTime": e.0, "timeZone": e.1},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{s:?} {e:?}");
    }
}
