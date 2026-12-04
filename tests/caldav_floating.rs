//! Floating times (a DTSTART / DTEND with no zone and no `Z`) across the
//! calendar listeners: a floating PUT is stored, never refused, including
//! a floating endpoint beside a zoned one (bifrost writes such a pair);
//! a floating series keys its slots by civil reading, so its recurrence
//! set (UNTIL, COUNT, EXDATE, overrides) is the same in every frame; a
//! CalDAV REPORT frames it in the request's `C:timezone`, else the
//! collection zone, matching the served bytes, which never depend on the
//! frame; MOVE reframes it in the destination; Graph and Google read it
//! in the calendar zone with instance ids that keep the civil key, and a
//! timing write there commits the zoned reading. See
//! `src/recurrence/expand.rs` and `src/recurrence/floating.rs`.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use saehrimnir::shared::{FixtureHandle, SharedHandles};
use saehrimnir::{caldav, fixture, gcal, graph, routes, smtp};

const CAL: &str = "/calendars/account-1/";

struct Apps {
    caldav: axum::Router,
    graph: axum::Router,
    gcal: axum::Router,
    jmap: axum::Router,
    handle: FixtureHandle,
}

fn apps() -> Apps {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    Apps {
        handle: std::sync::Arc::clone(&shared.fixture),
        caldav: caldav::router(caldav::AppState {
            shared: shared.clone(),
        }),
        graph: graph::router(graph::AppState {
            shared: shared.clone(),
        }),
        jmap: routes::router(routes::AppState {
            shared: shared.clone(),
            submission_log: smtp::SubmissionLog::default(),
            base_url: "http://localhost".into(),
        }),
        gcal: gcal::router(gcal::AppState::for_test(shared)),
    }
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8080");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// A VTIMEZONE whose TZID the bundled tzdb resolves (its observances are
/// only shape-checked).
fn vtimezone(tzid: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTIMEZONE\r\nTZID:{tzid}\r\n\
         BEGIN:STANDARD\r\nDTSTART:19700101T000000\r\nTZOFFSETFROM:+0100\r\n\
         TZOFFSETTO:+0100\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n"
    )
}

/// A fresh collection, zoned when `tzid` is given.
async fn mkcalendar(app: &Apps, id: &str, tzid: Option<&str>) {
    let tz = tzid.map_or(String::new(), |t| {
        format!(
            "<C:calendar-timezone>{}</C:calendar-timezone>",
            vtimezone(t)
        )
    });
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:set><D:prop>
<D:displayname>{id}</D:displayname>{tz}</D:prop></D:set></C:mkcalendar>"#
    );
    let (s, b) = send(
        &app.caldav,
        "MKCALENDAR",
        &format!("{CAL}{id}/"),
        &[],
        &body,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
}

fn ics(vevents: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{vevents}END:VCALENDAR\r\n")
}

async fn put(app: &Apps, cal: &str, uid: &str, body: &str) -> StatusCode {
    let uri = format!("{CAL}{cal}/{uid}.ics");
    let (s, b) = send(&app.caldav, "PUT", &uri, &[], body).await;
    assert!(s.is_success() || s.is_client_error(), "{s} {b}");
    s
}

