#![allow(clippy::unwrap_used)]

//! RDATE inclusions on every calendar listener, against
//! `fixtures/calendar-rdates.toml`. A series is DTSTART, the rule's slots
//! and its explicit inclusions (COUNT and UNTIL bound the rule alone, an
//! EXDATE removes an inclusion too); every surface serves the same set:
//! Google `RDATE:` lines and instances, Graph occurrences under ordinary
//! instance ids with no pattern when one would not describe the schedule,
//! JMAP `{}` `recurrenceOverrides` entries (written back as such), CalDAV
//! `RDATE` lines that a PUT stores and a REPORT matches. Also the CalDAV
//! PUT line grammar: a malformed line is refused, never skipped.

use std::path::Path;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::{FixtureHandle, SharedHandles};
use saehrimnir::{caldav, fixture, gcal, graph, routes, smtp};

const FIXTURE: &str = "fixtures/calendar-rdates.toml";

struct Routers {
    gcal: axum::Router,
    graph: axum::Router,
    jmap: axum::Router,
    caldav: axum::Router,
    handle: FixtureHandle,
}

fn routers() -> Routers {
    let fix = fixture::load(Path::new(FIXTURE)).unwrap();
    let handles = SharedHandles::for_test(fix);
    Routers {
        handle: std::sync::Arc::clone(&handles.fixture),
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
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = r.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn jmap(r: &Routers, method: &str, args: Value) -> Value {
    let (_, v) = http(
        &r.jmap,
        "POST",
        "/jmap/api",
        Some(json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [[method, args, "c"]],
        })),
    )
    .await;
    v["methodResponses"][0][1].clone()
}

async fn jmap_event(r: &Routers, id: &str) -> Value {
    jmap(
        r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": [id]}),
    )
    .await["list"][0]
        .clone()
}

fn ids_with(v: &Value, prefix: &str) -> Vec<String> {
    v["value"]
        .as_array()
        .or_else(|| v["items"].as_array())
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .filter(|id| id.starts_with(prefix))
        .collect()
}

fn report_body(lo: &str, hi: &str) -> String {
    format!(
        r#"<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
<D:prop><D:getetag/></D:prop><C:filter><C:comp-filter name="VCALENDAR">
<C:comp-filter name="VEVENT"><C:time-range start="{lo}" end="{hi}"/></C:comp-filter>
</C:comp-filter></C:filter></C:calendar-query>"#
    )
}

/// The event ids a time-range REPORT on cal-1 returns.
async fn report(r: &Routers, lo: &str, hi: &str) -> String {
    let (s, b) = dav(
        &r.caldav,
        "REPORT",
        "/calendars/account-1/cal-1/",
        &report_body(lo, hi),
    )
    .await;
    assert_eq!(s, StatusCode::MULTI_STATUS, "{b}");
    b
}

