#![allow(clippy::unwrap_used)]

//! End-to-end CalDAV tests against the canonical fixture, driven via
//! `Router::oneshot` (no socket bind). Exercises the
//! discovery walk + event listing + REPORT + PUT/DELETE round-trips.
//!
//! Also: OPTIONS and PROPFIND on a calendar (Depth 0 / 1); GET of the
//! event iCalendar body + ETag; REPORT calendar-multiget (status-only
//! 404 for unknown hrefs) and calendar-query (time-range, text-match /
//! prop-filter, with the 403 refusals); PUT / DELETE with If-Match and
//! If-None-Match; `MOVE` between calendars and its refusals; the PUT
//! 409 for an id live at another resource; 405 for unmodelled verbs;
//! the RFC 6578 sync-collection lifecycle (initial, no-change, create /
//! update / delete / MOVE deltas, token binding to collection and reset
//! epoch, request-shape refusals, the delete-and-restore window, the
//! tokenless `caldav_empty_report` calendar); and a cross-protocol
//! assertion that a CalDAV PUT surfaces in Graph `calendarView/delta`.

use http::{Method, Request, StatusCode, header};
use saehrimnir::web::Body;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{caldav, fixture};

fn router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)))
}

fn router_with_enforce(store: saehrimnir::oauth::TokenStore) -> saehrimnir::web::Router {
    use saehrimnir::fixture::OAuthConfig;
    let mut fix =
        fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    fix.oauth = OAuthConfig {
        enforce: true,
        issuer: "https://saehrimnir.test/oauth".to_string(),
    };
    let shared = SharedHandles::for_test(fix).with_token_store(store);
    caldav::router(caldav::AppState { shared })
}

async fn send(method: &str, uri: &str, depth: Option<&str>, body: &str) -> (StatusCode, String) {
    send_with(router(), method, uri, depth, body).await
}

async fn send_with(
    app: saehrimnir::web::Router,
    method: &str,
    uri: &str,
    depth: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:0")
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8");
    if let Some(d) = depth {
        req = req.header("Depth", d);
    }
    let req = req.body(Body::from(body.to_string())).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

const PROPFIND_PRINCIPAL: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:current-user-principal/>
  </D:prop>
</D:propfind>"#;

const PROPFIND_CALENDAR_HOME: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <C:calendar-home-set/>
  </D:prop>
</D:propfind>"#;

const PROPFIND_CALENDARS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"
            xmlns:CS="http://calendarserver.org/ns/"
            xmlns:IC="http://apple.com/ns/ical/">
  <D:prop>
    <D:resourcetype/>
    <D:displayname/>
    <CS:getctag/>
    <IC:calendar-color/>
    <D:current-user-privilege-set/>
  </D:prop>
</D:propfind>"#;

#[tokio::test]
async fn options_advertises_dav_class_and_caldav_verbs() {
    let app = router();
    for path in [
        "/",
        "/principals/account-1/",
        "/calendars/account-1/cal-work/",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["DAV"], "1, calendar-access");
        let allow = resp.headers().get("Allow").unwrap().to_str().unwrap();
        for verb in ["PROPFIND", "REPORT", "GET", "PUT", "DELETE"] {
            assert!(allow.contains(verb), "Allow missing {verb}: {allow}");
        }
    }
}

#[tokio::test]
async fn propfind_root_returns_current_user_principal() {
    let (status, body) = send("PROPFIND", "/", Some("0"), PROPFIND_PRINCIPAL).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("<D:multistatus"));
    assert!(body.contains("/principals/account-1/"));
    assert!(body.contains("current-user-principal"));
}

#[tokio::test]
async fn propfind_well_known_caldav_works_as_root_alias() {
    let (status, body) = send(
        "PROPFIND",
        "/.well-known/caldav",
        Some("0"),
        PROPFIND_PRINCIPAL,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("/principals/account-1/"));
}

#[tokio::test]
async fn propfind_principal_returns_calendar_home_set() {
    let (status, body) = send(
        "PROPFIND",
        "/principals/account-1/",
        Some("0"),
        PROPFIND_CALENDAR_HOME,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("calendar-home-set"));
    assert!(body.contains("/calendars/account-1/"));
}