async fn get(app: &Apps, cal: &str, uid: &str) -> String {
    let (s, b) = send(
        &app.caldav,
        "GET",
        &format!("{CAL}{cal}/{uid}.ics"),
        &[],
        "",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

/// A calendar-query time-range REPORT on `cal` in the frame `tzid`
/// (`None`: the collection zone): the multistatus body.
async fn report(app: &Apps, cal: &str, tzid: Option<&str>, lo: &str, hi: &str) -> String {
    let tz = tzid.map_or(String::new(), |t| {
        format!("<C:timezone>{}</C:timezone>", vtimezone(t))
    });
    let body = format!(
        r#"<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
<D:prop><D:getetag/><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR">
<C:comp-filter name="VEVENT"><C:time-range start="{lo}" end="{hi}"/></C:comp-filter>
</C:comp-filter></C:filter>{tz}</C:calendar-query>"#
    );
    let (s, b) = send(
        &app.caldav,
        "REPORT",
        &format!("{CAL}{cal}/"),
        &[("Depth", "1")],
        &body,
    )
    .await;
    assert_eq!(s, StatusCode::MULTI_STATUS, "{b}");
    b
}

async fn hits(app: &Apps, cal: &str, tzid: Option<&str>, lo: &str, hi: &str) -> bool {
    report(app, cal, tzid, lo, hi)
        .await
        .contains("<D:response>")
}

/// bifrost's `validate_end` accepts a floating DTSTART beside a TZID
/// DTEND with no ordering check, so the PUT is stored (it used to be
/// refused, read as 10:00Z ending 09:30Z). Each endpoint is framed by its
/// own kind: in Oslo the event is 09:00Z-09:30Z; in UTC its end precedes
/// its start, and it is the point 10:00Z, still matched (never dropped).
/// The served bytes and validator are the same in both frames.
#[tokio::test]
async fn mixed_floating_and_zoned_pair_is_stored_and_framed_per_report() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-mixed\r\nSUMMARY:Mixed\r\nDTSTART:20261026T100000\r\n\
         DTEND;TZID=Europe/Oslo:20261026T103000\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-mixed", &body).await,
        StatusCode::CREATED
    );
    let served = get(&app, "cal-f", "ev-mixed").await;
    assert!(served.contains("DTSTART:20261026T100000\r\n"), "{served}");
    assert!(
        served.contains("DTEND;TZID=Europe/Oslo:20261026T103000"),
        "{served}"
    );

    let oslo = Some("Europe/Oslo");
    let utc = Some("Etc/UTC");
    assert!(hits(&app, "cal-f", oslo, "20261026T091000Z", "20261026T092000Z").await);
    assert!(!hits(&app, "cal-f", utc, "20261026T091000Z", "20261026T092000Z").await);
    assert!(hits(&app, "cal-f", utc, "20261026T100000Z", "20261026T100100Z").await);
    assert!(!hits(&app, "cal-f", oslo, "20261026T100000Z", "20261026T100100Z").await);
    // No C:timezone: the (UTC) collection zone.
    assert!(hits(&app, "cal-f", None, "20261026T100000Z", "20261026T100100Z").await);

    let a = report(&app, "cal-f", oslo, "20261026T091000Z", "20261026T092000Z").await;
    let b = report(&app, "cal-f", utc, "20261026T100000Z", "20261026T100100Z").await;
    assert_eq!(a, b, "the row must not depend on the REPORT frame");
}

/// A floating weekly series keeps its local clock across the October
/// fall-back in whatever frame reads it, and its floating UNTIL bounds it
/// by civil reading: 25 October 02:30 (a fold reading in Oslo) is the last
/// occurrence. In Oslo it starts at the fold's first side, 00:30Z, and
/// lasts the master's framed hour; in UTC it is 02:30Z.
#[tokio::test]
async fn floating_series_until_holds_across_a_fold_in_every_frame() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-weekly\r\nSUMMARY:Weekly\r\nDTSTART:20261018T023000\r\n\
         DTEND:20261018T033000\r\nRRULE:FREQ=WEEKLY;UNTIL=20261025T023000\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-weekly", &body).await,
        StatusCode::CREATED
    );
    let oslo = Some("Europe/Oslo");
    let utc = Some("Etc/UTC");
    assert!(hits(&app, "cal-f", oslo, "20261025T004000Z", "20261025T005000Z").await);
    assert!(hits(&app, "cal-f", oslo, "20261025T012000Z", "20261025T012500Z").await);
    assert!(!hits(&app, "cal-f", oslo, "20261025T014000Z", "20261025T015000Z").await);
    assert!(!hits(&app, "cal-f", utc, "20261025T004000Z", "20261025T005000Z").await);
    assert!(hits(&app, "cal-f", utc, "20261025T024000Z", "20261025T025000Z").await);
    // Nothing after the UNTIL, in either frame.
    for frame in [oslo, utc] {
        assert!(!hits(&app, "cal-f", frame, "20261101T000000Z", "20261102T000000Z").await);
    }
}