fn ics(vevent: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n{vevent}END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// Google lists an inclusion as an instance (past COUNT too), serves the
/// master's inclusions as bare `RDATE:` lines, and leaves an excluded
/// inclusion out.
#[tokio::test]
async fn google_serves_inclusions_as_instances_and_lines() {
    let r = routers();
    let (s, v) = http(
        &r.gcal,
        "GET",
        "/calendar/v3/calendars/cal-1/events?singleEvents=true&orderBy=startTime&timeMin=2026-03-01T00:00:00Z&timeMax=2026-03-31T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        ids_with(&v, "ev-extra"),
        [
            "ev-extra_20260302T080000Z",
            "ev-extra_20260304T080000Z",
            "ev-extra_20260309T080000Z",
            "ev-extra_20260323T080000Z",
        ]
    );
    let (_, master) = http(
        &r.gcal,
        "GET",
        "/calendar/v3/calendars/cal-1/events/ev-extra",
        None,
    )
    .await;
    assert_eq!(
        master["recurrence"],
        json!([
            "RRULE:FREQ=WEEKLY;COUNT=2",
            "RDATE:20260304T080000Z",
            "RDATE:20260309T080000Z",
            "RDATE:20260323T080000Z",
            "RDATE:20260325T080000Z",
            "EXDATE:20260325T080000Z",
        ]),
        "{master}"
    );
    // An inclusion's instance id addresses it: a delete excludes it.
    let (s, _) = http(
        &r.gcal,
        "DELETE",
        "/calendar/v3/calendars/cal-1/events/ev-extra_20260304T080000Z",
        None,
    )
    .await;
    assert!(s.is_success(), "{s}");
    let ex = &r.handle.read().unwrap().events;
    let ev = ex.iter().find(|e| e.id == "ev-extra").unwrap();
    assert_eq!(ev.recurrence_rdates.len(), 4, "the inclusion is kept");
    assert_eq!(ev.recurrence_exdates.len(), 2);
}

/// A Google write stores RDATE lines; replacing `recurrence` replaces
/// them, and a series of RDATEs alone recurs.
#[tokio::test]
async fn google_writes_rdate_lines() {
    let r = routers();
    let (s, v) = http(
        &r.gcal,
        "POST",
        "/calendar/v3/calendars/cal-1/events",
        Some(json!({
            "summary": "w",
            "start": {"dateTime": "2026-06-01T09:00:00Z"},
            "end": {"dateTime": "2026-06-01T10:00:00Z"},
            "recurrence": ["RDATE:20260603T090000Z", "RDATE:20260605T090000Z"],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(
        v["recurrence"],
        json!(["RDATE:20260603T090000Z", "RDATE:20260605T090000Z"])
    );
    let (_, list) = http(
        &r.gcal,
        "GET",
        "/calendar/v3/calendars/cal-1/events?singleEvents=true&timeMin=2026-06-01T00:00:00Z&timeMax=2026-06-30T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(ids_with(&list, &id).len(), 3, "{list}");
    let (s, v) = http(
        &r.gcal,
        "PATCH",
        &format!("/calendar/v3/calendars/cal-1/events/{id}"),
        Some(json!({"recurrence": null})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.get("recurrence").is_none(), "{v}");
}

/// Graph serves every occurrence under ordinary instance ids, and the
/// master's pattern only when the inclusions add nothing to it.
#[tokio::test]
async fn graph_serves_occurrences_and_omits_an_incomplete_pattern() {
    let r = routers();
    let (s, v) = http(
        &r.graph,
        "GET",
        "/v1.0/me/calendars/cal-1/calendarView?startDateTime=2026-03-01T00:00:00Z&endDateTime=2026-04-30T00:00:00Z&$top=100",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        ids_with(&v, "ev-extra"),
        [
            "ev-extra_20260302T080000Z",
            "ev-extra_20260304T080000Z",
            "ev-extra_20260309T080000Z",
            "ev-extra_20260323T080000Z",
        ]
    );
    assert_eq!(
        ids_with(&v, "ev-only"),
        [
            "ev-only_20260401T100000Z",
            "ev-only_20260403T100000Z",
            "ev-only_20260408T100000Z",
        ]
    );
    let (_, extra) = http(&r.graph, "GET", "/v1.0/me/events/ev-extra", None).await;
    assert_eq!(extra["type"], "seriesMaster");
    assert!(extra.get("recurrence").is_none(), "{extra}");
    let (_, only) = http(&r.graph, "GET", "/v1.0/me/events/ev-only", None).await;
    assert_eq!(only["type"], "seriesMaster");
    assert!(only.get("recurrence").is_none(), "{only}");
    let (_, redundant) = http(&r.graph, "GET", "/v1.0/me/events/ev-redundant", None).await;
    assert_eq!(
        redundant["recurrence"]["pattern"]["type"], "weekly",
        "{redundant}"
    );
    // A scalar write keeps the inclusions; a recurrence write replaces the
    // whole schedule.
    let (s, _) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-only",
        Some(json!({"subject": "Renamed"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        r.handle
            .read()
            .unwrap()
            .events
            .iter()
            .find(|e| e.id == "ev-only")
            .unwrap()
            .recurrence_rdates
            .len(),
        2
    );
    let (s, v) = http(
        &r.graph,
        "PATCH",
        "/v1.0/me/events/ev-extra",
        Some(json!({"recurrence": {
            "pattern": {"type": "weekly", "interval": 1, "daysOfWeek": ["monday"], "firstDayOfWeek": "monday"},
            "range": {"type": "numbered", "startDate": "2026-03-02", "numberOfOccurrences": 3, "recurrenceTimeZone": "Europe/Oslo"},
        }})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["recurrence"]["range"]["numberOfOccurrences"], 3, "{v}");
    let fix = r.handle.read().unwrap();
    let ev = fix.events.iter().find(|e| e.id == "ev-extra").unwrap();
    assert!(ev.recurrence_rdates.is_empty());
    assert!(ev.recurrence_exdates.is_empty());
}

/// JMAP serves an inclusion as a `{}` override (an excluded one as
/// excluded), and a whole-map write of what it served reads back the
/// same, the excluded inclusion included.
#[tokio::test]
async fn jmap_round_trips_inclusions() {
    let r = routers();
    let ev = jmap_event(&r, "ev-extra").await;
    let served = json!({
        "2026-03-04T09:00:00": {},
        "2026-03-09T09:00:00": {},
        "2026-03-23T09:00:00": {},
        "2026-03-25T09:00:00": {"excluded": true},
    });
    assert_eq!(ev["recurrenceOverrides"], served, "{ev}");
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {"ev-extra": {"recurrenceOverrides": served.clone()}}}),
    )
    .await;
    assert!(set["updated"].get("ev-extra").is_some(), "{set}");
    assert_eq!(
        jmap_event(&r, "ev-extra").await["recurrenceOverrides"],
        served
    );
    // A per-key write adds and removes one inclusion; an excluded key on
    // a date the series does not hold is refused.
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {"ev-extra": {
            "recurrenceOverrides/2026-03-05T09:00:00": {},
            "recurrenceOverrides/2026-03-23T09:00:00": null,
        }}}),
    )
    .await;
    assert!(set["updated"].get("ev-extra").is_some(), "{set}");
    let ev = jmap_event(&r, "ev-extra").await;
    assert_eq!(ev["recurrenceOverrides"]["2026-03-05T09:00:00"], json!({}));
    assert!(
        ev["recurrenceOverrides"]
            .get("2026-03-23T09:00:00")
            .is_none()
    );
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {"ev-extra": {
            "recurrenceOverrides/2026-03-06T09:00:00": {"excluded": true},
        }}}),
    )
    .await;
    assert!(set["notUpdated"].get("ev-extra").is_some(), "{set}");
    // A gap reading cannot be minted.
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {"ev-extra": {
            "recurrenceOverrides/2026-03-29T02:30:00": {},
        }}}),
    )
    .await;
    assert!(set["notUpdated"].get("ev-extra").is_some(), "{set}");
    // The JMAP inclusion is on the other surfaces.
    let (_, list) = http(
        &r.gcal,
        "GET",
        "/calendar/v3/calendars/cal-1/events?singleEvents=true&timeMin=2026-03-05T00:00:00Z&timeMax=2026-03-06T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(ids_with(&list, "ev-extra"), ["ev-extra_20260305T080000Z"]);
}