#[tokio::test]
async fn propfind_calendar_home_depth_1_lists_calendars() {
    let (status, body) = send(
        "PROPFIND",
        "/calendars/account-1/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);

    // Both calendars in the fixture appear with their hrefs and
    // displaynames.
    assert!(body.contains("/calendars/account-1/cal-work/"));
    assert!(body.contains("/calendars/account-1/cal-personal/"));
    assert!(body.contains("<D:displayname>Work</D:displayname>"));
    assert!(body.contains("<D:displayname>Personal</D:displayname>"));

    // Resourcetype carries both `collection` and `calendar` for the
    // calendar collections.
    let occurrences = body.matches("<D:collection/><C:calendar/>").count();
    assert_eq!(
        occurrences, 2,
        "expected 2 calendar resourcetype emissions, got {occurrences}: {body}"
    );

    // The privilege set advertises read and write.
    assert!(body.contains("<D:write/>"));

    // Apple calendar-color comes through for the calendars that
    // declared one in the fixture.
    assert!(body.contains("<IC:calendar-color>lightBlue</IC:calendar-color>"));
}

#[tokio::test]
async fn propfind_calendar_home_depth_0_returns_only_home_collection() {
    let (status, body) = send(
        "PROPFIND",
        "/calendars/account-1/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    // The home collection itself, but no per-calendar entries.
    assert!(!body.contains("/calendars/account-1/cal-work/"));
    assert!(!body.contains("/calendars/account-1/cal-personal/"));
}

#[tokio::test]
async fn propfind_calendar_depth_0_returns_ctag() {
    let body_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:prop>
    <CS:getctag/>
    <D:displayname/>
  </D:prop>
</D:propfind>"#;
    let (status, body) = send(
        "PROPFIND",
        "/calendars/account-1/cal-work/",
        Some("0"),
        body_xml,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(body.contains("<CS:getctag>"));
    assert!(body.contains("<D:displayname>Work</D:displayname>"));
}

#[tokio::test]
async fn propfind_calendar_depth_1_lists_events_with_etag_and_content_type() {
    let body_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:getetag/>
    <D:getcontenttype/>
  </D:prop>
</D:propfind>"#;
    let (status, body) = send(
        "PROPFIND",
        "/calendars/account-1/cal-work/",
        Some("1"),
        body_xml,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);

    // Both events show up by href.
    assert!(body.contains("/calendars/account-1/cal-work/ev-001.ics"));
    assert!(body.contains("/calendars/account-1/cal-work/ev-002.ics"));
    // Each event resource has getetag and getcontenttype.
    let etag_count = body.matches("<D:getetag>").count();
    assert_eq!(etag_count, 2, "expected 2 getetag emissions, body: {body}");
    assert!(body.contains("text/calendar; component=vevent"));
    // Empty cal-personal returns just the calendar entry (no events).
    let (_, personal_body) = send(
        "PROPFIND",
        "/calendars/account-1/cal-personal/",
        Some("1"),
        body_xml,
    )
    .await;
    assert!(!personal_body.contains(".ics"));
}

#[tokio::test]
async fn get_event_returns_icalendar_with_etag() {
    let resp = router()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "text/calendar; charset=utf-8"
    );
    let etag = resp.headers().get("ETag").unwrap().to_str().unwrap();
    // ETag is a quoted opaque string per RFC 7232.
    assert!(etag.starts_with('"') && etag.ends_with('"'), "got: {etag}");
    let body_bytes = resp.into_body().bytes().await.unwrap();
    let body = String::from_utf8(body_bytes.to_vec()).unwrap();
    // Minimum VEVENT shape: BEGIN/END markers, UID, SUMMARY, DTSTART,
    // DTEND, ORGANIZER. The fixture's ev-001 carries Standup.
    assert!(body.contains("BEGIN:VCALENDAR"));
    assert!(body.contains("BEGIN:VEVENT"));
    assert!(body.contains("UID:ev-001"));
    assert!(body.contains("SUMMARY:Standup"));
    assert!(body.contains("DTSTART:20260115T090000Z"));
    assert!(body.contains("DTEND:20260115T091500Z"));
    assert!(body.contains("ORGANIZER"));
    assert!(body.contains("mailto:alice@example.com"));
}

#[tokio::test]
async fn get_unknown_event_returns_404() {
    let resp = router()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-bogus.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn report_calendar_multiget_returns_ical_for_each_href() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <D:getetag/>
    <C:calendar-data/>
  </D:prop>
  <D:href>/calendars/account-1/cal-work/ev-001.ics</D:href>
  <D:href>/calendars/account-1/cal-work/ev-002.ics</D:href>
  <D:href>/calendars/account-1/cal-work/ev-bogus.ics</D:href>
</C:calendar-multiget>"#;
    let (status, response) =
        send("REPORT", "/calendars/account-1/cal-work/", Some("1"), body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    // Each known event surfaces with a getetag and a calendar-data
    // payload.
    assert!(response.contains("ev-001.ics"));
    assert!(response.contains("ev-002.ics"));
    let etag_count = response.matches("<D:getetag>").count();
    assert_eq!(etag_count, 2, "expected 2 etags, got {etag_count}");
    let calendar_data_count = response.matches("<C:calendar-data>").count();
    assert_eq!(calendar_data_count, 2);
    // The missing href gets its own 404 entry.
    assert!(response.contains("ev-bogus.ics"));
    assert!(response.contains("HTTP/1.1 404 Not Found"));
    // The iCalendar bodies survive XML escaping inside calendar-data.
    assert!(response.contains("BEGIN:VEVENT"));
}

#[tokio::test]
async fn report_calendar_multiget_accepts_only_local_member_hrefs() {
    const EVENT: &str = "/calendars/account-1/cal-work/ev-001.ics";
    let absolute = format!("HTTP://127.0.0.1:0{EVENT}");
    let unusable = [
        format!("http://elsewhere:0{EVENT}"),
        format!("https://127.0.0.1:0{EVENT}"),
        format!("{EVENT}?q=1"),
        format!("{EVENT}/"),
        "/calendars/account-1/cal-work//ev-001.ics".to_string(),
        "ev-001.ics".to_string(),
    ];
    let rows: String = [absolute.as_str(), EVENT]
        .into_iter()
        .chain(unusable.iter().map(String::as_str))
        .map(|href| format!("<D:href>{href}</D:href>"))
        .collect();
    let body = format!(
        r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
        <D:prop><D:getetag/><C:calendar-data/></D:prop>{rows}</C:calendar-multiget>"#
    );
    let (status, response) =
        send("REPORT", "/calendars/account-1/cal-work/", Some("1"), &body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(response.matches("BEGIN:VEVENT").count(), 2, "{response}");
    for href in unusable {
        assert!(
            response.contains(&format!(
                "<D:href>{href}</D:href><D:status>HTTP/1.1 404 Not Found"
            )),
            "{response}"
        );
    }
}

#[tokio::test]
async fn report_calendar_query_filters_by_time_range() {
    // ev-001 is 2026-01-15, ev-002 is 2026-02-01. Query a window
    // that covers only January.
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <D:getetag/>
    <C:calendar-data/>
  </D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="VEVENT">
        <C:time-range start="20260101T000000Z" end="20260131T235959Z"/>
      </C:comp-filter>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#;
    let (status, response) =
        send("REPORT", "/calendars/account-1/cal-work/", Some("1"), body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(response.contains("ev-001.ics"));
    assert!(
        !response.contains("ev-002.ics"),
        "out-of-range event leaked: {response}"
    );
}

/// A time-range side may be absent (open, RFC 4791 9.9), but a side
/// that is present and does not parse is refused - it used to drop the
/// whole range and return every event.
#[tokio::test]
async fn report_calendar_query_time_range_sides() {
    let query = |range: &str| {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
    <C:time-range {range}/>
  </C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#
        )
    };
    let (status, response) = send(
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        &query(r#"start="20260120T000000Z""#),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(response.contains("ev-002.ics"), "{response}");
    assert!(!response.contains("ev-001.ics"), "{response}");
    let (status, _) = send(
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        &query(r#"start="2026-01-20 00:00:00Z" end="20260131T235959Z""#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn report_calendar_query_with_no_range_returns_all_events() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <D:getetag/>
    <C:calendar-data/>
  </D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="VEVENT"/>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#;
    let (status, response) =
        send("REPORT", "/calendars/account-1/cal-work/", Some("1"), body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(response.contains("ev-001.ics"));
    assert!(response.contains("ev-002.ics"));
}

#[tokio::test]
async fn put_creates_new_event_and_returns_etag() {
    let app = router();
    let body = "BEGIN:VCALENDAR\r\n\
                VERSION:2.0\r\n\
                BEGIN:VEVENT\r\n\
                UID:ev-new\r\n\
                SUMMARY:Sprint planning\r\n\
                DTSTART:20260301T100000Z\r\n\
                DTEND:20260301T110000Z\r\n\
                LOCATION:Online\r\n\
                END:VEVENT\r\n\
                END:VCALENDAR\r\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-new.ics")
                .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    // The server serves its own projection, not these bytes, so it
    // promises no strong validator for them (RFC 4791 5.3.4).
    assert!(resp.headers().get("ETag").is_none());

    // GET round-trip sees the new event.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-new.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let get_etag = resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let body_bytes = resp.into_body().bytes().await.unwrap();
    let body = String::from_utf8(body_bytes.to_vec()).unwrap();
    assert!(body.contains("UID:ev-new"));
    assert!(body.contains("SUMMARY:Sprint planning"));

    // PUT the served bytes back verbatim (with the summary edited the way
    // the server itself writes it): this time they are what a GET will
    // serve, so the response carries the new strong ETag, and a GET
    // agrees.
    let edited = body.replace("Sprint planning", "Sprint review");
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-new.ics")
                .body(Body::from(edited.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let put_etag = resp
        .headers()
        .get("ETag")
        .expect("verbatim PUT")
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(put_etag, get_etag);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-new.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.headers().get("ETag").unwrap().to_str().unwrap(),
        put_etag
    );
    let served = resp.into_body().bytes().await.unwrap();
    assert_eq!(String::from_utf8(served.to_vec()).unwrap(), edited);
}

#[tokio::test]
async fn put_keeps_unmodelled_properties_alongside_live_structured_fields() {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let app = caldav::router(caldav::AppState::for_test(shared.clone()));
    let graph = saehrimnir::graph::router(saehrimnir::graph::AppState { shared });
    let uri = "/calendars/account-1/cal-work/ev-001.ics";
    let extra = concat!(
        "ATTACH;FMTTYPE=application/pdf:https://example.test/file.pdf\r\n",
        "x-Note;X-Label=\"a:b;c\":one\\,two\r\n",
        "URL:https://example.test/meeting\r\n",
        "X-NOTE:second\r\n",
    );
    let input = EV_001_ICAL
        .replace("BEGIN:VEVENT", "X-CALENDAR:work\r\nBEGIN:VEVENT")
        .replace("SUMMARY:", &format!("{extra}SUMMARY:"))
        .replace("file.pdf", "file.\r\n pdf");
    let response = app
        .clone()
        .oneshot(Request::put(uri).body(Body::from(input)).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(!response.headers().contains_key(header::ETAG));

    let (_, served) = send_with(app.clone(), "GET", uri, None, "").await;
    assert!(
        served.contains("X-CALENDAR:work\r\nBEGIN:VEVENT"),
        "{served}"
    );
    assert!(served.contains(&format!("{extra}END:VEVENT")), "{served}");
    let token = propfind_token(&app, "cal-work").await;
    let edited = served.replace("X-NOTE:second", "X-NOTE:changed");
    let response = app
        .clone()
        .oneshot(Request::put(uri).body(Body::from(edited.clone())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let etag = &response.headers()[header::ETAG];
    let get = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(get.headers()[header::ETAG], etag);
    assert_eq!(get.into_body().bytes().await.unwrap(), edited);
    let (_, delta) = sync(&app, "cal-work", &token).await;
    assert!(delta.contains(uri), "{delta}");
    let query = text_query("X-NOTE", "changed", "").replace("<D:getetag/>", "<C:calendar-data/>");
    let (status, report) = send_with(
        app.clone(),
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        &query,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        report.contains(uri) && report.contains("X-NOTE:changed"),
        "{report}"
    );

    let status = call_with(
        &graph,
        "PATCH",
        "/v1.0/me/events/ev-001",
        &[("Content-Type", "application/json")],
        r#"{"subject":"From Graph"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, patched) = send_with(app.clone(), "GET", uri, None, "").await;
    assert_eq!(
        patched,
        edited.replace("SUMMARY:Again", "SUMMARY:From Graph")
    );

    // A rejected replacement cannot clear residue. A successful one can.
    let token = propfind_token(&app, "cal-work").await;
    for unsupported in [
        "EXRULE:FREQ=DAILY",
        "BEGIN:X-NESTED\r\nX-PROP:data\r\nEND:X-NESTED",
        "X-NOTE:a\rb",
    ] {
        let bad = EV_001_ICAL.replace("SUMMARY:", &format!("{unsupported}\r\nSUMMARY:"));
        assert_eq!(
            call_with(&app, "PUT", uri, &[], &bad).await,
            StatusCode::BAD_REQUEST
        );
    }
    for (original, replacement) in [
        ("SUMMARY:", "SUMMARY;language=en:"),
        ("DTSTART:", "DTSTART;X-CUSTOM=1:"),
        (
            "SUMMARY:",
            concat!(
                "ATTENDEE;CN=Person;DELEGATED-TO=\"mailto:other@example.test\":",
                "mailto:person@example.test\r\nSUMMARY:"
            ),
        ),
    ] {
        assert!(EV_001_ICAL.contains(original));
        let bad = EV_001_ICAL.replace(original, replacement);
        assert_eq!(
            call_with(&app, "PUT", uri, &[], &bad).await,
            StatusCode::BAD_REQUEST,
            "{replacement}"
        );
    }
    assert_eq!(propfind_token(&app, "cal-work").await, token);
    assert_eq!(
        send_with(app.clone(), "GET", uri, None, "").await.1,
        patched
    );
    assert_eq!(
        call_with(&app, "PUT", uri, &[], EV_001_ICAL).await,
        StatusCode::NO_CONTENT
    );
    let (_, replaced) = send_with(app, "GET", uri, None, "").await;
    assert!(
        !replaced.contains("X-CALENDAR")
            && !replaced.contains("ATTACH")
            && !replaced.contains("X-NOTE")
    );
}

#[tokio::test]
async fn lossy_put_quirks_apply_to_the_master_and_detached_events() {
    let uri = "/calendars/account-1/cal-work/loss.ics";
    let input = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//saehrimnir//mock CalDAV//EN\r\n",
        "X-CALENDAR:work\r\nBEGIN:VEVENT\r\nUID:loss\r\nSUMMARY:Series\r\n",
        "DTSTART:20260601T120000Z\r\nDTEND:20260601T130000Z\r\n",
        "RRULE:FREQ=DAILY;COUNT=3\r\nATTACH:https://example.test/doc\r\nEND:VEVENT\r\n",
        "BEGIN:VEVENT\r\nUID:loss\r\nRECURRENCE-ID:20260602T120000Z\r\n",
        "SUMMARY:Edit\r\nDTSTART:20260602T120000Z\r\nDTEND:20260602T130000Z\r\n",
        "URL:https://example.test/edit\r\nX-NOTE;X-MARK=1:extra\r\nEND:VEVENT\r\n",
        "BEGIN:VEVENT\r\nUID:loss\r\nRECURRENCE-ID:20260603T120000Z\r\n",
        "SUMMARY:Series\r\nDTSTART:20260603T120000Z\r\nDTEND:20260603T130000Z\r\n",
        "X-ONLY:third\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let report = format!(
        r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
        <D:prop><D:getetag/><C:calendar-data/></D:prop><D:href>{uri}</D:href>
        </C:calendar-multiget>"#
    );
    for drop_properties in [false, true] {
        for drop_parameters in [false, true] {
            let mut fix =
                fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
            fix.quirks.caldav = caldav::Quirks {
                drop_unmodelled_properties: drop_properties,
                drop_unsupported_parameters: drop_parameters,
            };
            let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
            let tagged = input
                .replace("DTSTART:", "DTSTART;X-EXTRA=yes:")
                .replace("SUMMARY:", "SUMMARY;LANGUAGE=en:");
            if !drop_parameters {
                assert_eq!(
                    call_with(&app, "PUT", uri, &[], &tagged).await,
                    StatusCode::BAD_REQUEST
                );
            }
            let body = if drop_parameters { &tagged } else { input };
            let put = app
                .clone()
                .oneshot(Request::put(uri).body(Body::from(body.to_owned())).unwrap())
                .await
                .unwrap();
            assert_eq!(put.status(), StatusCode::CREATED);
            // The plain input is already canonical. Only a lossy PUT
            // should need a follow-up GET for its validator.
            assert_eq!(
                put.headers().contains_key(header::ETAG),
                !drop_properties && !drop_parameters
            );
            let get = app
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let tag = get.headers()[header::ETAG].to_str().unwrap().to_owned();
            let served =
                String::from_utf8(get.into_body().bytes().await.unwrap().to_vec()).unwrap();
            for line in [
                "SUMMARY:Series",
                "SUMMARY:Edit",
                "RECURRENCE-ID:20260602T120000Z",
            ] {
                assert!(served.contains(line), "{served}");
            }
            assert!(!served.contains("X-EXTRA") && !served.contains("LANGUAGE"));
            for line in [
                "X-CALENDAR:work",
                "ATTACH:",
                "URL:",
                "X-NOTE;X-MARK=1:extra",
                "X-ONLY:third",
                "RECURRENCE-ID:20260603T120000Z",
            ] {
                assert_eq!(served.contains(line), !drop_properties, "{served}");
            }
            let (status, result) = send_with(
                app.clone(),
                "REPORT",
                "/calendars/account-1/cal-work/",
                Some("1"),
                &report,
            )
            .await;
            assert_eq!(status, StatusCode::MULTI_STATUS);
            assert!(result.contains(&tag.replace('"', "&quot;")), "{result}");
            assert!(result.contains(&served), "{result}");

            for bad in [
                "SUMMARY;LANGUAGE:",
                "BEGIN:VTODO\r\nEND:VTODO\r\nSUMMARY:",
                "EXRULE:FREQ=DAILY\r\nSUMMARY:",
            ] {
                let malformed = input.replace("SUMMARY:", bad);
                assert_eq!(
                    call_with(&app, "PUT", uri, &[], &malformed).await,
                    StatusCode::BAD_REQUEST
                );
            }
            // Only the exact stored projection earns a strong PUT validator.
            let echo = app
                .oneshot(
                    Request::put(uri)
                        .header(header::IF_MATCH, &tag)
                        .body(Body::from(served))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(echo.status(), StatusCode::NO_CONTENT);
            assert!(echo.headers().contains_key(header::ETAG));
        }
    }
}

#[tokio::test]
async fn detached_residue_alone_keeps_its_slot_and_retires_with_it() {
    let (app, handle) = shared_router();
    let uri = "/calendars/account-1/cal-work/ev-extra.ics";
    let moved = "/calendars/account-1/cal-personal/ev-extra.ics";
    let input = concat!(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ev-extra\r\n",
        "DTSTART:20260601T120000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\nX-NOTE:master\r\nEND:VEVENT\r\n",
        "BEGIN:VEVENT\r\nUID:ev-extra\r\nRECURRENCE-ID:20260603T120000Z\r\n",
        "DTSTART:20260603T120000Z\r\nX-NOTE:third\r\nEND:VEVENT\r\n",
        "BEGIN:VEVENT\r\nUID:ev-extra\r\nRECURRENCE-ID:20260602T120000Z\r\n",
        "DTSTART:20260602T120000Z\r\nSUMMARY:Edit\r\nX-NOTE:second\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    assert_eq!(
        call_with(&app, "PUT", uri, &[], input).await,
        StatusCode::CREATED
    );
    assert_eq!(
        call_with(&app, "MOVE", uri, &[("Destination", moved)], "").await,
        StatusCode::CREATED
    );
    let (_, served) = send_with(app.clone(), "GET", moved, None, "").await;
    let events: Vec<_> = served.split("BEGIN:VEVENT").skip(1).collect();
    assert_eq!(events.len(), 3, "{served}");
    assert_eq!(served.matches("X-NOTE:").count(), 3);
    assert!(events[0].contains("X-NOTE:master"));
    assert!(
        events[1].contains("RECURRENCE-ID:20260602T120000Z") && events[1].contains("X-NOTE:second")
    );
    assert!(
        events[2].contains("RECURRENCE-ID:20260603T120000Z") && events[2].contains("X-NOTE:third")
    );

    let unsupported = input.replace(
        "SUMMARY:Edit",
        "SUMMARY;ALTREP=\"https://example.test\":Edit",
    );
    assert_eq!(
        call_with(&app, "PUT", moved, &[], &unsupported).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_with(app.clone(), "GET", moved, None, "").await.1,
        served
    );

    // Another writer shortens and then restores the series.
    for count in [2, 3] {
        handle.write().unwrap().mutate(|f| {
            let event = f.events.iter_mut().find(|e| e.id == "ev-extra").unwrap();
            event.recurrence_rule = Some(format!("FREQ=DAILY;COUNT={count}"));
            fixture::MutationDiff {
                event_updated: vec![event.id.clone()],
                ..Default::default()
            }
        });
    }
    let (_, shortened) = send_with(app.clone(), "GET", moved, None, "").await;
    assert!(!shortened.contains("third") && shortened.contains("X-NOTE:second"));
    let mut replacement = handle
        .read()
        .unwrap()
        .events
        .iter()
        .find(|e| e.id == "ev-extra")
        .unwrap()
        .clone();
    assert_eq!(
        call_with(&app, "DELETE", moved, &[], "").await,
        StatusCode::NO_CONTENT
    );
    replacement.calendar_id = "cal-work".into();
    handle.write().unwrap().mutate(|f| {
        f.events.push(replacement);
        fixture::MutationDiff {
            event_created: vec!["ev-extra".into()],
            ..Default::default()
        }
    });
    let (status, recreated) = send_with(app, "GET", uri, None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!recreated.contains("X-NOTE"), "{recreated}");
}

#[tokio::test]
async fn put_logs_readable_text_before_validation_and_preconditions() {
    use saehrimnir::connection_id::ConnInfo;
    use serde_json::json;
    let log = saehrimnir::request_log::RequestLog::default();
    let app = rsvp_router_with_log(log.clone());
    let path = "/calendars/self/cal-1/ev%2Dlog.ics";
    let body = EV_001_ICAL.replace("ev-001", "ev-log");
    // Quotes and escapes put the serialized text over the cap.
    let large = body.replace("Again", &"a".repeat(3940));
    let size = json!(large).to_string().len();
    assert!(large.len() <= 4096 && size > 4096);
    for (bytes, status, expected) in [
        (body.as_bytes(), StatusCode::CREATED, Some(json!(body))),
        (
            large.as_bytes(),
            StatusCode::PRECONDITION_FAILED,
            Some(json!({"truncated": true, "size": size})),
        ),
        (
            b"broken".as_slice(),
            StatusCode::BAD_REQUEST,
            Some(json!("broken")),
        ),
        (b"".as_slice(), StatusCode::BAD_REQUEST, None),
        (b"\xff".as_slice(), StatusCode::BAD_REQUEST, None),
    ] {
        log.clear();
        let request = Request::put(format!("{path}?a=b"))
            .header(header::IF_NONE_MATCH, "*")
            .extension(ConnInfo {
                peer: "127.0.0.1:1234".parse().unwrap(),
                id: 77,
            })
            .body(Body::from(bytes.to_vec()))
            .unwrap();
        assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        let rows = log.snapshot();
        assert_eq!(rows.len(), 1 + usize::from(expected.is_some()));
        for row in &rows {
            assert_eq!(row.protocol, "caldav");
            assert_eq!(row.command, format!("PUT {path}"));
            assert_eq!(row.connection_id, Some(77));
        }
        assert_eq!(rows[0].detail, json!({"query":"a=b"}));
        if let Some(value) = expected {
            assert_eq!(rows[1].detail, json!({"body":value}));
        }
    }
}

#[tokio::test]
async fn put_updates_existing_event_and_etag_changes() {
    let app = router();
    // Get the baseline ETag for ev-001.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let baseline_etag = resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Update via PUT.
    let body = "BEGIN:VCALENDAR\r\n\
                VERSION:2.0\r\n\
                BEGIN:VEVENT\r\n\
                UID:ev-001\r\n\
                SUMMARY:Standup (rescheduled)\r\n\
                DTSTART:20260115T100000Z\r\n\
                DTEND:20260115T101500Z\r\n\
                END:VEVENT\r\n\
                END:VCALENDAR\r\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(
        resp.headers().get("ETag").is_none(),
        "bytes were re-serialized"
    );

    // Subsequent GET reflects the rescheduled time.
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let new_etag = resp.headers().get("ETag").unwrap().to_str().unwrap();
    assert_ne!(new_etag, baseline_etag, "ETag must cycle on update");
    let body = String::from_utf8(resp.into_body().bytes().await.unwrap().to_vec()).unwrap();
    assert!(body.contains("DTSTART:20260115T100000Z"));
    assert!(body.contains("Standup (rescheduled)"));
}

#[tokio::test]
async fn put_with_if_match_mismatch_returns_412() {
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\nSUMMARY:X\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let resp = router()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .header("If-Match", "\"stale-etag\"")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn put_with_if_match_star_on_missing_event_returns_412() {
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-new2\r\nSUMMARY:X\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let resp = router()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-new2.ics")
                .header("If-Match", "*")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn delete_removes_event() {
    let app = router();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/calendars/account-1/cal-work/ev-002.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Subsequent GET 404s.
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-002.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_with_body_uid_mismatch_returns_400() {
    // Regression: PUT body's UID must match the URL's event id, or
    // the resource ↔ id mapping breaks. URL says ev-mismatch but
    // body's UID:ev-other - 400, and the URL's resource is not
    // touched.
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-other\r\nSUMMARY:X\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let resp = router()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-mismatch.ics")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_with_multi_vevent_body_returns_400() {
    // Regression: a body with two VEVENTs is rejected. Pre-fix the
    // first VEVENT was parsed and the second silently dropped,
    // letting an attacker supply two with conflicting UIDs.
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
                BEGIN:VEVENT\r\nUID:ev-001\r\nSUMMARY:Real\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\n\
                BEGIN:VEVENT\r\nUID:ev-shadow\r\nSUMMARY:Smuggled\r\nDTSTART:20260115T100000Z\r\nDTEND:20260115T110000Z\r\nEND:VEVENT\r\n\
                END:VCALENDAR\r\n";
    let resp = router()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_if_match_wildcard_is_bare_and_tags_are_strong() {
    let app = router();

    // Get baseline ETag for ev-001.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let etag = resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // A quoted `"*"` is an ordinary entity tag (RFC 9110 13.1.1), not
    // the wildcard, so it matches nothing; the bare `*` matches the existing resource.
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\nSUMMARY:V1\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    for (condition, want) in [
        ("\"*\"", StatusCode::PRECONDITION_FAILED),
        ("*", StatusCode::NO_CONTENT),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/calendars/account-1/cal-work/ev-001.ics")
                    .header("If-Match", condition)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), want, "If-Match: {condition}");
    }

    // PUT with W/<current-etag> (weak validator wrapping the current
    // etag). After the previous PUT the etag changed, so refetch.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let etag2 = resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(etag2, etag);

    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\nSUMMARY:V2\r\nDTSTART:20260115T090000Z\r\nDTEND:20260115T091500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let weak = format!("W/{etag2}");
    for condition in [weak.as_str(), "W/*", "W/\"*\""] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/calendars/account-1/cal-work/ev-001.ics")
                    .header("If-Match", condition)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::PRECONDITION_FAILED,
            "{condition}"
        );
    }

    let resp = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .header("If-Match", format!("{weak}, {etag2}"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn delete_with_if_match_mismatch_returns_412() {
    let resp = router()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .header("If-Match", "\"wrong\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
}

/// DELETE then PUT of the same href is ordinary CalDAV client traffic
/// and reissues the event id. The record existed at both ends of the
/// window, so every delta walk reports an update, not silence (an
/// order-blind created-and-destroyed cancel used to drop it), and a
/// re-PUT into ANOTHER calendar still tombstones the first one.
#[tokio::test]
async fn delete_then_put_same_href_reads_as_an_update() {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = caldav::router(caldav::AppState { shared: handles });
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    let call = |method: &'static str, uri: &'static str, body: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        }
    };
    let ical = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\nSUMMARY:Again\r\nDTSTART:20260601T120000Z\r\nDTEND:20260601T130000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let href = "/calendars/account-1/cal-work/ev-001.ics";
    assert_eq!(call("DELETE", href, "").await, StatusCode::NO_CONTENT);
    assert_eq!(call("PUT", href, ical).await, StatusCode::CREATED);
    {
        let f = handle.read().unwrap();
        let any = f.event_delta_since_any(&s0, "account-1").unwrap();
        assert_eq!(any.updated, vec!["ev-001"]);
        assert!(any.created.is_empty() && any.destroyed.is_empty());
        assert_eq!(
            f.event_delta_since(&s0, "cal-work").unwrap().updated,
            vec!["ev-001"]
        );
    }
    let s1 = handle.read().unwrap().state_for("account-1").to_string();
    assert_eq!(call("DELETE", href, "").await, StatusCode::NO_CONTENT);
    let other = "/calendars/account-1/cal-personal/ev-001.ics";
    assert_eq!(call("PUT", other, ical).await, StatusCode::CREATED);
    let f = handle.read().unwrap();
    assert_eq!(
        f.event_delta_since(&s1, "cal-work").unwrap().destroyed,
        vec!["ev-001"]
    );
    assert_eq!(
        f.event_delta_since(&s1, "cal-personal").unwrap().created,
        vec!["ev-001"]
    );
}

/// One request against a shared fixture handle, with extra headers.
async fn call_with(
    app: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> StatusCode {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8080");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    app.clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
        .status()
}

fn shared_router() -> (saehrimnir::web::Router, saehrimnir::shared::FixtureHandle) {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = caldav::router(caldav::AppState { shared: handles });
    (app, handle)
}

const EV_001_ICAL: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\nSUMMARY:Again\r\nDTSTART:20260601T120000Z\r\nDTEND:20260601T130000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// A client relocates an event by MOVE (absolute-URI Destination,
/// `Overwrite: F`, same resource name). The move is one record changing
/// calendar: an update account-wide, a tombstone in the calendar it
/// left, a create in the one it joined, and the event is readable at
/// the new href only.
#[tokio::test]
async fn move_relocates_an_event_between_calendars() {
    let (app, handle) = shared_router();
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    let src = "/calendars/account-1/cal-work/ev-001.ics";
    let dst = "/calendars/account-1/cal-personal/ev-001.ics";
    let status = call_with(
        &app,
        "MOVE",
        src,
        &[
            (
                "Destination",
                // Scheme and host compare case-insensitively.
                "HTTP://127.0.0.1:8080/calendars/account-1/cal-personal/ev-001.ics",
            ),
            ("Overwrite", "F"),
        ],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        call_with(&app, "GET", src, &[], "").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(call_with(&app, "GET", dst, &[], "").await, StatusCode::OK);
    let f = handle.read().unwrap();
    assert_eq!(f.events.iter().filter(|e| e.id == "ev-001").count(), 1);
    let any = f.event_delta_since_any(&s0, "account-1").unwrap();
    assert_eq!(any.updated, vec!["ev-001"]);
    assert!(any.created.is_empty() && any.destroyed.is_empty());
    assert_eq!(
        f.event_delta_since(&s0, "cal-work").unwrap().destroyed,
        vec!["ev-001"]
    );
    assert_eq!(
        f.event_delta_since(&s0, "cal-personal").unwrap().created,
        vec!["ev-001"]
    );
}

/// What MOVE refuses, each with a status a client reads as a real
/// error rather than a fallback trigger, and none of them moving state.
#[tokio::test]
async fn move_refusals_leave_the_event_in_place() {
    let (app, handle) = shared_router();
    let src = "/calendars/account-1/cal-work/ev-001.ics";
    let cases: &[(&[(&str, &str)], StatusCode)] = &[
        (&[], StatusCode::BAD_REQUEST),
        (
            &[(
                "Destination",
                "http://elsewhere:9/calendars/account-1/cal-personal/ev-001.ics",
            )],
            StatusCode::BAD_GATEWAY,
        ),
        (
            &[(
                "Destination",
                "https://127.0.0.1:8080/calendars/account-1/cal-personal/ev-001.ics",
            )],
            StatusCode::BAD_GATEWAY,
        ),
        (
            &[(
                "Destination",
                "/calendars/account-1/cal-personal/renamed.ics",
            )],
            StatusCode::FORBIDDEN,
        ),
        (&[("Destination", src)], StatusCode::FORBIDDEN),
        (
            &[("Destination", "/calendars/account-1/cal-missing/ev-001.ics")],
            StatusCode::CONFLICT,
        ),
        (
            &[
                (
                    "Destination",
                    "/calendars/account-1/cal-personal/ev-001.ics",
                ),
                ("If-Match", "\"stale\""),
            ],
            StatusCode::PRECONDITION_FAILED,
        ),
        // A refusal is not masked by a stale If-Match (RFC 9110 13.2.1).
        (
            &[
                ("Destination", "/calendars/account-1/cal-missing/ev-001.ics"),
                ("If-Match", "\"stale\""),
            ],
            StatusCode::CONFLICT,
        ),
        (
            &[(
                "Destination",
                "/calendars/account-1/cal-personal/ev-001.ics?x=1",
            )],
            StatusCode::BAD_REQUEST,
        ),
    ];
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    for (headers, want) in cases {
        assert_eq!(
            call_with(&app, "MOVE", src, headers, "").await,
            *want,
            "{headers:?}"
        );
    }
    assert_eq!(
        call_with(
            &app,
            "MOVE",
            "/calendars/account-1/cal-work/no-such.ics",
            &[(
                "Destination",
                "/calendars/account-1/cal-personal/no-such.ics"
            )],
            "",
        )
        .await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(handle.read().unwrap().state_for("account-1"), s0);
}

/// A PUT of an id live at another resource would make a second live
/// record under one id, which every other protocol and the change log
/// would collapse into the first. The mock refuses it with 409 (a model
/// limit, not an RFC no-uid-conflict) and moves no state. The refusal
/// outranks the request's preconditions, which RFC 9110 13.2.1
/// evaluates only for a request that would otherwise succeed.
#[tokio::test]
async fn put_of_an_id_live_in_another_calendar_is_refused() {
    let (app, handle) = shared_router();
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    let other = "/calendars/account-1/cal-personal/ev-001.ics";
    assert_eq!(
        call_with(&app, "PUT", other, &[], EV_001_ICAL).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call_with(&app, "PUT", other, &[("If-Match", "*")], EV_001_ICAL).await,
        StatusCode::CONFLICT
    );
    let f = handle.read().unwrap();
    assert_eq!(f.events.iter().filter(|e| e.id == "ev-001").count(), 1);
    assert_eq!(f.state_for("account-1"), s0);
}

/// `If-None-Match: *` is create-only, which a client's event create sends.
#[tokio::test]
async fn put_if_none_match_star_refuses_an_existing_event() {
    let (app, _handle) = shared_router();
    let href = "/calendars/account-1/cal-work/ev-001.ics";
    assert_eq!(
        call_with(&app, "PUT", href, &[("If-None-Match", "*")], EV_001_ICAL).await,
        StatusCode::PRECONDITION_FAILED
    );
}

/// An unmodelled verb is 405 with `Allow`, the status a client reads as
/// "not implemented"; a 404 would read as a missing resource.
#[tokio::test]
async fn unmodelled_verb_answers_405_with_allow() {
    let resp = router()
        .oneshot(
            Request::builder()
                .method(Method::from_bytes(b"COPY").unwrap())
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    let allow = resp.headers().get("allow").unwrap().to_str().unwrap();
    assert!(allow.contains("MOVE"), "{allow}");
}

#[tokio::test]
async fn caldav_put_visible_through_graph_calendar_view_delta() {
    // Both surfaces share the same fixture handle, so a CalDAV PUT
    // must surface in the next Graph calendarView/delta walk.
    use saehrimnir::graph;
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let caldav_app = caldav::router(caldav::AppState {
        shared: handles.clone(),
    });
    let graph_state = graph::AppState { shared: handles };
    let graph_app = graph::router(graph_state);

    // Bootstrap delta token.
    let resp = graph_app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1.0/me/calendars/cal-work/calendarView/delta?startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z")
                .header(header::HOST, "127.0.0.1:0")
                .header(header::AUTHORIZATION, "Bearer x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let delta_link = v["@odata.deltaLink"].as_str().unwrap().to_string();
    let delta_path = delta_link
        .split_once("/v1.0/")
        .map(|(_, p)| format!("/v1.0/{p}"))
        .unwrap();

    // CalDAV PUT a new event.
    let put_body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-from-caldav\r\nSUMMARY:Cross-protocol\r\nDTSTART:20260601T120000Z\r\nDTEND:20260601T130000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let resp = caldav_app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-from-caldav.ics")
                .body(Body::from(put_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Graph delta walk now sees the new event.
    let resp = graph_app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(&delta_path)
                .header(header::HOST, "127.0.0.1:0")
                .header(header::AUTHORIZATION, "Bearer x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let value = v["value"].as_array().unwrap();
    assert!(
        value.iter().any(|e| e["id"] == "ev-from-caldav"),
        "Graph delta should observe the CalDAV PUT: {value:?}"
    );
}

#[tokio::test]
async fn propfind_path_with_duplicate_slashes_returns_404() {
    for path in [
        "/calendars//account-1/cal-work/",
        "/calendars/account-1/cal-work//",
    ] {
        let (status, _) = send("PROPFIND", path, Some("0"), PROPFIND_CALENDARS).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn propfind_path_percent_decodes_segments() {
    // Real clients (Apple Calendar) round-trip ids through URL
    // percent-encoding. Without per-segment decoding, a calendar
    // id like `cal-work` requested as `cal%2Dwork` wouldn't match.
    let (status, body) = send(
        "PROPFIND",
        "/calendars/account-1/cal%2Dwork/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("displayname"),
        "percent-decoded path didn't reach the calendar handler: {body:?}"
    );
}

#[tokio::test]
async fn propfind_unknown_calendar_returns_404() {
    let (status, _) = send(
        "PROPFIND",
        "/calendars/account-1/cal-bogus/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Regression: ETags must be per-resource, not derived from the
/// fixture-wide state token. A mutation in calendar A used to bump
/// every event's ETag in calendar B and B's CTag too, forcing
/// real-client re-walks of every calendar after every unrelated
/// mutation. Walks the change_log to find the last touch of each
/// specific resource instead.
#[tokio::test]
async fn caldav_etag_and_ctag_are_per_resource_not_fixture_wide() {
    let app = router();

    // Capture baselines: ev-001 ETag (lives in cal-work) and the
    // PROPFIND CTag for cal-personal (which has no events).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ev001_etag_before = resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let (_, body_before) = send_with(
        app.clone(),
        "PROPFIND",
        "/calendars/account-1/cal-personal/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    let cal_personal_ctag_before = extract_ctag(&body_before);

    // Mutate inside cal-work: PUT a brand-new event there. Pre-fix
    // this would have bumped ev-001's ETag (sibling event, same
    // calendar AND fixture state) and cal-personal's CTag (sibling
    // calendar, same fixture state). Post-fix: ev-001 unchanged
    // (its specific id wasn't touched), cal-personal CTag unchanged
    // (no event in that calendar was touched).
    let body = "BEGIN:VCALENDAR\r\n\
                VERSION:2.0\r\n\
                BEGIN:VEVENT\r\n\
                UID:ev-fresh\r\n\
                SUMMARY:Unrelated\r\n\
                DTSTART:20260301T100000Z\r\n\
                DTEND:20260301T110000Z\r\n\
                END:VEVENT\r\n\
                END:VCALENDAR\r\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-fresh.ics")
                .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // ev-001 ETag must be unchanged.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-1/cal-work/ev-001.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ev001_etag_after = resp.headers().get("ETag").unwrap().to_str().unwrap();
    assert_eq!(
        ev001_etag_after, ev001_etag_before,
        "ev-001 ETag bumped by an unrelated PUT to ev-fresh"
    );

    // cal-personal CTag must be unchanged.
    let (_, body_after) = send_with(
        app.clone(),
        "PROPFIND",
        "/calendars/account-1/cal-personal/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    let cal_personal_ctag_after = extract_ctag(&body_after);
    assert_eq!(
        cal_personal_ctag_after, cal_personal_ctag_before,
        "cal-personal CTag bumped by an unrelated PUT in cal-work"
    );

    // Sanity: cal-work's CTag DID advance (the calendar this PUT
    // landed in must report a fresh CTag so subscribed clients re-
    // walk it).
    let (_, body_work) = send_with(
        app,
        "PROPFIND",
        "/calendars/account-1/cal-work/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    let cal_work_ctag = extract_ctag(&body_work);
    assert_ne!(
        cal_work_ctag, cal_personal_ctag_before,
        "cal-work CTag should differ from cal-personal's pristine CTag after a PUT"
    );
}

fn extract_ctag(body: &str) -> String {
    let open = body
        .find("<CS:getctag>")
        .or_else(|| body.find("<getctag>"))
        .expect("CTag in body");
    let after = &body[open..];
    let val_start = after.find('>').unwrap() + 1;
    let val_end = after[val_start..].find('<').unwrap();
    after[val_start..val_start + val_end].to_string()
}

/// Bearer enforcement parity with the JMAP / Graph / Gmail
/// listeners: when `fixture.oauth.enforce` is true, every CalDAV
/// verb must reject requests without a valid bearer. Pre-fix CalDAV
/// silently bypassed enforcement, leaving PUT / DELETE reachable
/// with no token.
#[tokio::test]
async fn caldav_enforces_bearer_when_oauth_enforce_is_true() {
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_enforce(store.clone());

    // No header: every CalDAV verb returns 401 + WWW-Authenticate.
    for method in ["OPTIONS", "PROPFIND", "GET", "PUT", "DELETE", "REPORT"] {
        let req = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri("/calendars/account-1/cal-work/")
            .header(header::HOST, "127.0.0.1:0")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method}: expected 401"
        );
        assert_eq!(
            resp.headers()
                .get("WWW-Authenticate")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer"),
            "{method}: missing WWW-Authenticate"
        );
    }

    // With a valid token, the same OPTIONS request succeeds.
    let token = store.mint("authorization_code", "account-1");
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/calendars/account-1/cal-work/")
        .header(header::HOST, "127.0.0.1:0")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ── Recurrence ──────────────────────────────────────────────────────

fn recurrence_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new(
        "fixtures/calendar-recurrence-small.toml",
    ))
    .unwrap();
    caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn caldav_get_event_emits_rrule_and_exdate() {
    let (status, body) = send_with(
        recurrence_router(),
        "GET",
        "/calendars/account-1/cal-work/ev-monthly.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("RRULE:FREQ=MONTHLY;BYMONTHDAY=15;UNTIL=20261215T170000Z"),
        "missing RRULE: {body}"
    );
    // Both exdates round-trip in fixture-declaration order, one per
    // line. (Real clients would also accept a single comma-joined
    // line; v0 picks one-line-per-date for stable snapshots.)
    assert!(
        body.contains("EXDATE:20260315T170000Z"),
        "missing first exdate: {body}"
    );
    assert!(
        body.contains("EXDATE:20260715T170000Z"),
        "missing second exdate: {body}"
    );
}

#[tokio::test]
async fn caldav_single_instance_event_omits_rrule_and_exdate() {
    let (status, body) = send_with(
        recurrence_router(),
        "GET",
        "/calendars/account-1/cal-work/ev-single.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("RRULE"),
        "single instance leaked RRULE: {body}"
    );
    assert!(
        !body.contains("EXDATE"),
        "single instance leaked EXDATE: {body}"
    );
}

#[tokio::test]
async fn caldav_put_round_trips_rrule_and_exdate() {
    // Author a new event with recurrence via PUT; assert the
    // follow-up GET surfaces the same RRULE + EXDATE bytes.
    let app = recurrence_router();
    let ical = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//test//mock//EN\r\n\
BEGIN:VEVENT\r\n\
UID:ev-new\r\n\
SUMMARY:Authored via PUT\r\n\
DTSTART:20260401T140000Z\r\n\
DTEND:20260401T150000Z\r\n\
RRULE:FREQ=WEEKLY;BYDAY=TU;COUNT=4\r\n\
EXDATE:20260415T140000Z\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
    let req = Request::builder()
        .method("PUT")
        .uri("/calendars/account-1/cal-work/ev-new.ics")
        .header(header::HOST, "127.0.0.1:0")
        .header(header::CONTENT_TYPE, "text/calendar")
        .body(Body::from(ical.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Round-trip GET.
    let (status, body) = send_with(
        app,
        "GET",
        "/calendars/account-1/cal-work/ev-new.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("RRULE:FREQ=WEEKLY;BYDAY=TU;COUNT=4"));
    assert!(body.contains("EXDATE:20260415T140000Z"));
}

#[tokio::test]
async fn fixture_email_alarms_serve_custom_fields_and_keep_legacy_defaults() {
    let lua = r#"
        fixture { name = "custom alarm" }
        account { id = "owner", name = "owner@example.test" }
        calendar { id = "work", name = "Work" }
        event {
            id = "ev", calendar_id = "work", subject = "Meeting",
            start = "2026-06-02T09:00:00Z", ["end"] = "2026-06-02T10:00:00Z",
            reminders = {{
                trigger = "-PT15M", action = "email",
                email = {
                    recipients = {"ops%team@example.test", "watch@example.test"},
                    subject = "Ops, review", body = "First; line\nSecond line"
                }
            }}
        }
    "#;
    let fix = saehrimnir::lua::load_source(lua, "custom alarm").unwrap();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
    let uri = "/calendars/owner/work/ev.ics";
    let (status, body) = send_with(app.clone(), "GET", uri, None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(concat!(
            "BEGIN:VALARM\r\nACTION:email\r\n",
            "DESCRIPTION:First\\; line\\nSecond line\r\nSUMMARY:Ops\\, review\r\n",
            "ATTENDEE:mailto:ops%25team@example.test\r\nATTENDEE:mailto:watch@example.test\r\n",
            "TRIGGER:-PT15M\r\nEND:VALARM\r\n",
        )),
        "{body}"
    );
    let (status, _) = send_with(app.clone(), "PUT", uri, None, &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, echoed) = send_with(app, "GET", uri, None, "").await;
    assert_eq!(echoed, body);

    let fix = fixture::load(std::path::Path::new("fixtures/calendar-pull-small.toml")).unwrap();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
    let (_, body) = send_with(
        app,
        "GET",
        "/calendars/account-1/cal-work/ev-reminders.ics",
        None,
        "",
    )
    .await;
    assert!(
        body.contains(concat!(
            "ACTION:EMAIL\r\nDESCRIPTION:Reminder\r\nSUMMARY:Reminder\r\n",
            "ATTENDEE:mailto:test@example.com\r\nTRIGGER;RELATED=END:-PT5M\r\n"
        )),
        "{body}"
    );
}

/// A zoned event survives the GET -> edit -> PUT round trip a CalDAV
/// client makes (patch the served body, PUT it back): the
/// TZID wall clock is read in its zone, not as UTC digits, the zone is
/// kept, and so are the alarms and the zoned exclusions.
#[tokio::test]
async fn caldav_zoned_event_round_trips_through_put() {
    let app = recurrence_router();
    let ical = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VTIMEZONE\r\n\
TZID:Europe/Oslo\r\n\
END:VTIMEZONE\r\n\
BEGIN:VEVENT\r\n\
UID:ev-oslo\r\n\
SUMMARY:Planning\r\n\
DTSTART;TZID=Europe/Oslo:20260302T090000\r\n\
DTEND;TZID=Europe/Oslo:20260302T100000\r\n\
RRULE:FREQ=WEEKLY;UNTIL=20260427T070000Z\r\n\
EXDATE;TZID=Europe/Oslo:20260330T090000\r\n\
BEGIN:VALARM\r\n\
ACTION:DISPLAY\r\n\
DESCRIPTION:Reminder\r\n\
TRIGGER:-PT10M\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
    let put = |body: String| {
        Request::builder()
            .method("PUT")
            .uri("/calendars/account-1/cal-work/ev-oslo.ics")
            .body(Body::from(body))
            .unwrap()
    };
    let resp = app.clone().oneshot(put(ical.to_string())).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let get = || async {
        send_with(
            app.clone(),
            "GET",
            "/calendars/account-1/cal-work/ev-oslo.ics",
            None,
            "",
        )
        .await
    };
    let (_, served) = get().await;
    for line in [
        "DTSTART;TZID=Europe/Oslo:20260302T090000\r\n",
        "DTEND;TZID=Europe/Oslo:20260302T100000\r\n",
        // 09:00 CEST is 07:00Z.
        "EXDATE;TZID=Europe/Oslo:20260330T090000\r\n",
        "UNTIL=20260427T070000Z",
        "TRIGGER:-PT10M\r\n",
    ] {
        assert!(served.contains(line), "{line:?} missing: {served}");
    }
    // Edit the served bytes and PUT them back: nothing moves but the
    // summary, and the stored body is now exactly what was sent.
    let edited = served.replace("SUMMARY:Planning", "SUMMARY:Planning v2");
    let resp = app.clone().oneshot(put(edited.clone())).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(resp.headers().get("ETag").is_some());
    let (_, again) = get().await;
    assert_eq!(again, edited);
}

/// Each endpoint is spelled by its own written clock. On the Oslo
/// spring-forward night 02:30 (in the gap) and 03:30 are both 01:30Z,
/// so the event is zero-length: the served DTEND must stay 03:30, not
/// take the gap-written DTSTART clock just because the instants agree.
/// The stored instants alone cannot catch this - both clocks resolve to
/// the same one.
#[tokio::test]
async fn caldav_dtend_keeps_its_own_clock_beside_a_gap_start() {
    let app = recurrence_router();
    let ical = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-gap\r\nSUMMARY:Gap\r\n\
DTSTART;TZID=Europe/Oslo:20260329T023000\r\n\
DTEND;TZID=Europe/Oslo:20260329T033000\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/ev-gap.ics")
                .body(Body::from(ical))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let (_, served) = send_with(
        app,
        "GET",
        "/calendars/account-1/cal-work/ev-gap.ics",
        None,
        "",
    )
    .await;
    assert!(
        served.contains("DTSTART;TZID=Europe/Oslo:20260329T023000\r\n"),
        "{served}"
    );
    assert!(
        served.contains("DTEND;TZID=Europe/Oslo:20260329T033000\r\n"),
        "{served}"
    );
}

// ── Multi-account principal scoping ─────────────────────────────────

fn multi_account_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn multi_account_propfind_secondary_principal_returns_its_displayname() {
    let (status, body) = send_with(
        multi_account_router(),
        "PROPFIND",
        "/principals/account-secondary/",
        Some("0"),
        r#"<D:propfind xmlns:D="DAV:"><D:prop><D:displayname/></D:prop></D:propfind>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<D:displayname>secondary@example.com</D:displayname>"),
        "{body}"
    );
    assert!(!body.contains("primary@example.com"), "{body}");
}

#[tokio::test]
async fn multi_account_secondary_principal_lists_only_secondary_calendars() {
    // The fixture declares `cal-primary` (account-primary) and
    // `cal-secondary` (account-secondary). Pre-fix, every principal
    // url resolved to `account-1` regardless and the secondary
    // principal 404'd. Post-fix the URL-named account scopes the
    // PROPFIND listing.
    let (status, body) = send_with(
        multi_account_router(),
        "PROPFIND",
        "/calendars/account-secondary/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("/calendars/account-secondary/cal-secondary/"),
        "secondary's calendar missing: {body}"
    );
    assert!(
        !body.contains("/calendars/account-secondary/cal-primary/"),
        "primary's calendar leaked into secondary's listing: {body}"
    );

    // The primary principal still sees only its own calendars.
    let (_, primary_body) = send_with(
        multi_account_router(),
        "PROPFIND",
        "/calendars/account-primary/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert!(primary_body.contains("/calendars/account-primary/cal-primary/"));
    assert!(
        !primary_body.contains("cal-secondary"),
        "secondary leaked into primary: {primary_body}"
    );
}

#[tokio::test]
async fn multi_account_cross_principal_calendar_lookup_404s() {
    // Request the primary's calendar through the secondary's
    // principal URL. The path parses (both segments are valid) but
    // the calendar does not belong to the secondary, so 404.
    let (status, _) = send_with(
        multi_account_router(),
        "PROPFIND",
        "/calendars/account-secondary/cal-primary/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn multi_account_secondary_principal_get_event_works() {
    // The secondary principal can fetch its own event.
    let (status, body) = send_with(
        multi_account_router(),
        "GET",
        "/calendars/account-secondary/cal-secondary/ev-secondary-001.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("UID:ev-secondary-001"));
    assert!(body.contains("SUMMARY:Secondary review"));
}

#[tokio::test]
async fn multi_account_propfind_unknown_principal_returns_404() {
    let (status, _) = send_with(
        multi_account_router(),
        "PROPFIND",
        "/principals/account-bogus/",
        Some("0"),
        PROPFIND_PRINCIPAL,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn options_advertises_mkcalendar_verb() {
    let resp = router()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let allow = resp.headers().get("Allow").unwrap().to_str().unwrap();
    assert!(
        allow.contains("MKCALENDAR"),
        "Allow missing MKCALENDAR: {allow}"
    );
}

#[tokio::test]
async fn mkcalendar_creates_a_new_calendar_collection() {
    let app = router();
    // Body uses Apple namespace for calendar-color the same way
    // real clients do.
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"
              xmlns:IC="http://apple.com/ns/ical/">
  <D:set>
    <D:prop>
      <D:displayname>Holidays</D:displayname>
      <IC:calendar-color>lightOrange</IC:calendar-color>
    </D:prop>
  </D:set>
</C:mkcalendar>"#;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("MKCALENDAR")
                .uri("/calendars/account-1/cal-holidays/")
                .header(header::HOST, "127.0.0.1:0")
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // The new calendar appears in the depth=1 PROPFIND listing
    // with its displayname and calendar-color round-tripped.
    let (status, listing) = send_with(
        app,
        "PROPFIND",
        "/calendars/account-1/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        listing.contains("/calendars/account-1/cal-holidays/"),
        "MKCALENDAR result missing from listing: {listing}"
    );
    assert!(
        listing.contains("<D:displayname>Holidays</D:displayname>"),
        "displayname not propagated: {listing}"
    );
    assert!(
        listing.contains("<IC:calendar-color>lightOrange</IC:calendar-color>"),
        "calendar-color not propagated: {listing}"
    );
}

#[tokio::test]
async fn mkcalendar_on_existing_calendar_returns_405() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:set>
    <D:prop>
      <D:displayname>Duplicate</D:displayname>
    </D:prop>
  </D:set>
</C:mkcalendar>"#;
    let resp = router()
        .oneshot(
            Request::builder()
                .method("MKCALENDAR")
                .uri("/calendars/account-1/cal-work/")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn mkcalendar_under_unknown_principal_returns_404() {
    let body =
        "<C:mkcalendar xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"></C:mkcalendar>";
    let resp = router()
        .oneshot(
            Request::builder()
                .method("MKCALENDAR")
                .uri("/calendars/account-nobody/whatever/")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mkcalendar_visible_through_jmap_calendar_changes() {
    // Same fixture handle for caldav + jmap. MKCALENDAR records a
    // calendar_created transition; the next JMAP Calendar/changes
    // call against the principal's account returns the new id.
    use saehrimnir::routes;
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    // Pre-mutation every account's state is the bare seed, so the
    // primary's token is the right sinceState for the principal's
    // Calendar/changes call regardless of which account it resolves to.
    let seed_state = fix.primary_state().to_string();
    let handles = SharedHandles::for_test(fix);
    let caldav_app = caldav::router(caldav::AppState {
        shared: handles.clone(),
    });
    let jmap_app = routes::router(routes::AppState::for_test(handles));

    // MKCALENDAR through CalDAV.
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:set><D:prop><D:displayname>Fresh</D:displayname></D:prop></D:set>
</C:mkcalendar>"#;
    let resp = caldav_app
        .oneshot(
            Request::builder()
                .method("MKCALENDAR")
                .uri("/calendars/account-1/cal-fresh/")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // JMAP Calendar/changes since the post-load seed: the new id
    // appears in `created`.
    let req = serde_json::json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:calendars"
        ],
        "methodCalls": [[
            "Calendar/changes",
            { "accountId": "account-1", "sinceState": seed_state },
            "c0"
        ]],
    });
    let resp = jmap_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["created"],
        serde_json::json!(["cal-fresh"]),
        "JMAP Calendar/changes did not see MKCALENDAR write: {body}"
    );
}

#[tokio::test]
async fn multi_account_put_under_secondary_principal_binds_event_to_secondary() {
    // PUT on /calendars/account-secondary/cal-secondary/ev-new.ics
    // creates an event whose account_id is account-secondary, not
    // primary. Verifies via a follow-up GET that the resource is
    // reachable through the secondary's URL.
    let app = multi_account_router();
    let body = "BEGIN:VCALENDAR\r\n\
                VERSION:2.0\r\n\
                BEGIN:VEVENT\r\n\
                UID:ev-secondary-new\r\n\
                SUMMARY:Authored on secondary\r\n\
                DTSTART:20260301T100000Z\r\n\
                DTEND:20260301T110000Z\r\n\
                END:VEVENT\r\n\
                END:VCALENDAR\r\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-secondary/cal-secondary/ev-secondary-new.ics")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // The same event 404s under the primary's principal URL even
    // though the calendar segment is different (path parses but the
    // calendar isn't in primary's account).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-primary/cal-secondary/ev-secondary-new.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Reachable through the secondary's URL.
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/account-secondary/cal-secondary/ev-secondary-new.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ── RSVP / scheduling (RFC 6638 slice) ──────────────────────────────

const PROPFIND_ACCOUNT: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <C:calendar-home-set/>
    <C:calendar-user-address-set/>
    <C:schedule-outbox-URL/>
  </D:prop>
</D:propfind>"#;

fn rsvp_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-rsvp-small.toml")).unwrap();
    caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)))
}

fn rsvp_router_with_log(log: saehrimnir::request_log::RequestLog) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-rsvp-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix).with_request_log(log);
    caldav::router(caldav::AppState { shared })
}

/// The client discovers the principal, then requests the calendar home and
/// both scheduling properties in one Depth 0 principal PROPFIND.
#[tokio::test]
async fn scheduling_discovery_walk_returns_home_address_and_outbox() {
    let app = rsvp_router();
    let (status, body) = send_with(
        app.clone(),
        "PROPFIND",
        "/.well-known/caldav",
        Some("0"),
        PROPFIND_PRINCIPAL,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<D:href>/principals/self/</D:href>"),
        "{body}"
    );

    let (status, body) = send_with(
        app,
        "PROPFIND",
        "/principals/self/",
        Some("0"),
        PROPFIND_ACCOUNT,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<C:calendar-home-set><D:href>/calendars/self/</D:href>"),
        "{body}"
    );
    assert!(
        body.contains("<C:calendar-user-address-set><D:href>mailto:self@example.test</D:href>"),
        "{body}"
    );
    assert!(
        body.contains("<C:schedule-outbox-URL><D:href>/calendars/self/outbox/</D:href>"),
        "{body}"
    );
}

const PROPFIND_CALENDAR_USER_ADDRESS_ONLY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <C:calendar-user-address-set/>
  </D:prop>
</D:propfind>"#;

const PROPFIND_SCHEDULE_OUTBOX_ONLY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <C:schedule-outbox-URL/>
  </D:prop>
</D:propfind>"#;

/// Principal PROPFIND selects each scheduling property independently.
#[tokio::test]
async fn principal_propfind_serves_only_requested_scheduling_props() {
    let (status, body) = send_with(
        rsvp_router(),
        "PROPFIND",
        "/principals/self/",
        Some("0"),
        PROPFIND_CALENDAR_USER_ADDRESS_ONLY,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<C:calendar-user-address-set><D:href>mailto:self@example.test</D:href>"),
        "single-prop address PROPFIND: {body}"
    );
    // An empty element would parse to an empty href, which
    // reads as absent.
    assert!(
        !body.contains("<C:calendar-user-address-set/>"),
        "address-set came back empty: {body}"
    );
    assert!(
        !body.contains("schedule-outbox-URL"),
        "props are gated per request, not dumped wholesale: {body}"
    );

    let (status, body) = send_with(
        rsvp_router(),
        "PROPFIND",
        "/principals/self/",
        Some("0"),
        PROPFIND_SCHEDULE_OUTBOX_ONLY,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<C:schedule-outbox-URL><D:href>/calendars/self/outbox/</D:href>"),
        "single-prop outbox PROPFIND: {body}"
    );
    assert!(
        !body.contains("calendar-user-address-set"),
        "props are gated per request, not dumped wholesale: {body}"
    );
}

fn no_scheduling_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-no-scheduling.toml")).unwrap();
    caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Disabled scheduling leaves the calendar home and events discoverable.
/// An address from Basic credentials still needs an advertised outbox.
#[tokio::test]
async fn scheduling_can_be_switched_off_per_fixture() {
    let app = no_scheduling_router();
    let (status, body) = send_with(
        app.clone(),
        "PROPFIND",
        "/.well-known/caldav",
        Some("0"),
        PROPFIND_PRINCIPAL,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<D:href>/principals/self/</D:href>"),
        "{body}"
    );

    let (status, body) = send_with(
        app.clone(),
        "PROPFIND",
        "/principals/self/",
        Some("0"),
        PROPFIND_ACCOUNT,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains("<C:calendar-home-set><D:href>/calendars/self/</D:href>"),
        "{body}"
    );
    let (found, missing) = body.split_once("</D:propstat>").unwrap();
    assert!(!found.contains("calendar-user-address-set"), "{body}");
    assert!(!found.contains("schedule-outbox-URL"), "{body}");
    assert!(missing.contains("calendar-user-address-set"), "{body}");
    assert!(missing.contains("schedule-outbox-URL"), "{body}");
    assert!(missing.contains("404 Not Found"), "{body}");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/calendars/self/outbox/")
                .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
                .header("Originator", "mailto:self@example.test")
                .header("Recipient", "mailto:organizer@example.test")
                .body(Body::from("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/calendars/self/cal-1/ev-rsvp.ics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// The switch defaults ON, so every fixture authored before it existed
/// keeps advertising exactly what it did before. Pinned rather than
/// assumed: a default flip would silently turn the RSVP capability off
/// across every existing gate.
#[tokio::test]
async fn scheduling_defaults_on_for_fixtures_that_declare_no_caldav_block() {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-rsvp-small.toml")).unwrap();
    assert!(fix.caldav.scheduling);
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    assert!(fix.caldav.scheduling);
}

/// The default outbox replies with an empty 200 and logs the iTIP reply.
#[tokio::test]
async fn schedule_outbox_post_accepts_itip_reply_and_logs_it() {
    let log = saehrimnir::request_log::RequestLog::default();
    let app = rsvp_router_with_log(log.clone());
    let itip = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REPLY\r\nBEGIN:VEVENT\r\nUID:ev-rsvp\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:self@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/calendars/self/outbox/")
                .header(header::CONTENT_TYPE, "text/calendar; charset=utf-8")
                .header("Originator", "mailto:self@example.test")
                .header("Recipient", "mailto:organizer@example.test")
                .body(Body::from(itip))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.into_body().bytes().await.unwrap().is_empty());

    let snap = log.snapshot();
    let reply = snap
        .iter()
        .find(|e| e.detail["schedule_reply"] == true)
        .expect("schedule reply row recorded");
    assert_eq!(reply.detail["originator"], "mailto:self@example.test");
    assert_eq!(reply.detail["recipient"], "mailto:organizer@example.test");
    assert!(
        reply.detail["itip"]
            .as_str()
            .unwrap()
            .contains("METHOD:REPLY")
    );
}

#[tokio::test]
async fn schedule_outbox_serves_authored_recipient_results_verbatim() {
    let response = r#"<C:schedule-response xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:D="DAV:">
  <C:response>
    <C:recipient><D:href>mailto:other@example.test</D:href></C:recipient>
    <C:request-status>2.0;Success</C:request-status>
  </C:response>
  <C:response>
    <C:recipient><D:href>mailto:organizer@example.test</D:href></C:recipient>
    <C:request-status>5.1;Service unavailable</C:request-status>
  </C:response>
</C:schedule-response>"#;
    let source = format!(
        r#"fixture({{ name = "staged-outbox" }})
        account({{ id = "self", name = "self@example.test", is_personal = true }})
        caldav({{ schedule_response_xml = {response:?} }})"#
    );
    let fix = saehrimnir::lua::load_source(&source, "staged-outbox").unwrap();
    let log = saehrimnir::request_log::RequestLog::default();
    let shared = SharedHandles::for_test(fix).with_request_log(log.clone());
    let app = caldav::router(caldav::AppState { shared });
    let resp = app
        .oneshot(
            Request::post("/calendars/self/outbox/")
                .header("Recipient", "MAILTO:organizer@example.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "application/xml; charset=utf-8"
    );
    assert_eq!(resp.into_body().bytes().await.unwrap(), response);
    let requests = log.snapshot();
    let reply = requests
        .iter()
        .find(|e| e.detail["schedule_reply"] == true)
        .unwrap();
    assert_eq!(reply.detail["recipient"], "MAILTO:organizer@example.test");
}

/// CalDAV RSVP round trip: the ATTENDEE line carries PARTSTAT on read,
/// and a PUT with the self attendee's PARTSTAT patched durably updates
/// the stored status - a follow-up GET observes the change while the
/// other attendee's status is untouched.
#[tokio::test]
async fn caldav_rsvp_partstat_round_trip() {
    let app = rsvp_router();
    let uri = "/calendars/self/cal-1/ev-rsvp.ics";

    // Read: the ATTENDEE lines carry the authored PARTSTAT values.
    let (status, body) = send_with(app.clone(), "GET", uri, None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("PARTSTAT=NEEDS-ACTION:mailto:self@example.test"),
        "self PARTSTAT missing: {body}"
    );
    assert!(
        body.contains("PARTSTAT=DECLINED:mailto:other@example.test"),
        "other PARTSTAT missing: {body}"
    );

    // PUT the event back with the self attendee accepted (an RSVP
    // PUT patches only the self PARTSTAT).
    let put_body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-rsvp\r\nSUMMARY:Planning\r\nDTSTART:20260302T090000Z\r\nDTEND:20260302T100000Z\r\nORGANIZER;CN=Organizer:mailto:organizer@example.test\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:self@example.test\r\nATTENDEE;CN=Other;PARTSTAT=DECLINED:mailto:other@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let (status, _) = send_with(app.clone(), "PUT", uri, None, put_body).await;
    assert!(
        status == StatusCode::NO_CONTENT || status == StatusCode::CREATED,
        "PUT status: {status}"
    );

    // Follow-up GET observes self ACCEPTED, other still DECLINED.
    let (_, body) = send_with(app, "GET", uri, None, "").await;
    assert!(
        body.contains("PARTSTAT=ACCEPTED:mailto:self@example.test"),
        "self not accepted: {body}"
    );
    assert!(
        body.contains("PARTSTAT=DECLINED:mailto:other@example.test"),
        "other status disturbed: {body}"
    );
}

// ── Calendar-collection DELETE (unlist) + MKCALENDAR restore ────────

#[tokio::test]
async fn delete_calendar_collection_unlists_it_and_mkcalendar_restores_it() {
    // The B7c hide-then-reap instrument: a DELETE on a calendar-
    // collection path unlists the calendar so a later discovery
    // PROPFIND on the calendar-home-set no longer enumerates it;
    // MKCALENDAR on the same path restores it.
    let app = router();

    // Baseline: both fixture calendars enumerate under the home.
    let (status, before) = send_with(
        app.clone(),
        "PROPFIND",
        "/calendars/account-1/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(before.contains("/calendars/account-1/cal-work/"));
    assert!(before.contains("/calendars/account-1/cal-personal/"));

    // DELETE the calendar collection -> 204, plain (no If-Match).
    let (status, _) = send_with(
        app.clone(),
        "DELETE",
        "/calendars/account-1/cal-personal/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // The home listing no longer enumerates the unlisted calendar;
    // the sibling calendar is untouched.
    let (status, after) = send_with(
        app.clone(),
        "PROPFIND",
        "/calendars/account-1/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        !after.contains("/calendars/account-1/cal-personal/"),
        "unlisted calendar still enumerated: {after}"
    );
    assert!(
        after.contains("/calendars/account-1/cal-work/"),
        "sibling calendar disappeared: {after}"
    );

    // A PROPFIND directly on the unlisted calendar now 404s.
    let (status, _) = send_with(
        app.clone(),
        "PROPFIND",
        "/calendars/account-1/cal-personal/",
        Some("0"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // RESTORE: MKCALENDAR on the same path re-creates it (201), and a
    // subsequent PROPFIND lists it again - no dedicated restore verb
    // needed.
    let mk_body = r#"<?xml version="1.0" encoding="utf-8"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:set><D:prop><D:displayname>Personal</D:displayname></D:prop></D:set>
</C:mkcalendar>"#;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("MKCALENDAR")
                .uri("/calendars/account-1/cal-personal/")
                .header(header::HOST, "127.0.0.1:0")
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                .body(Body::from(mk_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let (status, restored) = send_with(
        app,
        "PROPFIND",
        "/calendars/account-1/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        restored.contains("/calendars/account-1/cal-personal/"),
        "restored calendar missing from listing: {restored}"
    );
}

#[tokio::test]
async fn delete_unknown_calendar_collection_returns_404() {
    let (status, _) = send(
        "DELETE",
        "/calendars/account-1/cal-does-not-exist/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_calendar_cross_principal_404s_and_leaves_it_listed() {
    // Deleting the primary's calendar through the secondary's
    // principal URL must 404 (same isolation the event delete
    // enforces) and must not unlist it from its real owner.
    let app = multi_account_router();
    let (status, _) = send_with(
        app.clone(),
        "DELETE",
        "/calendars/account-secondary/cal-primary/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The primary principal still lists its calendar - the cross-
    // principal DELETE was a no-op.
    let (_, body) = send_with(
        app,
        "PROPFIND",
        "/calendars/account-primary/",
        Some("1"),
        PROPFIND_CALENDARS,
    )
    .await;
    assert!(
        body.contains("/calendars/account-primary/cal-primary/"),
        "cross-principal DELETE wrongly unlisted the calendar: {body}"
    );
}

// ── RFC 6578 sync-collection ────────────────────────────────────────

/// A level-1 sync report requesting validators and content types.
fn sync_body(token: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<D:sync-collection xmlns:D="DAV:">
  <D:sync-token>{token}</D:sync-token>
  <D:sync-level>1</D:sync-level>
  <D:prop>
    <D:getetag/>
    <D:getcontenttype/>
  </D:prop>
</D:sync-collection>"#
    )
}

const PROPFIND_SYNC_TOKEN: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:"><D:prop><D:sync-token/></D:prop></D:propfind>"#;

/// The text of the multistatus-level (or propstat) `<D:sync-token>`.
fn sync_token_of(body: &str) -> String {
    let start = body
        .find("<D:sync-token>")
        .expect("body carries a sync-token")
        + 14;
    let end = start + body[start..].find("</D:sync-token>").unwrap();
    body[start..end].to_string()
}

async fn sync(app: &saehrimnir::web::Router, cal: &str, token: &str) -> (StatusCode, String) {
    send_with(
        app.clone(),
        "REPORT",
        &format!("/calendars/account-1/{cal}/"),
        Some("0"),
        &sync_body(token),
    )
    .await
}

async fn propfind_token(app: &saehrimnir::web::Router, cal: &str) -> String {
    let (status, body) = send_with(
        app.clone(),
        "PROPFIND",
        &format!("/calendars/account-1/{cal}/"),
        Some("0"),
        PROPFIND_SYNC_TOKEN,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    sync_token_of(&body)
}

/// The full cursor lifecycle: a token from the calendar
/// PROPFIND, an initial sync, a no-change poll, then creates, updates,
/// deletes and a MOVE reported as 200 rows and status-only 404s.
#[tokio::test]
async fn sync_collection_reports_the_changes_since_the_token() {
    let (app, _handle) = shared_router();
    let token0 = propfind_token(&app, "cal-work").await;
    let personal0 = propfind_token(&app, "cal-personal").await;
    assert!(
        token0.starts_with("urn:saehrimnir:caldav-sync:"),
        "{token0}"
    );

    // The calendar listing carries the same token.
    let (_, listing) = send_with(
        app.clone(),
        "PROPFIND",
        "/calendars/account-1/",
        Some("1"),
        r#"<D:propfind xmlns:D="DAV:"><D:prop><D:sync-token/><D:supported-report-set/></D:prop></D:propfind>"#,
    )
    .await;
    assert!(listing.contains(&token0), "{listing}");
    assert!(listing.contains("<D:sync-collection/>"), "{listing}");

    // Initial sync: every member, with the requested props.
    let (status, body) = sync(&app, "cal-work", "").await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    assert!(
        body.contains("/calendars/account-1/cal-work/ev-001.ics"),
        "{body}"
    );
    assert!(
        body.contains("/calendars/account-1/cal-work/ev-002.ics"),
        "{body}"
    );
    assert!(body.contains("<D:getcontenttype>text/calendar"), "{body}");
    assert!(!body.contains("calendar-data"), "unrequested data: {body}");
    assert_eq!(sync_token_of(&body), token0);

    // Nothing changed: a token-only 207 naming the same position.
    let (status, body) = sync(&app, "cal-work", &token0).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(!body.contains("<D:response>"), "{body}");
    assert_eq!(sync_token_of(&body), token0);

    // Create one, update one, delete one, move one out.
    let new_ical = EV_001_ICAL.replace("ev-001", "ev-new");
    assert_eq!(
        call_with(
            &app,
            "PUT",
            "/calendars/account-1/cal-work/ev-new.ics",
            &[],
            &new_ical
        )
        .await,
        StatusCode::CREATED
    );
    let (status, _) = send_with(
        app.clone(),
        "DELETE",
        "/calendars/account-1/cal-work/ev-002.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        call_with(
            &app,
            "MOVE",
            "/calendars/account-1/cal-work/ev-001.ics",
            &[(
                "Destination",
                "http://127.0.0.1:8080/calendars/account-1/cal-personal/ev-001.ics"
            )],
            "",
        )
        .await,
        StatusCode::CREATED
    );

    let (status, body) = sync(&app, "cal-work", &token0).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    let token1 = sync_token_of(&body);
    assert_ne!(token1, token0);
    let row = |id: &str| {
        let href = format!("<D:href>/calendars/account-1/cal-work/{id}.ics</D:href>");
        let start = body
            .find(&href)
            .unwrap_or_else(|| panic!("{id} missing: {body}"));
        let end = start + body[start..].find("</D:response>").unwrap();
        body[start..end].to_string()
    };
    assert!(row("ev-new").contains("<D:getetag>"), "{body}");
    assert!(row("ev-002").contains("HTTP/1.1 404 Not Found"), "{body}");
    assert!(
        row("ev-001").contains("HTTP/1.1 404 Not Found"),
        "moved out: {body}"
    );

    // The calendar it moved into reports it created.
    let (_, body) = sync(&app, "cal-personal", &personal0).await;
    assert!(
        body.contains("/calendars/account-1/cal-personal/ev-001.ics</D:href><D:propstat>"),
        "{body}"
    );

    // Caught up.
    let (_, body) = sync(&app, "cal-work", &token1).await;
    assert!(!body.contains("<D:response>"), "{body}");
}

/// A token is bound to its collection and its reset epoch; a malformed,
/// foreign or rewound one is the RFC 6578 403 a client reads as an
/// invalid cursor (it rebuilds the calendar instead of failing).
#[tokio::test]
async fn sync_collection_refuses_a_token_from_another_collection_or_epoch() {
    let (app, handle) = shared_router();
    let work = propfind_token(&app, "cal-work").await;
    let personal = propfind_token(&app, "cal-personal").await;
    for bad in [
        personal.as_str(),
        "garbage",
        "urn:saehrimnir:caldav-sync:a:b:0:c",
    ] {
        let (status, body) = sync(&app, "cal-work", bad).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{bad}: {body}");
        assert!(body.contains("<D:valid-sync-token/>"), "{body}");
    }
    let (status, _) = sync(&app, "cal-work", &work).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);

    handle.write().unwrap().reset_epoch += 1;
    let (status, body) = sync(&app, "cal-work", &work).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "pre-reset token accepted: {body}"
    );
}

#[tokio::test]
async fn sync_collection_request_shape_is_checked() {
    let (app, _handle) = shared_router();
    let (status, _) = send_with(
        app.clone(),
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        &sync_body(""),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "Depth 1");

    // A limit smaller than the result refuses the whole report.
    let limited = sync_body("").replace(
        "<D:prop>",
        "<D:limit><D:nresults>1</D:nresults></D:limit><D:prop>",
    );
    let (status, body) = send_with(
        app.clone(),
        "REPORT",
        "/calendars/account-1/cal-work/",
        None,
        &limited,
    )
    .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    assert!(body.contains("number-of-matches-within-limits"), "{body}");

    let (status, _) = send_with(
        app.clone(),
        "REPORT",
        "/calendars/account-1/cal-work/",
        None,
        "<D:sync-collection xmlns:D=\"DAV:\"><D:sync-level>1</D:sync-level><D:prop/></D:sync-collection>",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no sync-token");

    let (status, _) = send_with(
        app.clone(),
        "REPORT",
        "/calendars/account-1/cal-work/",
        None,
        "<a",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "malformed body");

    // An element where the token's text belongs is not an empty token
    // (which would silently start a full initial sync), and a second
    // prop is not read as the first.
    for body in [
        sync_body("").replace(
            "<D:sync-token></D:sync-token>",
            "<D:sync-token><D:bogus/></D:sync-token>",
        ),
        sync_body("").replace(
            "</D:sync-collection>",
            "<D:prop><D:getetag/></D:prop></D:sync-collection>",
        ),
    ] {
        let (status, response) = send_with(
            app.clone(),
            "REPORT",
            "/calendars/account-1/cal-work/",
            Some("0"),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
    }
}

/// A calendar staging the empty-pull guard stays on the tokenless
/// snapshot path: no token is advertised and the report is refused.
#[tokio::test]
async fn empty_report_calendar_advertises_no_sync_token() {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-pull-small.toml")).unwrap();
    let empty_cal = fix
        .calendars
        .iter()
        .find(|c| c.caldav_empty_report)
        .expect("fixture stages an empty-report calendar")
        .clone();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fix)));
    let url = format!("/calendars/{}/{}/", empty_cal.account_id, empty_cal.id);
    let (status, body) = send_with(
        app.clone(),
        "PROPFIND",
        &url,
        Some("0"),
        PROPFIND_SYNC_TOKEN,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(!body.contains("<D:sync-token>"), "{body}");
    assert!(body.contains("404 Not Found"), "{body}");
    let (status, body) = send_with(app, "REPORT", &url, Some("0"), &sync_body("")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("<D:supported-report/>"), "{body}");
}

/// Deleting a calendar keeps its events and MKCALENDAR restores them,
/// so a token issued before the delete stays valid: the walk reports
/// exactly what changed while the calendar was unlisted.
#[tokio::test]
async fn sync_token_survives_a_calendar_delete_and_restore() {
    let (app, handle) = shared_router();
    let token = propfind_token(&app, "cal-work").await;
    let (status, _) = send_with(
        app.clone(),
        "DELETE",
        "/calendars/account-1/cal-work/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // While unlisted, its events are not resources.
    let (status, _) = send_with(
        app.clone(),
        "GET",
        "/calendars/account-1/cal-work/ev-001.ics",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A change lands on a retained event during the gap.
    {
        let mut fix = handle.write().unwrap();
        let idx = fix.events.iter().position(|e| e.id == "ev-002").unwrap();
        fix.mutate(|f| {
            f.events.remove(idx);
            fixture::MutationDiff {
                event_destroyed: vec!["ev-002".into()],
                event_destroyed_parents: vec!["cal-work".into()],
                ..Default::default()
            }
        });
    }
    let (status, _) = send_with(
        app.clone(),
        "MKCALENDAR",
        "/calendars/account-1/cal-work/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = sync(&app, "cal-work", &token).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    assert!(
        body.contains(
            "<D:href>/calendars/account-1/cal-work/ev-002.ics</D:href><D:status>HTTP/1.1 404"
        ),
        "{body}"
    );
    assert!(
        !body.contains("ev-001"),
        "unchanged member reported: {body}"
    );
}

/// A deleted calendar's id stays its owner's: another principal cannot
/// create a collection over someone else's retained events.
#[tokio::test]
async fn mkcalendar_cannot_take_another_principals_deleted_calendar_id() {
    let app = multi_account_router();
    let (status, _) = send_with(
        app.clone(),
        "DELETE",
        "/calendars/account-primary/cal-primary/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send_with(
        app.clone(),
        "MKCALENDAR",
        "/calendars/account-secondary/cal-primary/",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send_with(
        app,
        "MKCALENDAR",
        "/calendars/account-primary/cal-primary/",
        None,
        "",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the owner can still restore it"
    );
}

// ── calendar-query text-match / prop-filter ─────────────────────────

/// An event-search REPORT requesting href metadata.
fn text_query(property: &str, needle: &str, extra: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:resourcetype/><D:getetag/></D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="VEVENT">
        <C:prop-filter name="{property}">
          <C:text-match collation="i;unicode-casemap"{extra}>{needle}</C:text-match>
        </C:prop-filter>
      </C:comp-filter>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#
    )
}

async fn query_hits(app: saehrimnir::web::Router, body: &str) -> (StatusCode, Vec<String>) {
    let (status, response) = send_with(
        app,
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        body,
    )
    .await;
    let mut hits: Vec<String> = ["ev-001", "ev-002"]
        .into_iter()
        .filter(|id| response.contains(&format!("{id}.ics")))
        .map(str::to_string)
        .collect();
    hits.sort();
    (status, hits)
}

/// The four legs of an event search, each filtering on its own
/// property with a case fold and requesting href metadata.
#[tokio::test]
async fn calendar_query_text_match_filters_each_property() {
    for (property, needle, want) in [
        ("SUMMARY", "QUARTERLY", vec!["ev-002"]),
        ("DESCRIPTION", "agenda in", vec!["ev-001"]),
        ("LOCATION", "room a", vec!["ev-001"]),
        ("ATTENDEE", "carol@", vec!["ev-001"]),
        ("SUMMARY", "nothing like it", vec![]),
    ] {
        let (status, hits) = query_hits(router(), &text_query(property, needle, "")).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert_eq!(hits, want, "{property} ~ {needle}");
    }
    let (status, response) = send(
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        &text_query("SUMMARY", "standup", ""),
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(response.contains("<D:resourcetype/>"), "{response}");
    assert!(response.contains("</D:getetag>"), "{response}");
    assert!(!response.contains("404 Not Found"), "{response}");
    assert!(!response.contains("calendar-data"), "{response}");
}

#[tokio::test]
async fn calendar_query_negation_and_definedness() {
    let (_, hits) = query_hits(
        router(),
        &text_query("SUMMARY", "standup", r#" negate-condition="yes""#),
    )
    .await;
    assert_eq!(hits, vec!["ev-002"]);
    // ev-002 has no LOCATION: a text-match fails on an absent property
    // under either polarity.
    let (_, hits) = query_hits(
        router(),
        &text_query("LOCATION", "zzz", r#" negate-condition="yes""#),
    )
    .await;
    assert_eq!(hits, vec!["ev-001"]);
    let not_defined = r#"<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
    <C:prop-filter name="LOCATION"><C:is-not-defined/></C:prop-filter>
  </C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#;
    let (_, hits) = query_hits(router(), not_defined).await;
    assert_eq!(hits, vec!["ev-002"]);
    let todo = not_defined.replace(r#"name="VEVENT""#, r#"name="VTODO""#);
    let (status, hits) = query_hits(router(), &todo).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(hits.is_empty(), "a VTODO filter matched events: {hits:?}");
}

/// An unknown collation and an unmodelled filter shape are refused with
/// the condition a client falls back on, never answered unfiltered.
#[tokio::test]
async fn calendar_query_refuses_what_it_cannot_evaluate() {
    let body = text_query("SUMMARY", "x", "").replace("i;unicode-casemap", "i;klingon");
    let (status, response) =
        send("REPORT", "/calendars/account-1/cal-work/", Some("1"), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(response.contains("<C:supported-collation/>"), "{response}");

    let body = text_query("ATTENDEE", "x", "").replace(
        r#"<C:text-match collation="i;unicode-casemap">x</C:text-match>"#,
        r#"<C:param-filter name="PARTSTAT"><C:text-match>ACCEPTED</C:text-match></C:param-filter>"#,
    );
    let (status, response) =
        send("REPORT", "/calendars/account-1/cal-work/", Some("1"), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(response.contains("<C:supported-filter/>"), "{response}");

    // A condition on the VCALENDAR itself is not modelled either; it
    // used to be skipped, answering every member.
    let body = r#"<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR">
    <C:prop-filter name="PRODID"><C:text-match>nope</C:text-match></C:prop-filter>
  </C:comp-filter></C:filter>
</C:calendar-query>"#;
    let (status, _) = send("REPORT", "/calendars/account-1/cal-work/", Some("1"), body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Out of grammar: two text-matches in one prop-filter.
    let body = text_query("SUMMARY", "a", "").replace(
        "</C:prop-filter>",
        "<C:text-match>b</C:text-match></C:prop-filter>",
    );
    let (status, _) = send("REPORT", "/calendars/account-1/cal-work/", Some("1"), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A quoted attendee parameter holding a colon (`CN="Ops: Europe"`)
/// used to split the content line at that colon, so the PUT stored the
/// tail of the name as the address. Read and searched as sent now.
#[tokio::test]
async fn quoted_parameter_colons_do_not_split_the_content_line() {
    let (app, _handle) = shared_router();
    let ical = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-raw\r\nSUMMARY:Raw\r\nDTSTART:20260601T120000Z\r\nDTEND:20260601T130000Z\r\nATTENDEE;CN=\"Ops: Europe\";PARTSTAT=ACCEPTED:mailto:ops@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    assert_eq!(
        call_with(
            &app,
            "PUT",
            "/calendars/account-1/cal-work/ev-raw.ics",
            &[],
            ical
        )
        .await,
        StatusCode::CREATED
    );
    let (_, served) = send_with(
        app.clone(),
        "GET",
        "/calendars/account-1/cal-work/ev-raw.ics",
        None,
        "",
    )
    .await;
    assert!(
        served
            .contains("ATTENDEE;CN=\"Ops: Europe\";PARTSTAT=ACCEPTED:mailto:ops@example.test\r\n"),
        "{served}"
    );
    let (_, response) = send_with(
        app,
        "REPORT",
        "/calendars/account-1/cal-work/",
        Some("1"),
        &text_query("ATTENDEE", "ops@example", ""),
    )
    .await;
    assert!(response.contains("ev-raw.ics"), "{response}");
}

#[tokio::test]
async fn detached_put_keeps_inherited_fields_and_replaces_the_resource() {
    let app = recurrence_router();
    let uri = "/calendars/account-1/cal-work/ev-detached.ics";
    let master = concat!(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ev-detached\r\n",
        "SUMMARY:Inherited\r\nDESCRIPTION:Master text\r\nLOCATION:Office\r\n",
        "DTSTART;TZID=Europe/Oslo:20260322T023000\r\n",
        "DTEND;TZID=Europe/Oslo:20260322T043000\r\n",
        "RRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\n",
    );
    let detached = concat!(
        "BEGIN:VEVENT\r\nUID:ev-detached\r\n",
        "RECURRENCE-ID;TZID=Europe/Oslo:20260329T023000\r\n",
        "SUMMARY:Inherited\r\n",
        "DTSTART;TZID=Europe/Oslo:20260329T060000\r\n",
        "DTEND;TZID=Europe/Oslo:20260329T080000\r\nEND:VEVENT\r\n",
    );
    let body = format!("{master}{detached}END:VCALENDAR\r\n");
    let (status, error) = send_with(app.clone(), "PUT", uri, None, &body).await;
    assert_eq!(status, StatusCode::CREATED, "{error}");

    let (_, rendered) = send_with(app.clone(), "GET", uri, None, "").await;
    let patch = rendered.replacen("SUMMARY:Inherited", "SUMMARY:New title", 1);
    let (status, error) = send_with(app.clone(), "PUT", uri, None, &patch).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{error}");
    let (_, rendered) = send_with(app.clone(), "GET", uri, None, "").await;
    assert_eq!(rendered.matches("SUMMARY:New title").count(), 2);
    assert_eq!(rendered.matches("DESCRIPTION:Master text").count(), 1);
    assert_eq!(rendered.matches("LOCATION:Office").count(), 1);
    assert!(rendered.contains("DTSTART;TZID=Europe/Oslo:20260329T060000"));

    let duplicate = detached.replace(
        "RECURRENCE-ID;TZID=Europe/Oslo:20260329T023000",
        "RECURRENCE-ID:20260329T013000Z",
    );
    for invalid in [
        format!("BEGIN:VCALENDAR\r\n{detached}END:VCALENDAR\r\n"),
        format!("{master}{detached}{duplicate}END:VCALENDAR\r\n"),
        body.replace("RECURRENCE-ID;", "RECURRENCE-ID;RANGE=THISANDFUTURE;"),
    ] {
        let (status, error) = send_with(app.clone(), "PUT", uri, None, &invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    }

    let master_only = format!("{master}END:VCALENDAR\r\n");
    let (status, error) = send_with(app.clone(), "PUT", uri, None, &master_only).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{error}");
    let (_, rendered) = send_with(app, "GET", uri, None, "").await;
    assert!(!rendered.contains("RECURRENCE-ID"));
}

#[tokio::test]
async fn caldav_cross_zone_fold_end_survives_reads_move_and_echo() {
    let (app, _) = shared_router();
    let calendar = "/calendars/account-1/cal-work/";
    let uri = "/calendars/account-1/cal-work/ev-fold.ics";
    let destination = "/calendars/account-1/cal-personal/ev-fold.ics";
    let end = "DTEND;TZID=Atlantic/Reykjavik:20261025T011500";
    let input = format!(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ev-fold\r\nSUMMARY:Fold\r\n\
         DTSTART;TZID=Europe/Oslo:20261025T024500\r\n{end}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let (status, error) = send_with(app.clone(), "PUT", uri, None, &input).await;
    assert_eq!(status, StatusCode::CREATED, "{error}");
    let (status, served) = send_with(app.clone(), "GET", uri, None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(served.contains(end), "{served}");

    let multiget = format!(
        r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
        <D:prop><C:calendar-data/></D:prop><D:href>{uri}</D:href></C:calendar-multiget>"#
    );
    let range = r#"<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
        <D:prop><C:calendar-data/></D:prop><C:filter><C:comp-filter name="VCALENDAR">
        <C:comp-filter name="VEVENT">
        <C:time-range start="20261025T010000Z" end="20261025T011000Z"/>
        </C:comp-filter></C:comp-filter></C:filter></C:calendar-query>"#;
    for report in [&multiget, range] {
        let (status, result) = send_with(app.clone(), "REPORT", calendar, Some("1"), report).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert!(result.contains(end), "{result}");
    }

    assert_eq!(
        call_with(&app, "MOVE", uri, &[("Destination", destination)], "").await,
        StatusCode::CREATED
    );
    let (status, moved) = send_with(app.clone(), "GET", destination, None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved, served);
    let edited = moved.replace("SUMMARY:Fold", "SUMMARY:Edited");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(destination)
                .body(Body::from(edited.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let validator = &response.headers()[header::ETAG];
    assert!(validator.to_str().unwrap().starts_with('"'));
    assert_eq!(
        send_with(app, "GET", destination, None, "").await,
        (StatusCode::OK, edited)
    );
}

#[tokio::test]
async fn caldav_detached_equal_instant_end_can_change_its_spelling() {
    let app = recurrence_router();
    let uri = "/calendars/account-1/cal-work/ev-fold-edit.ics";
    let original_end = "DTEND;TZID=Atlantic/Reykjavik:20261025T011500";
    let input = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ev-fold-edit\r\nSUMMARY:Fold\r\n\
         DTSTART;TZID=Europe/Oslo:20261018T024500\r\n\
         DTEND;TZID=Europe/Oslo:20261018T034500\r\nRRULE:FREQ=WEEKLY;COUNT=2\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:ev-fold-edit\r\nSUMMARY:Fold\r\n\
         RECURRENCE-ID;TZID=Europe/Oslo:20261025T024500\r\n\
         DTSTART;TZID=Europe/Oslo:20261025T024500\r\nDTEND;TZID=Greenwich Standard Time:20261025T011500\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let (status, error) = send_with(app.clone(), "PUT", uri, None, input).await;
    assert_eq!(status, StatusCode::CREATED, "{error}");
    let (_, served) = send_with(app.clone(), "GET", uri, None, "").await;
    assert!(served.contains(original_end), "{served}");

    for end in [
        "DTEND;TZID=Etc/UTC:20261025T011500",
        "DTEND:20261025T011500Z",
        "DTEND:20261025T011500",
    ] {
        let edited = served.replace(original_end, end);
        let (status, error) = send_with(app.clone(), "PUT", uri, None, &edited).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{error}");
        let (_, echoed) = send_with(app.clone(), "GET", uri, None, "").await;
        assert_eq!(echoed, edited);
    }
}

#[tokio::test]
async fn attendee_text_match_uses_the_served_uri() {
    let mut fixture =
        fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    fixture
        .events
        .iter_mut()
        .find(|e| e.id == "ev-001")
        .unwrap()
        .raw_ical = Some(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\n\
         DTSTART:20260501T090000Z\r\nDTEND:20260501T100000Z\r\n\
         ATTENDEE:mailto:ops%2Bday@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            .into(),
    );
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fixture)));
    for (needle, collation, matches) in [
        ("ops+day", "i;unicode-casemap", false),
        ("ops%2Bday", "i;unicode-casemap", true),
        ("%2b", "i;ascii-casemap", true),
        ("%2b", "i;octet", false),
        ("ops", "i;unicode-casemap", true),
    ] {
        let body = text_query("ATTENDEE", needle, "").replace("i;unicode-casemap", collation);
        let (status, hits) = query_hits(app.clone(), &body).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert_eq!(hits.iter().any(|id| id == "ev-001"), matches, "{needle}");
    }
}

#[tokio::test]
async fn propfind_missing_properties_keep_their_namespace() {
    let (status, body) = send(
        "PROPFIND",
        "/",
        Some("0"),
        r#"<propfind xmlns="DAV:" xmlns:X="urn:foreign"><prop>
            <X:current-user-principal/><current-user-principal xmlns=""/>
        </prop></propfind>"#,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains(r#"<current-user-principal xmlns="urn:foreign"/>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<current-user-principal xmlns=""/>"#),
        "{body}"
    );
    assert!(body.contains("404 Not Found"), "{body}");
    assert!(!body.contains("200 OK"), "{body}");
}

#[tokio::test]
async fn discovery_hrefs_round_trip_escaped_account_ids() {
    let mut fixture =
        fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let user = "a/b &<>%?#é";
    let encoded = "a%2Fb%20%26%3C%3E%25%3F%23%C3%A9";
    fixture.accounts[0].id = user.into();
    let app = caldav::router(caldav::AppState::for_test(SharedHandles::for_test(fixture)));
    let (_, root) = send_with(app.clone(), "PROPFIND", "/", Some("0"), PROPFIND_PRINCIPAL).await;
    let principal = format!("/principals/{encoded}/");
    assert!(
        root.contains(&format!("<D:href>{principal}</D:href>")),
        "{root}"
    );
    let (status, props) = send_with(
        app.clone(),
        "PROPFIND",
        &principal,
        Some("0"),
        PROPFIND_ACCOUNT,
    )
    .await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    let home = format!("/calendars/{encoded}/");
    assert!(
        props.contains(&format!("<D:href>{home}</D:href>")),
        "{props}"
    );
    assert!(
        props.contains(&format!("<D:href>{home}outbox/</D:href>")),
        "{props}"
    );
    let (status, _) = send_with(app, "PROPFIND", &home, Some("0"), "").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
}

#[tokio::test]
async fn mkcalendar_refuses_decoded_dot_segments() {
    for id in [".", "..", "%2e", ".%2E", "%2e%2e"] {
        let (status, _) = send(
            "MKCALENDAR",
            &format!("/calendars/account-1/{id}/"),
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
    }
}

#[tokio::test]
async fn multiget_handles_dav_selectors_and_refuses_calendar_data_expansion() {
    let collection = "/calendars/account-1/cal-work/";
    for (selector, expected) in [
        ("<D:allprop/>", StatusCode::MULTI_STATUS),
        ("<D:propname/>", StatusCode::MULTI_STATUS),
        (
            r#"<D:prop><C:calendar-data><C:expand start="20260101T000000Z" end="20270101T000000Z"/></C:calendar-data></D:prop>"#,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let body = format!(
            r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
              {selector}<D:href>{collection}ev-001.ics</D:href>
            </C:calendar-multiget>"#
        );
        let (status, xml) = send("REPORT", collection, None, &body).await;
        assert_eq!(status, expected, "{xml}");
        assert!(!xml.contains("BEGIN:VCALENDAR"), "{xml}");
        if selector == "<D:allprop/>" {
            assert!(
                xml.contains("<D:getetag>") && !xml.contains("calendar-data"),
                "{xml}"
            );
        } else if selector == "<D:propname/>" {
            assert!(
                xml.contains("calendar-data") && xml.contains("<getetag"),
                "{xml}"
            );
        }
    }
}

#[tokio::test]
async fn bearer_bootstrap_discovers_the_secondary_account() {
    let mut fixture =
        fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    fixture.oauth.enforce = true;
    let shared = SharedHandles::for_test(fixture);
    let token = shared
        .token_store
        .mint("authorization_code", "account-secondary");
    let app = caldav::router(caldav::AppState { shared });
    for path in ["/", "/.well-known/caldav", "/%2Ewell-known/caldav/"] {
        let request = Request::builder()
            .method("PROPFIND")
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(PROPFIND_PRINCIPAL))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::MULTI_STATUS);
        let bytes = response.into_body().bytes().await.unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert!(
            body.contains("<D:href>/principals/account-secondary/</D:href>"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn scheduling_outbox_reserves_the_calendar_name_only_when_enabled() {
    let (app, handle) = shared_router();
    let path = "/calendars/account-1/%6Futbox/";
    for (method, status) in [
        ("OPTIONS", StatusCode::OK),
        ("PROPFIND", StatusCode::METHOD_NOT_ALLOWED),
        ("MKCALENDAR", StatusCode::METHOD_NOT_ALLOWED),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[header::ALLOW], "POST, OPTIONS");
        if method == "OPTIONS" {
            assert_eq!(response.headers()["DAV"], "1, calendar-access");
        }
    }
    handle.write().unwrap().caldav.scheduling = false;
    assert_eq!(
        call_with(&app, "MKCALENDAR", path, &[], "").await,
        StatusCode::CREATED
    );
    assert_eq!(
        call_with(&app, "PROPFIND", path, &[], "").await,
        StatusCode::MULTI_STATUS
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["DAV"], "1, calendar-access");
    assert_eq!(
        call_with(&app, "POST", path, &[], "").await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn put_refuses_empty_and_dot_event_ids() {
    let (app, _) = shared_router();
    let body = EV_001_ICAL.replace("UID:ev-001\r\n", "");
    for name in [".ics", "%2Eics", "..ics", "...ics"] {
        let path = format!("/calendars/account-1/cal-work/{name}");
        assert_eq!(
            call_with(&app, "PUT", &path, &[], &body).await,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[tokio::test]
async fn calendar_query_uses_the_registered_unicode_casemap() {
    let (app, _) = shared_router();
    let body = EV_001_ICAL.replace("Again", "\u{01C4} CAF\u{00C9}");
    assert_eq!(
        call_with(
            &app,
            "PUT",
            "/calendars/account-1/cal-work/ev-001.ics",
            &[],
            &body
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let query = text_query("SUMMARY", "\u{01C5} cafe\u{0301}", "");
    let (status, hits) = query_hits(app, &query).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(hits, ["ev-001"]);
}