/// A floating DURATION is nominal in the frame: 24 October 12:00 plus
/// P1D ends 25 October 12:00 Oslo time, 25 hours later across the
/// fall-back.
#[tokio::test]
async fn floating_nominal_duration_crosses_dst_in_the_frame() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-day\r\nSUMMARY:Day\r\nDTSTART:20261024T120000\r\n\
         DURATION:P1D\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-day", &body).await,
        StatusCode::CREATED
    );
    let oslo = Some("Europe/Oslo");
    assert!(hits(&app, "cal-f", oslo, "20261024T100500Z", "20261024T101000Z").await);
    assert!(hits(&app, "cal-f", oslo, "20261025T103000Z", "20261025T105900Z").await);
    assert!(!hits(&app, "cal-f", oslo, "20261025T110000Z", "20261025T120000Z").await);
}

/// A detached occurrence of a floating series is claimed by its civil
/// RECURRENCE-ID in every frame: its slot's window no longer matches and
/// its new one does, Oslo or UTC.
#[tokio::test]
async fn floating_override_moves_between_windows_in_every_frame() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-daily\r\nSUMMARY:Daily\r\nDTSTART:20260601T090000\r\n\
         DTEND:20260601T100000\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-daily\r\nSUMMARY:Daily\r\nRECURRENCE-ID:20260602T090000\r\n\
         DTSTART:20260602T150000\r\nDTEND:20260602T160000\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-daily", &body).await,
        StatusCode::CREATED
    );
    let served = get(&app, "cal-f", "ev-daily").await;
    assert!(
        served.contains("RECURRENCE-ID:20260602T090000\r\n"),
        "{served}"
    );
    for (frame, offset) in [(Some("Europe/Oslo"), 2), (Some("Etc/UTC"), 0)] {
        let at = |h: i32| format!("20260602T{:02}1000Z", h - offset);
        let until = |h: i32| format!("20260602T{:02}2000Z", h - offset);
        assert!(
            !hits(&app, "cal-f", frame, &at(9), &until(9)).await,
            "{frame:?}"
        );
        assert!(
            hits(&app, "cal-f", frame, &at(15), &until(15)).await,
            "{frame:?}"
        );
        // The untouched neighbours still match at 09:00 local.
        let first = format!("20260601T{:02}1000Z", 9 - offset);
        let first_end = format!("20260601T{:02}2000Z", 9 - offset);
        assert!(
            hits(&app, "cal-f", frame, &first, &first_end).await,
            "{frame:?}"
        );
    }
}