/// JMAP creates a series of inclusions alone, and removing the last one
/// leaves a single event.
#[tokio::test]
async fn jmap_creates_an_rdate_only_series() {
    let r = routers();
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "create": {"n": {
            "calendarIds": {"cal-1": true},
            "title": "Extra",
            "start": "2026-07-01T10:00:00",
            "timeZone": "Europe/Oslo",
            "duration": "PT1H",
            "recurrenceOverrides": {"2026-07-03T10:00:00": {}},
        }}}),
    )
    .await;
    let id = set["created"]["n"]["id"].as_str().unwrap().to_string();
    let ev = jmap_event(&r, &id).await;
    assert_eq!(
        ev["recurrenceOverrides"],
        json!({"2026-07-03T10:00:00": {}}),
        "{ev}"
    );
    let (_, g) = http(&r.graph, "GET", &format!("/v1.0/me/events/{id}"), None).await;
    assert_eq!(g["type"], "seriesMaster");
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {id.clone(): {
            "recurrenceOverrides/2026-07-03T10:00:00": null,
        }}}),
    )
    .await;
    assert!(set["updated"].get(&id).is_some(), "{set}");
    let (_, g) = http(&r.graph, "GET", &format!("/v1.0/me/events/{id}"), None).await;
    assert_eq!(g["type"], "singleInstance");
}

/// CalDAV serves RDATE lines, stores bifrost's bare RDATE values, matches
/// a REPORT by an inclusion, and refuses the shapes it cannot store.
#[tokio::test]
async fn caldav_stores_serves_and_matches_rdate() {
    let r = routers();
    let (s, body) = dav(
        &r.caldav,
        "GET",
        "/calendars/account-1/cal-1/ev-extra.ics",
        "",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        body.contains("RRULE:FREQ=WEEKLY;COUNT=2\r\nRDATE;TZID=Europe/Oslo:20260304T090000\r\n"),
        "{body}"
    );
    assert!(body.contains("EXDATE;TZID=Europe/Oslo:20260325T090000\r\n"));
    // A REPORT window holding only the past-COUNT inclusion matches.
    assert!(
        report(&r, "20260323T000000Z", "20260324T000000Z")
            .await
            .contains("ev-extra")
    );
    assert!(
        !report(&r, "20260325T000000Z", "20260326T000000Z")
            .await
            .contains("ev-extra")
    );

    let put = |uid: &str, lines: &str| {
        ics(&format!(
            "UID:{uid}\r\nSUMMARY:p\r\nDTSTART:20260602T120000Z\r\nDTEND:20260602T130000Z\r\n{lines}"
        ))
    };
    // bifrost's shape: a bare UTC RDATE beside the rule.
    let body = put(
        "p1",
        "RRULE:FREQ=WEEKLY;COUNT=3\r\nRDATE:20260609T150000Z\r\nEXDATE:20260616T120000Z\r\n",
    );
    let (s, b) = dav(&r.caldav, "PUT", "/calendars/account-1/cal-1/p1.ics", &body).await;
    assert!(s.is_success(), "{s} {b}");
    let (_, served) = dav(&r.caldav, "GET", "/calendars/account-1/cal-1/p1.ics", "").await;
    assert!(served.contains("RDATE:20260609T150000Z\r\n"), "{served}");
    assert!(
        report(&r, "20260609T143000Z", "20260609T160000Z")
            .await
            .contains("p1")
    );
    for (uid, lines) in [
        ("b1", "RDATE;VALUE=PERIOD:20260609T150000Z/PT1H\r\n"),
        ("b2", "RDATE:20260601T120000Z\r\n"),
        ("b3", "RDATE;TZID=Europe/Oslo;TZID=UTC:20260609T150000\r\n"),
        ("b4", "RDATE;VALUE=DATE:20260609\r\n"),
        ("b5", "EXDATE:20260609T120000Z\r\n"),
        ("b6", "X-NOTE;FLAG:x\r\n"),
        ("b7", "no colon here\r\n"),
        ("b8", "X-NOTE;A=\"q\"junk:x\r\n"),
    ] {
        let (s, b) = dav(
            &r.caldav,
            "PUT",
            &format!("/calendars/account-1/cal-1/{uid}.ics"),
            &put(uid, lines),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uid}: {b}");
    }
    // An Oslo series cannot include the second 02:30 of the autumn fold
    // (00:30Z is the first, 01:30Z the second): its wall clock names the
    // first, so no key could address it. The first side is fine.
    let zoned = |uid: &str, rdate: &str| {
        ics(&format!(
            "UID:{uid}\r\nSUMMARY:z\r\nDTSTART;TZID=Europe/Oslo:20261020T023000\r\n\
             DTEND;TZID=Europe/Oslo:20261020T033000\r\nRDATE:{rdate}\r\n"
        ))
    };
    let (s, b) = dav(
        &r.caldav,
        "PUT",
        "/calendars/account-1/cal-1/f1.ics",
        &zoned("f1", "20261025T013000Z"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, b) = dav(
        &r.caldav,
        "PUT",
        "/calendars/account-1/cal-1/f2.ics",
        &zoned("f2", "20261025T003000Z"),
    )
    .await;
    assert!(s.is_success(), "{s} {b}");
    // A blank line inside the body is refused too.
    let blank = put("b9", "").replace("SUMMARY:p\r\n", "SUMMARY:p\r\n\r\n");
    let (s, _) = dav(
        &r.caldav,
        "PUT",
        "/calendars/account-1/cal-1/b9.ics",
        &blank,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// A raw authored body with an RDATE drives the REPORT by its own lines,
/// not by the structured fields.
#[tokio::test]
async fn raw_body_rdate_drives_report() {
    let r = routers();
    {
        let mut fix = r.handle.write().unwrap();
        let ev = fix
            .events
            .iter_mut()
            .find(|e| e.id == "ev-redundant")
            .unwrap();
        ev.raw_ical = Some(ics(
            "UID:ev-redundant\r\nSUMMARY:raw\r\nDTSTART:20260504T120000Z\r\nDTEND:20260504T130000Z\r\nRDATE:20260720T120000Z\r\n",
        ));
    }
    assert!(
        report(&r, "20260720T000000Z", "20260721T000000Z")
            .await
            .contains("ev-redundant")
    );
    assert!(
        !report(&r, "20260511T000000Z", "20260512T000000Z")
            .await
            .contains("ev-redundant")
    );
}

/// bifrost replaces the override map when it writes recurrence. Drop a
/// floating inclusion in the same request that moves it into an Oslo gap.
#[tokio::test]
async fn jmap_moves_floating_series_and_drops_gap_inclusion() {
    let r = routers();
    let id = "ev-move";
    let uri = "/calendars/account-1/cal-1/ev-move.ics";
    let (s, b) = dav(
        &r.caldav,
        "PUT",
        uri,
        &ics(
            "UID:ev-move\r\nDTSTART:20260328T023000\r\nDURATION:PT30M\r\n\
             RDATE:20260329T023000,20260330T023000\r\n",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let before = jmap_event(&r, id).await;
    assert_eq!(before["timeZone"], Value::Null);
    assert_eq!(
        before["recurrenceOverrides"],
        json!({"2026-03-29T02:30:00": {}, "2026-03-30T02:30:00": {}})
    );
    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {(id): {"timeZone": "Europe/Oslo"}}}),
    )
    .await;
    assert_eq!(set["notUpdated"][id]["type"], "invalidProperties", "{set}");
    assert_eq!(jmap_event(&r, id).await, before);

    let set = jmap(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {(id): {
            "timeZone": "Europe/Oslo",
            "recurrenceOverrides": {"2026-03-30T02:30:00": {}},
        }}}),
    )
    .await;
    assert!(set["updated"].get(id).is_some(), "{set}");
    let after = jmap_event(&r, id).await;
    assert_eq!(after["timeZone"], "Europe/Oslo");
    assert_eq!(after["start"], "2026-03-28T02:30:00");
    assert_eq!(
        after["recurrenceOverrides"],
        json!({"2026-03-30T02:30:00": {}})
    );
}