/// Oslo's spring-forward: 02:30 and 03:30 are distinct civil slots of a
/// floating series though both read 01:30Z there. An EXDATE on one and an
/// edit on the other each hit their own slot in every frame, and COUNT
/// counts civil slots, so the fourth slot is 30 March 03:30.
#[tokio::test]
async fn floating_gap_slots_stay_distinct_civil_keys() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-gap\r\nSUMMARY:Gap\r\nDTSTART:20260329T023000\r\n\
         DURATION:PT20M\r\nRRULE:FREQ=DAILY;BYHOUR=2,3;BYMINUTE=30;COUNT=4\r\n\
         EXDATE:20260329T023000\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-gap\r\nSUMMARY:Gap\r\nRECURRENCE-ID:20260329T033000\r\n\
         DTSTART:20260329T053000\r\nDURATION:PT20M\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-gap", &body).await,
        StatusCode::CREATED
    );
    let served = get(&app, "cal-f", "ev-gap").await;
    assert!(served.contains("EXDATE:20260329T023000\r\n"), "{served}");
    assert!(
        served.contains("RECURRENCE-ID:20260329T033000\r\n"),
        "{served}"
    );
    let oslo = Some("Europe/Oslo");
    let utc = Some("Etc/UTC");
    // Both 29 March slots are gone from 01:30Z in Oslo, the edit is at
    // 05:30 CEST.
    assert!(!hits(&app, "cal-f", oslo, "20260329T013000Z", "20260329T020000Z").await);
    assert!(hits(&app, "cal-f", oslo, "20260329T034000Z", "20260329T034500Z").await);
    assert!(!hits(&app, "cal-f", utc, "20260329T023000Z", "20260329T040000Z").await);
    assert!(hits(&app, "cal-f", utc, "20260329T054000Z", "20260329T054500Z").await);
    // The fourth slot, 30 March 03:30, is 01:30Z in Oslo, and nothing
    // follows it.
    assert!(hits(&app, "cal-f", oslo, "20260330T013500Z", "20260330T014000Z").await);
    assert!(!hits(&app, "cal-f", oslo, "20260331T000000Z", "20260401T000000Z").await);
    // A UTC or TZID key names an instant no floating slot has.
    let zoned = body.replace("EXDATE:20260329T023000", "EXDATE:20260329T023000Z");
    assert_eq!(
        put(&app, "cal-f", "ev-gap", &zoned).await,
        StatusCode::BAD_REQUEST
    );
}

/// A raw fixture body is timed by its own floating VEVENT in the frame,
/// not by the structured fields (placed in another window here, so a
/// failed parse falling back to them cannot pass).
#[tokio::test]
async fn raw_floating_body_is_timed_by_itself() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let decoy = ics(
        "BEGIN:VEVENT\r\nUID:ev-raw\r\nSUMMARY:Raw\r\nDTSTART:20260901T090000Z\r\n\
         DTEND:20260901T100000Z\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-raw", &decoy).await,
        StatusCode::CREATED
    );
    {
        let mut fix = app.handle.write().unwrap();
        let ev = fix.events.iter_mut().find(|e| e.id == "ev-raw").unwrap();
        ev.raw_ical = Some(ics(
            "BEGIN:VEVENT\r\nUID:ev-raw\r\nSUMMARY:Raw\r\nDTSTART:20260601T090000\r\n\
             DTEND:20260601T100000\r\nEND:VEVENT\r\n",
        ));
    }
    let oslo = Some("Europe/Oslo");
    assert!(hits(&app, "cal-f", oslo, "20260601T071000Z", "20260601T072000Z").await);
    assert!(!hits(&app, "cal-f", oslo, "20260601T091000Z", "20260601T092000Z").await);
    assert!(!hits(&app, "cal-f", oslo, "20260901T091000Z", "20260901T092000Z").await);
}

/// MOVE carries the floating bytes unchanged; the destination's zone then
/// frames them (10:00 floating is 08:00Z in an Oslo collection).
#[tokio::test]
async fn move_reframes_a_floating_event_in_the_destination() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-move\r\nSUMMARY:Move\r\nDTSTART:20260601T100000\r\n\
         DTEND:20260601T110000\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-move", &body).await,
        StatusCode::CREATED
    );
    let before = get(&app, "cal-f", "ev-move").await;
    assert!(!hits(&app, "cal-f", None, "20260601T081000Z", "20260601T082000Z").await);
    let (s, b) = send(
        &app.caldav,
        "MOVE",
        &format!("{CAL}cal-f/ev-move.ics"),
        &[("Destination", &format!("{CAL}cal-oslo/ev-move.ics"))],
        "",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(get(&app, "cal-oslo", "ev-move").await, before);
    assert!(
        hits(
            &app,
            "cal-oslo",
            None,
            "20260601T081000Z",
            "20260601T082000Z"
        )
        .await
    );
}

async fn json(app: &axum::Router, method: &str, uri: &str, body: &str) -> (StatusCode, Value) {
    let (s, b) = send(
        app,
        method,
        uri,
        &[("content-type", "application/json")],
        body,
    )
    .await;
    (s, serde_json::from_str(&b).unwrap_or(Value::Null))
}

/// A Graph write can store the SECOND 02:30 of the Oslo autumn fold
/// (01:30Z) in the named zone. CalDAV cannot spell that side: GET serves
/// the TZID wall clock, which reads as the first side (00:30Z), and a
/// range REPORT matches where those served bytes put it, never the stored
/// instant. The accepted wire limitation of the CalDAV "DST folds" doc.
#[tokio::test]
async fn a_second_side_fold_instant_matches_where_caldav_serves_it() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let (s, v) = json(
        &app.graph,
        "POST",
        "/v1.0/me/calendars/cal-oslo/events",
        r#"{"subject": "Late",
            "start": {"dateTime": "2026-10-25T02:30:00+01:00", "timeZone": "Europe/Oslo"},
            "end": {"dateTime": "2026-10-25T02:50:00+01:00", "timeZone": "Europe/Oslo"}}"#,
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    let id = v["id"].as_str().unwrap().to_string();
    let served = get(&app, "cal-oslo", &id).await;
    assert!(
        served.contains("DTSTART;TZID=Europe/Oslo:20261025T023000\r\n"),
        "{served}"
    );
    assert!(
        hits(
            &app,
            "cal-oslo",
            None,
            "20261025T003500Z",
            "20261025T004000Z"
        )
        .await
    );
    assert!(
        !hits(
            &app,
            "cal-oslo",
            None,
            "20261025T013500Z",
            "20261025T014000Z"
        )
        .await
    );
}

/// Graph and Google read a floating series in the calendar zone, with
/// instance ids that keep the civil key. Deleting one by that id keeps
/// the series floating (a bare EXDATE); a Graph start write commits the
/// zoned reading, the exclusion re-keyed into it.
#[tokio::test]
async fn graph_and_google_frame_a_floating_series_in_the_calendar_zone() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-float\r\nSUMMARY:Float\r\nDTSTART:20260601T090000\r\n\
         DTEND:20260601T100000\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-oslo", "ev-float", &body).await,
        StatusCode::CREATED
    );

    let (s, v) = json(
        &app.graph,
        "GET",
        "/v1.0/me/calendars/cal-oslo/calendarView?startDateTime=2026-06-01T00:00:00Z&endDateTime=2026-06-04T00:00:00Z",
        "",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rows = v["value"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{v}");
    assert_eq!(rows[0]["id"], "ev-float_20260601T090000");
    assert_eq!(rows[0]["start"]["dateTime"], "2026-06-01T07:00:00Z");
    assert_eq!(rows[0]["originalStartTimeZone"], "Europe/Oslo");

    let (s, v) = json(
        &app.gcal,
        "GET",
        "/calendar/v3/calendars/cal-oslo/events?singleEvents=true",
        "",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ids: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(ids.contains(&"ev-float_20260602T090000"), "{v}");

    let (s, _) = send(
        &app.graph,
        "DELETE",
        "/v1.0/me/events/ev-float_20260602T090000",
        &[],
        "",
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let served = get(&app, "cal-oslo", "ev-float").await;
    assert!(served.contains("DTSTART:20260601T090000\r\n"), "{served}");
    assert!(served.contains("EXDATE:20260602T090000\r\n"), "{served}");

    // A metadata write keeps the floating kind.
    let (s, v) = json(
        &app.graph,
        "PATCH",
        "/v1.0/me/events/ev-float",
        r#"{"subject":"Renamed"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        get(&app, "cal-oslo", "ev-float")
            .await
            .contains("DTSTART:20260601T090000\r\n")
    );

    // A start write commits the Oslo reading; the exclusion follows.
    let (s, v) = json(
        &app.graph,
        "PATCH",
        "/v1.0/me/events/ev-float",
        r#"{"start":{"dateTime":"2026-06-01T09:00:00","timeZone":"Europe/Oslo"}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let served = get(&app, "cal-oslo", "ev-float").await;
    assert!(
        served.contains("DTSTART;TZID=Europe/Oslo:20260601T090000"),
        "{served}"
    );
    assert!(
        served.contains("EXDATE;TZID=Europe/Oslo:20260602T090000"),
        "{served}"
    );
}

/// An occurrence edit of a MIXED series (a floating start, an Oslo end)
/// would leave an exception inheriting a frame-dependent end, so even a
/// title-only Graph edit first commits the series in the calendar zone;
/// the served body then reparses and the edit sits on the zoned slot.
#[tokio::test]
async fn graph_occurrence_edit_of_a_mixed_series_commits_the_zone_first() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-mix\r\nSUMMARY:Mix\r\nDTSTART:20260601T090000\r\n\
         DTEND;TZID=Europe/Oslo:20260601T093000\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-oslo", "ev-mix", &body).await,
        StatusCode::CREATED
    );
    let (s, v) = json(
        &app.graph,
        "PATCH",
        "/v1.0/me/events/ev-mix_20260602T090000",
        r#"{"subject":"Second"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["id"], "ev-mix_20260602T070000Z");
    let served = get(&app, "cal-oslo", "ev-mix").await;
    assert!(
        served.contains("DTSTART;TZID=Europe/Oslo:20260601T090000"),
        "{served}"
    );
    assert!(
        served.contains("RECURRENCE-ID;TZID=Europe/Oslo:20260602T090000"),
        "{served}"
    );
    assert!(served.contains("SUMMARY:Second"), "{served}");
    // The exception keeps the half hour the series lasts in Oslo.
    assert!(
        hits(
            &app,
            "cal-oslo",
            None,
            "20260602T072000Z",
            "20260602T072500Z"
        )
        .await
    );
    assert!(
        !hits(
            &app,
            "cal-oslo",
            None,
            "20260602T073000Z",
            "20260602T080000Z"
        )
        .await
    );
}

/// A floating detached start under a zoned master counts its DURATION
/// from its own clock in the frame: 24 October 12:00 plus P1D is
/// 25 October 12:00 Oslo time, on the CalDAV REPORT and on Graph alike.
#[tokio::test]
async fn floating_detached_duration_under_a_zoned_master_agrees_everywhere() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics("BEGIN:VEVENT\r\nUID:ev-zm\r\nSUMMARY:Zoned\r\n\
         DTSTART;TZID=Europe/Oslo:20261023T090000\r\nDTEND;TZID=Europe/Oslo:20261023T100000\r\n\
         RRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-zm\r\nSUMMARY:Zoned\r\n\
         RECURRENCE-ID;TZID=Europe/Oslo:20261024T090000\r\nDTSTART:20261024T120000\r\n\
         DURATION:P1D\r\nEND:VEVENT\r\n");
    assert_eq!(
        put(&app, "cal-oslo", "ev-zm", &body).await,
        StatusCode::CREATED
    );
    assert!(
        hits(
            &app,
            "cal-oslo",
            None,
            "20261025T103000Z",
            "20261025T105900Z"
        )
        .await
    );
    assert!(
        !hits(
            &app,
            "cal-oslo",
            None,
            "20261025T110000Z",
            "20261025T113000Z"
        )
        .await
    );
    let (s, v) = json(
        &app.graph,
        "GET",
        "/v1.0/me/calendars/cal-oslo/calendarView?startDateTime=2026-10-24T00:00:00Z&endDateTime=2026-10-24T23:00:00Z",
        "",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let edited = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "exception")
        .unwrap();
    assert_eq!(edited["start"]["dateTime"], "2026-10-24T10:00:00Z", "{v}");
    assert_eq!(edited["end"]["dateTime"], "2026-10-25T11:00:00Z", "{v}");
}

/// Oslo's spring-forward resolves floating 02:30 and 03:30 to one zoned
/// slot. With an edit on 02:30, a time edit of the 03:30 instance would
/// land on that other edit once committed, so it is refused.
#[tokio::test]
async fn instance_time_edit_never_lands_on_another_slots_edit() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-pair\r\nSUMMARY:Pair\r\nDTSTART:20260329T023000\r\n\
         DURATION:PT10M\r\nRRULE:FREQ=DAILY;BYHOUR=2,3;BYMINUTE=30;COUNT=2\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-pair\r\nSUMMARY:First\r\nRECURRENCE-ID:20260329T023000\r\n\
         DTSTART:20260329T023000\r\nDURATION:PT10M\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-oslo", "ev-pair", &body).await,
        StatusCode::CREATED
    );
    let before = get(&app, "cal-oslo", "ev-pair").await;
    let (s, v) = json(
        &app.graph,
        "PATCH",
        "/v1.0/me/events/ev-pair_20260329T033000",
        r#"{"start":{"dateTime":"2026-03-29T06:00:00","timeZone":"Europe/Oslo"}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("shares its slot"), "{v}");
    let (s, b) = send(
        &app.gcal,
        "PATCH",
        "/calendar/v3/calendars/cal-oslo/events/ev-pair_20260329T033000",
        &[("content-type", "application/json")],
        r#"{"start":{"dateTime":"2026-03-29T06:00:00+02:00"}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("shares its slot"), "{b}");
    assert_eq!(get(&app, "cal-oslo", "ev-pair").await, before);
}

/// An exception whose floating start and Oslo end invert in a UTC
/// collection reads as a point; committing the series (a title edit of
/// another instance, which a mixed record requires) commits that point
/// rather than refusing an inversion the client never wrote.
#[tokio::test]
async fn committing_keeps_a_clamped_exception_readable() {
    let app = apps();
    mkcalendar(&app, "cal-f", None).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-clamp\r\nSUMMARY:Clamp\r\nDTSTART:20261025T100000\r\n\
         DTEND:20261025T110000\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-clamp\r\nSUMMARY:Clamp\r\nRECURRENCE-ID:20261025T100000\r\n\
         DTSTART:20261025T100000\r\nDTEND;TZID=Europe/Oslo:20261025T103000\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-f", "ev-clamp", &body).await,
        StatusCode::CREATED
    );
    let (s, v) = json(
        &app.graph,
        "PATCH",
        "/v1.0/me/events/ev-clamp_20261026T100000",
        r#"{"subject":"Next"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(hits(&app, "cal-f", None, "20261025T100000Z", "20261025T100100Z").await);
}

/// Committing a floating series in its calendar zone never drops an
/// edit silently: on Oslo's spring-forward a 02:30 floating start reads
/// as 03:30, so the 03:00 slot the floating series has does not exist
/// zoned, and a timing write that would lose its edit is refused whole.
#[tokio::test]
async fn concretizing_refuses_to_lose_an_edited_occurrence() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-seed\r\nSUMMARY:Seed\r\nDTSTART:20260329T023000\r\n\
         DURATION:PT10M\r\nRRULE:FREQ=DAILY;BYHOUR=2,3;BYMINUTE=0,30;COUNT=4\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-seed\r\nSUMMARY:Kept\r\nRECURRENCE-ID:20260329T030000\r\n\
         DTSTART:20260329T030000\r\nDURATION:PT10M\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-oslo", "ev-seed", &body).await,
        StatusCode::CREATED
    );
    let before = get(&app, "cal-oslo", "ev-seed").await;
    let (s, v) = json(
        &app.graph,
        "PATCH",
        "/v1.0/me/events/ev-seed",
        r#"{"start":{"dateTime":"2026-03-29T02:30:00","timeZone":"Europe/Oslo"}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(get(&app, "cal-oslo", "ev-seed").await, before);
}

/// The old rule loses its 03:00 slot when the gap start becomes 03:30.
/// The replacement rule generates that same 03:00 slot, so its edit
/// can survive the conversion.
#[tokio::test]
async fn google_replaces_floating_rule_and_keeps_edited_slot() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-replace\r\nSUMMARY:Series\r\nDTSTART:20260329T023000\r\n\
         DURATION:PT10M\r\nRRULE:FREQ=DAILY;BYHOUR=2,3;BYMINUTE=0,30;COUNT=3\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-replace\r\nSUMMARY:Edited\r\nRECURRENCE-ID:20260329T030000\r\n\
         DTSTART:20260329T040000\r\nDURATION:PT10M\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-oslo", "ev-replace", &body).await,
        StatusCode::CREATED
    );
    let (s, b) = send(
        &app.gcal,
        "PATCH",
        "/calendar/v3/calendars/cal-oslo/events/ev-replace",
        &[("content-type", "application/json")],
        r#"{"start":{"dateTime":"2026-03-28T03:00:00+01:00","timeZone":"Europe/Oslo"},
            "end":{"dateTime":"2026-03-28T03:10:00+01:00","timeZone":"Europe/Oslo"},
            "recurrence":["RRULE:FREQ=DAILY;COUNT=2"]}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let (s, v) = json(
        &app.gcal,
        "GET",
        "/calendar/v3/calendars/cal-oslo/events?singleEvents=true&showDeleted=true&orderBy=startTime&timeMin=2026-03-29T00:00:00Z&timeMax=2026-03-30T00:00:00Z",
        "",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rows = v["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(rows[0]["id"], "ev-replace_20260329T010000Z", "{v}");
    assert_eq!(rows[0]["summary"], "Edited", "{v}");
    assert_eq!(rows[0]["start"]["dateTime"], "2026-03-29T02:00:00Z", "{v}");
}

/// Both civil keys read as 01:30Z. The mixed master forces a JMAP read
/// to project them onto one key, taking the live slot's moved start.
#[tokio::test]
async fn jmap_projects_live_slot_when_its_colliding_neighbor_is_excluded() {
    let app = apps();
    mkcalendar(&app, "cal-oslo", Some("Europe/Oslo")).await;
    let body = ics(
        "BEGIN:VEVENT\r\nUID:ev-collision\r\nDTSTART:20260329T023000\r\n\
         DTEND;TZID=Europe/Oslo:20260329T034000\r\n\
         RRULE:FREQ=DAILY;BYHOUR=2,3;BYMINUTE=30;COUNT=2\r\nEXDATE:20260329T023000\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-collision\r\nRECURRENCE-ID:20260329T033000\r\n\
         DTSTART:20260329T040000\r\nDTEND:20260329T043000\r\nEND:VEVENT\r\n",
    );
    assert_eq!(
        put(&app, "cal-oslo", "ev-collision", &body).await,
        StatusCode::CREATED
    );
    let before = get(&app, "cal-oslo", "ev-collision").await;
    let (s, v) = json(
        &app.jmap,
        "POST",
        "/jmap/api",
        r#"{"using":["urn:ietf:params:jmap:core","urn:ietf:params:jmap:calendars"],
            "methodCalls":[
                ["CalendarEvent/get",{"accountId":"account-1","ids":["ev-collision"]},"read"],
                ["CalendarEvent/set",{"accountId":"account-1","update":{"ev-collision":{"title":"Rename"}}},"write"]
            ]}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let event = &v["methodResponses"][0][1]["list"][0];
    assert_eq!(event["timeZone"], "Europe/Oslo", "{v}");
    assert_eq!(event["start"], "2026-03-29T02:30:00", "{v}");
    assert_eq!(
        event["recurrenceOverrides"],
        serde_json::json!({"2026-03-29T02:30:00": {"start": "2026-03-29T04:00:00"}}),
        "{v}"
    );
    let rejected = &v["methodResponses"][1][1]["notUpdated"]["ev-collision"];
    assert_eq!(rejected["type"], "invalidProperties", "{v}");
    assert!(
        rejected["description"]
            .as_str()
            .unwrap()
            .contains("land on one slot"),
        "{v}"
    );
    assert_eq!(get(&app, "cal-oslo", "ev-collision").await, before);
}
