#![allow(clippy::unwrap_used)]

//! Google Calendar v3 integration tests against
//! `fixtures/graph-calendar-small.toml`. Drives the same data the
//! Graph and JMAP calendar tests use, projected through the
//! Google-shaped wire format.
//!
//! Covers calendarList, events listing with paging + syncToken + 410
//! recovery, the create / patch / delete round trip, and a
//! cross-protocol assertion that a Google Calendar create surfaces in a
//! Graph `calendarView/delta`. Google's own role projection (access
//! role gating writes, etag / If-Match) runs against
//! `fixtures/gcal-roles.toml`.

use std::path::Path;

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, gcal, graph, smtp};

fn router() -> saehrimnir::web::Router {
    router_with_quirks(gcal::Quirks::default())
}

fn router_with_quirks(quirks: gcal::Quirks) -> saehrimnir::web::Router {
    let mut fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    fix.quirks.gcal = quirks;
    gcal::router(gcal::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Two routers (gcal + graph) sharing one fixture handle. Used for
/// the cross-protocol delta visibility test.
fn cross_protocol_routers() -> (saehrimnir::web::Router, saehrimnir::web::Router) {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared_handles = SharedHandles::for_test(fix);
    let gcal_state = gcal::AppState {
        shared: shared_handles.clone(),
    };
    let graph_state = graph::AppState {
        shared: shared_handles,
    };
    let _ = smtp::SubmissionLog::default();
    (gcal::router(gcal_state), graph::router(graph_state))
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn http(
    r: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    let body = match body {
        Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
        None => Body::empty(),
    };
    let resp = r.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let v = body_json(resp).await;
    (status, v)
}

fn rsvp_router() -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/calendar-rsvp-small.toml")).unwrap();
    gcal::router(gcal::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Find an attendee's `responseStatus` in a serialized gcal event.
fn gcal_attendee_status(event: &Value, email: &str) -> Option<String> {
    event["attendees"].as_array()?.iter().find_map(|a| {
        (a["email"] == email)
            .then(|| a["responseStatus"].as_str().map(str::to_string))
            .flatten()
    })
}

/// Google Calendar RSVP round trip: the read projection serializes the
/// real per-attendee `responseStatus` (not a hardcoded `needsAction`),
/// and the RSVP shape - GET the event, flip the self attendee's
/// `responseStatus`, PATCH the whole `attendees[]` back - durably
/// stores it so a follow-up read observes the change.
#[tokio::test]
async fn gcal_rsvp_round_trip_stores_response_status() {
    let r = rsvp_router();
    let uri = "/calendar/v3/calendars/cal-1/events/ev-rsvp";

    // Read: self is needsAction, other is the authored declined.
    let (status, ev) = http(&r, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        gcal_attendee_status(&ev, "self@example.test").as_deref(),
        Some("needsAction")
    );
    assert_eq!(
        gcal_attendee_status(&ev, "other@example.test").as_deref(),
        Some("declined")
    );

    // RSVP: take current attendees, flip self, PATCH them back.
    let mut attendees = ev["attendees"].as_array().unwrap().clone();
    for a in &mut attendees {
        if a["email"] == "self@example.test" {
            a["responseStatus"] = json!("accepted");
        }
    }
    let (status, _) = http(&r, "PATCH", uri, Some(json!({ "attendees": attendees }))).await;
    assert_eq!(status, StatusCode::OK);

    // Follow-up read observes self accepted, other still declined.
    let (_, ev) = http(&r, "GET", uri, None).await;
    assert_eq!(
        gcal_attendee_status(&ev, "self@example.test").as_deref(),
        Some("accepted")
    );
    assert_eq!(
        gcal_attendee_status(&ev, "other@example.test").as_deref(),
        Some("declined")
    );
}

#[tokio::test]
async fn calendar_list_emits_calendar_list_entries() {
    let r = router();
    let (status, v) = http(&r, "GET", "/calendar/v3/users/me/calendarList", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["kind"], "calendar#calendarList");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let cal_work = items.iter().find(|c| c["id"] == "cal-work").unwrap();
    assert_eq!(cal_work["summary"], "Work");
    assert_eq!(cal_work["primary"], true);
    assert_eq!(cal_work["accessRole"], "owner");
    assert_eq!(cal_work["backgroundColor"], "lightBlue");
    let cal_personal = items.iter().find(|c| c["id"] == "cal-personal").unwrap();
    assert!(cal_personal.get("primary").is_none());
}

#[tokio::test]
async fn list_events_returns_full_set_with_sync_token() {
    let r = router();
    let (status, v) = http(
        &r,
        "GET",
        "/calendar/v3/calendars/cal-work/events?maxResults=50",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2); // ev-001 + ev-002
    let ev = items.iter().find(|e| e["id"] == "ev-001").unwrap();
    assert_eq!(ev["summary"], "Standup");
    assert_eq!(ev["start"]["dateTime"], "2026-01-15T09:00:00Z");
    assert_eq!(ev["start"]["timeZone"], "UTC");
    assert_eq!(ev["organizer"]["email"], "alice@example.com");
    assert_eq!(ev["attendees"][0]["email"], "bob@example.com");
    assert!(v["nextSyncToken"].is_string());
    assert!(v["nextPageToken"].is_null());
}

#[tokio::test]
async fn list_events_paginates_with_max_results() {
    let r = router();
    let (status, page1) = http(
        &r,
        "GET",
        "/calendar/v3/calendars/cal-work/events?maxResults=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1["items"].as_array().unwrap().len(), 1);
    let token = page1["nextPageToken"].as_str().unwrap().to_string();
    assert!(page1["nextSyncToken"].is_null());

    let (_, page2) = http(
        &r,
        "GET",
        &format!("/calendar/v3/calendars/cal-work/events?maxResults=1&pageToken={token}"),
        None,
    )
    .await;
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert!(page2["nextPageToken"].is_null());
    assert!(page2["nextSyncToken"].is_string());
}

#[tokio::test]
async fn list_events_with_known_sync_token_returns_empty_delta() {
    let r = router();
    let (_, full) = http(&r, "GET", "/calendar/v3/calendars/cal-work/events", None).await;
    let token = full["nextSyncToken"].as_str().unwrap().to_string();
    let (status, follow) = http(
        &r,
        "GET",
        &format!("/calendar/v3/calendars/cal-work/events?syncToken={token}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(follow["items"].as_array().unwrap().len(), 0);
    assert_eq!(follow["nextSyncToken"], token);
}

#[tokio::test]
async fn list_events_with_unknown_sync_token_returns_410() {
    let r = router();
    let (status, v) = http(
        &r,
        "GET",
        "/calendar/v3/calendars/cal-work/events?syncToken=ancient",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(v["error"]["code"], 410);
    assert_eq!(v["error"]["errors"][0]["reason"], "fullSyncRequired");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("sync token")
    );
}

/// Calendar v3: `dateTime` needs an offset "unless a time zone is
/// explicitly specified in `timeZone`". An offsetless reading is placed
/// in that IANA zone; with no zone, an unknown one, or a non-RFC 3339
/// shape the write is refused rather than read as UTC.
#[tokio::test]
async fn event_write_reads_offsetless_date_time_in_its_time_zone() {
    let r = router();
    let (status, created) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-personal/events",
        Some(json!({
            "summary": "Zoned",
            "start": {"dateTime": "2026-03-01T12:00:00", "timeZone": "Europe/Oslo"},
            "end": {"dateTime": "2026-03-01T13:00:00", "timeZone": "Europe/Oslo"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["start"]["dateTime"], "2026-03-01T11:00:00Z");
    assert_eq!(created["end"]["dateTime"], "2026-03-01T12:00:00Z");
    // The written zone is stored and read back: it is the zone Google
    // expands a recurrence in, so a weekly series keeps its wall clock
    // across DST.
    assert_eq!(created["start"]["timeZone"], "Europe/Oslo");
    assert_eq!(created["end"]["timeZone"], "Europe/Oslo");

    // The event keeps the start's zone; an end in another zone resolves
    // to its own instant.
    let (status, split) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-personal/events",
        Some(json!({
            "summary": "Split",
            "start": {"dateTime": "2026-03-01T12:00:00", "timeZone": "Europe/Oslo"},
            "end": {"dateTime": "2026-03-01T13:00:00", "timeZone": "America/New_York"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{split}");
    assert_eq!(split["start"]["timeZone"], "Europe/Oslo");
    assert_eq!(split["end"]["dateTime"], "2026-03-01T18:00:00Z");

    for (dt, tz) in [
        (json!("2026-03-01T12:00:00"), json!(null)),
        (
            json!("2026-03-01T12:00:00"),
            json!("W. Europe Standard Time"),
        ),
        (json!("2026-03-01 12:00:00Z"), json!("UTC")),
        (json!("2026-03-01T12:00Z"), json!("UTC")),
        (json!("2026-03-01T12:00:00Z"), json!(5)),
    ] {
        let (status, _) = http(
            &r,
            "POST",
            "/calendar/v3/calendars/cal-personal/events",
            Some(json!({
                "summary": "Bad",
                "start": {"dateTime": dt, "timeZone": tz},
                "end": {"dateTime": "2026-03-01T13:00:00Z"}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{dt} {tz}");
    }

    // PATCH: a lone `start` applies (the stored end is kept); a lone
    // malformed `end` is refused rather than silently ignored.
    let id = created["id"].as_str().unwrap();
    let uri = format!("/calendar/v3/calendars/cal-personal/events/{id}");
    let (status, patched) = http(
        &r,
        "PATCH",
        &uri,
        Some(json!({"start": {"dateTime": "2026-03-01T10:30:00Z"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["start"]["dateTime"], "2026-03-01T10:30:00Z");
    assert_eq!(patched["end"]["dateTime"], "2026-03-01T12:00:00Z");
    // A start spelled with only an offset keeps the event's zone.
    assert_eq!(patched["start"]["timeZone"], "Europe/Oslo");
    let (status, _) = http(
        &r,
        "PATCH",
        &uri,
        Some(json!({"end": {"dateTime": "2026-03-01T13:00"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn event_writes_check_the_resulting_interval() {
    let r = router();
    let events = "/calendar/v3/calendars/cal-personal/events";
    let token = sync_token(&r, "cal-personal").await;
    for body in [
        json!({
            "start": {"dateTime": "2026-06-01T09:00:00Z"},
            "end": {"dateTime": "2026-06-01T10:00:00+02:00"}
        }),
        json!({"start": {"date": "2026-06-01"}, "end": {"date": "2026-06-01"}}),
        json!({"start": {"date": "2026-06-02"}, "end": {"date": "2026-06-01"}}),
    ] {
        let (status, reply) = http(&r, "POST", events, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
        assert_eq!(reply["error"]["errors"][0]["reason"], "invalid");
    }
    assert_eq!(sync_token(&r, "cal-personal").await, token);

    // Equal instants are valid for timed events, even across offsets.
    let body = json!({
        "start": {"dateTime": "2026-06-01T09:00:00Z"},
        "end": {"dateTime": "2026-06-01T11:00:00+02:00"},
        "recurrence": ["RRULE:FREQ=DAILY;COUNT=2"]
    });
    let (status, created) = http(&r, "POST", events, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let path = format!("{events}/{}", created["id"].as_str().unwrap());
    let token = sync_token(&r, "cal-personal").await;
    for patch in [
        json!({"summary": "Rejected", "start": {"dateTime": "2026-06-01T10:00:00Z"}}),
        json!({"end": {"dateTime": "2026-06-01T08:59:59.999Z"}}),
        json!({"start": {"date": "2026-06-01"}, "end": {"date": "2026-06-01"}}),
    ] {
        let (status, reply) = http(&r, "PATCH", &path, Some(patch)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    }
    assert_eq!(http(&r, "GET", &path, None).await.1, created);
    assert_eq!(sync_token(&r, "cal-personal").await, token);
}

#[tokio::test]
async fn span_quirks_store_the_endpoints_and_keep_the_window_tests() {
    let events = "/calendar/v3/calendars/cal-personal/events";
    for (start, end, lower, zero_day) in [
        (
            json!({"dateTime": "2026-06-01T09:00:00Z"}),
            json!({"dateTime": "2026-06-01T08:00:00Z"}),
            "08:00:00",
            false,
        ),
        (
            json!({"date": "2026-06-02"}),
            json!({"date": "2026-06-01"}),
            "00:00:00",
            false,
        ),
        (
            json!({"date": "2026-06-01"}),
            json!({"date": "2026-06-01"}),
            "00:00:00",
            true,
        ),
    ] {
        let body = json!({"start": start, "end": end});
        for allow_zero_day_events in [false, true] {
            let r = router_with_quirks(gcal::Quirks {
                allow_reversed_spans: !allow_zero_day_events,
                allow_zero_day_events,
                ..Default::default()
            });
            let (status, created) = http(&r, "POST", events, Some(body.clone())).await;
            if zero_day != allow_zero_day_events {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{created}");
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{created}");
            let path = format!("{events}/{}", created["id"].as_str().unwrap());
            let (_, received) = http(&r, "GET", &path, None).await;
            assert_eq!(received, created);
            for key in ["date", "dateTime"] {
                assert_eq!(received["start"][key], start[key]);
                assert_eq!(received["end"][key], end[key]);
            }
            let list = format!("{events}?timeMax=2026-06-03T00:00:00Z&timeMin=");
            let (_, wide) = http(&r, "GET", &format!("{list}2026-05-31T00:00:00Z"), None).await;
            assert_eq!(wide["items"], json!([created]));
            let (_, narrow) = http(&r, "GET", &format!("{list}2026-06-01T{lower}Z"), None).await;
            assert_eq!(narrow["items"], json!([]));

            // Restore a positive span, then change only its end.
            let valid = if start.get("date").is_some() {
                json!({"end": {"date": "2026-06-03"}})
            } else {
                json!({"end": {"dateTime": "2026-06-01T10:00:00Z"}})
            };
            assert_eq!(
                http(&r, "PATCH", &path, Some(valid)).await.0,
                StatusCode::OK
            );
            let (_, changed) = http(&r, "PATCH", &path, Some(json!({"end": end}))).await;
            assert_eq!(changed["end"], created["end"]);
            assert_eq!(http(&r, "GET", &path, None).await.1, changed);
        }
    }
}

#[tokio::test]
async fn reversed_instance_edits_survive_series_updates() {
    let events = "/calendar/v3/calendars/cal-personal/events";
    for allow_reversed_spans in [false, true] {
        let r = router_with_quirks(gcal::Quirks {
            allow_reversed_spans,
            ..Default::default()
        });
        for (start, end, earlier, stamp) in [
            (
                json!({"dateTime":"2026-06-01T09:00:00Z"}),
                json!({"dateTime":"2026-06-01T10:00:00Z"}),
                json!({"dateTime":"2026-06-01T08:00:00Z"}),
                "20260601T090000Z",
            ),
            (
                json!({"date":"2026-06-02"}),
                json!({"date":"2026-06-03"}),
                json!({"date":"2026-06-01"}),
                "20260602",
            ),
        ] {
            let series =
                json!({"start":start, "end":end, "recurrence":["RRULE:FREQ=DAILY;COUNT=2"]});
            let (status, created) = http(&r, "POST", events, Some(series)).await;
            assert_eq!(status, StatusCode::OK, "{created}");
            let master = format!("{events}/{}", created["id"].as_str().unwrap());
            let slot = format!("{master}_{stamp}");
            let token = sync_token(&r, "cal-personal").await;
            let patch = json!({"end":earlier});
            let (status, reply) = http(&r, "PATCH", &slot, Some(patch)).await;
            if !allow_reversed_spans {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
                assert_eq!(sync_token(&r, "cal-personal").await, token);
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_ne!(sync_token(&r, "cal-personal").await, token);
            let rename = json!({"summary":"Updated series"});
            assert_eq!(
                http(&r, "PATCH", &master, Some(rename)).await.0,
                StatusCode::OK
            );
            let (_, saved) = http(&r, "GET", &slot, None).await;
            assert_eq!(saved["summary"], "Updated series");
            let key = if start.get("date").is_some() {
                "date"
            } else {
                "dateTime"
            };
            assert_eq!(saved["start"][key], start[key]);
            assert_eq!(saved["end"][key], earlier[key]);
        }
    }
}

#[tokio::test]
async fn start_patch_carries_a_stored_duration_but_keeps_an_instances_end() {
    let fix = fixture::load(Path::new("fixtures/calendar-frames.toml")).unwrap();
    let r = gcal::router(gcal::AppState::for_test(SharedHandles::for_test(fix)));
    let master = "/calendar/v3/calendars/cal-oslo/events/ev-day";
    // Move beyond the old end. One nominal day across the Oslo DST change is 23 hours.
    let patch = json!({"start": {"dateTime": "2026-03-28T11:00:00Z"}});
    let (status, moved) = http(&r, "PATCH", master, Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["end"]["dateTime"], "2026-03-29T10:00:00Z");

    let instance = format!("{master}_20260328T110000Z");
    for patch in [
        json!({"start": {"dateTime": "2026-03-29T11:00:00Z"}}),
        json!({"attendees": [{"email": "bad"}]}),
    ] {
        let (status, reply) = http(&r, "PATCH", &instance, Some(patch)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
        assert_eq!(reply["error"]["errors"][0]["reason"], "invalid");
    }
    assert_eq!(http(&r, "GET", master, None).await.1, moved);
}

#[tokio::test]
async fn invalid_participants_reject_the_whole_event_write() {
    let r = router();
    let events = "/calendar/v3/calendars/cal-work/events";
    let path = format!("{events}/ev-001");
    let (_, original) = http(&r, "GET", &path, None).await;
    let token = sync_token(&r, "cal-work").await;
    for mut body in [
        json!({"attendees": [{"email": "valid@example.com"}, {"email": "bad"}]}),
        json!({"attendees": [{"displayName": "Missing email"}]}),
        json!({"attendees": [null]}),
        json!({"attendees": {}}),
        json!({"attendees": null}),
        json!({"organizer": {"email": "bad"}}),
    ] {
        body["summary"] = json!("Rejected");
        let (status, reply) = http(&r, "PATCH", &path, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
        body["start"] = original["start"].clone();
        body["end"] = original["end"].clone();
        let (status, reply) = http(&r, "POST", events, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    }
    assert_eq!(http(&r, "GET", &path, None).await.1, original);
    assert_eq!(sync_token(&r, "cal-work").await, token);

    let clear = json!({"attendees": [], "organizer": null});
    let (status, cleared) = http(&r, "PATCH", &path, Some(clear)).await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert!(cleared.get("attendees").is_none());
    assert!(cleared.get("organizer").is_none());
}

#[tokio::test]
async fn participant_quirks_preserve_valid_siblings_and_distinguish_omission_from_clear() {
    let events = "/calendar/v3/calendars/cal-personal/events";
    let valid = json!({"email": "valid@example.com", "responseStatus": "accepted"});
    for skip in [false, true] {
        let r = router_with_quirks(gcal::Quirks {
            skip_invalid_attendees: skip,
            drop_invalid_organizer: !skip,
            ..Default::default()
        });
        let mut body = json!({
            "start": {"date": "2026-06-01"}, "end": {"date": "2026-06-02"},
            "recurrence": ["RRULE:FREQ=DAILY;COUNT=2"],
            "attendees": [valid, null, {"email": "bad"}],
            "organizer": {"email": "bad"}
        });
        assert_eq!(
            http(&r, "POST", events, Some(body.clone())).await.0,
            StatusCode::BAD_REQUEST
        );
        if skip {
            body["organizer"] = json!({"email": "host@example.com"});
        } else {
            body["attendees"] = json!([valid]);
        }
        let (status, created) = http(&r, "POST", events, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["organizer"].is_object(), skip);
        assert_eq!(created["attendees"].as_array().unwrap().len(), 1);
        assert_eq!(
            gcal_attendee_status(&created, "valid@example.com").as_deref(),
            Some("accepted")
        );
        let path = format!("{events}/{}", created["id"].as_str().unwrap());
        assert_eq!(http(&r, "GET", &path, None).await.1, created);
        let instance = format!("{path}_20260602");
        let bad_org = json!({"organizer": {"email": "bad"}, "summary": "Changed"});
        assert_eq!(
            http(&r, "PATCH", &instance, Some(bad_org.clone())).await.0,
            StatusCode::BAD_REQUEST
        );
        if skip {
            let edit = json!({"attendees": [null, {"email": "other@example.com"}]});
            let (status, changed) = http(&r, "PATCH", &instance, Some(edit)).await;
            assert_eq!(status, StatusCode::OK, "{changed}");
            assert_eq!(changed["attendees"][0]["email"], "other@example.com");
            assert_eq!(http(&r, "GET", &instance, None).await.1, changed);
            let (_, master) = http(&r, "PATCH", &path, Some(json!({"attendees": [null]}))).await;
            assert!(master.get("attendees").is_none());
            assert_eq!(master["organizer"]["email"], "host@example.com");
        } else {
            let host = json!({"organizer": {"email": "host@example.com"}});
            let (_, master) = http(&r, "PATCH", &path, Some(host)).await;
            assert_eq!(master["organizer"]["email"], "host@example.com");
            let (_, changed) = http(&r, "PATCH", &path, Some(bad_org)).await;
            assert_eq!(changed["summary"], "Changed");
            assert!(changed.get("organizer").is_none());
            assert_eq!(changed["attendees"], created["attendees"]);
            assert_eq!(http(&r, "GET", &path, None).await.1, changed);
        }
    }
}

#[tokio::test]
async fn ignored_attendee_container_leaves_instance_responses_inherited() {
    let events = "/calendar/v3/calendars/cal-personal/events";
    for ignore in [false, true] {
        let r = router_with_quirks(gcal::Quirks {
            ignore_non_array_attendees: ignore,
            ..Default::default()
        });
        let body = json!({
            "start": {"date": "2026-06-01"}, "end": {"date": "2026-06-02"},
            "recurrence": ["RRULE:FREQ=DAILY;COUNT=2"], "attendees": {}
        });
        let (status, created) = http(&r, "POST", events, Some(body)).await;
        if !ignore {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{created}");
        assert!(created.get("attendees").is_none());
        let path = format!("{events}/{}", created["id"].as_str().unwrap());
        let instance = format!("{path}_20260602");
        let email = "guest@example.com";
        let roster =
            |status: &str| json!({"attendees": [{"email": email, "responseStatus": status}]});
        assert_eq!(
            http(&r, "PATCH", &path, Some(roster("accepted"))).await.0,
            StatusCode::OK
        );
        for target in [&path, &instance] {
            let patch = json!({"attendees": null, "summary": "Kept"});
            let (_, changed) = http(&r, "PATCH", target, Some(patch)).await;
            assert_eq!(changed["summary"], "Kept");
            assert_eq!(
                gcal_attendee_status(&changed, email).as_deref(),
                Some("accepted")
            );
        }
        assert_eq!(
            http(&r, "PATCH", &path, Some(roster("declined"))).await.0,
            StatusCode::OK
        );
        let (_, updated) = http(&r, "GET", &instance, None).await;
        assert_eq!(
            gcal_attendee_status(&updated, email).as_deref(),
            Some("declined")
        );
    }
}

/// A supplied `timeMin` / `timeMax` must be RFC 3339 with an offset;
/// anything else is a 400, not an open bound.
#[tokio::test]
async fn malformed_range_bound_is_refused() {
    let r = router();
    for q in [
        "timeMin=2026-01-01T00:00:00",
        "timeMax=2026-01-01%2000:00:00Z",
        "timeMin=2026-02-01T00:00:00Z&timeMax=2026-02-01T00:00:00Z",
    ] {
        let (status, _) = http(
            &r,
            "GET",
            &format!("/calendar/v3/calendars/cal-personal/events?{q}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
    }
}

#[tokio::test]
async fn create_patch_delete_round_trip() {
    let r = router();

    // Create.
    let (status, created) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-personal/events",
        Some(json!({
            "summary": "Lunch",
            "description": "with Bob",
            "start": {"dateTime": "2026-03-01T12:00:00Z", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-01T13:00:00Z", "timeZone": "UTC"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let new_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["summary"], "Lunch");
    assert_eq!(created["start"]["dateTime"], "2026-03-01T12:00:00Z");

    // Patch.
    let (status, patched) = http(
        &r,
        "PATCH",
        &format!("/calendar/v3/calendars/cal-personal/events/{new_id}"),
        Some(json!({"summary": "Lunch (rescheduled)"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["summary"], "Lunch (rescheduled)");

    // Delete.
    let resp = router()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/calendar/v3/calendars/cal-personal/events/{new_id}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // The fresh router doesn't share state with `r`, so the
    // delete fails - re-issue against the right router.
    drop(resp);
    let resp = r
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/calendar/v3/calendars/cal-personal/events/{new_id}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn unknown_calendar_returns_404() {
    let r = router();
    let (status, v) = http(&r, "GET", "/calendar/v3/calendars/cal-nope/events", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn list_events_emits_cancelled_tombstone_after_destroy() {
    // A retained sync token returns a calendar-scoped delta with an
    // `{id, status: "cancelled"}` tombstone for the destroyed event.
    let r = router();

    // Bootstrap → save token; fixture has ev-001 + ev-002 in
    // cal-work.
    let (_, bootstrap) = http(&r, "GET", "/calendar/v3/calendars/cal-work/events", None).await;
    let token = bootstrap["nextSyncToken"].as_str().unwrap().to_string();
    assert_eq!(bootstrap["items"].as_array().unwrap().len(), 2);

    // Delete ev-001 via the gcal mutate path.
    let resp = r
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/calendar/v3/calendars/cal-work/events/ev-001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Replay with the saved token: ev-001 must surface as a
    // cancelled tombstone, ev-002 stays live (and may or may not
    // surface depending on whether it was touched - here it
    // wasn't, so the delta is just the destroy).
    let (status, follow) = http(
        &r,
        "GET",
        &format!("/calendar/v3/calendars/cal-work/events?syncToken={token}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = follow["items"].as_array().unwrap();
    let cancelled = items
        .iter()
        .find(|e| e["id"] == "ev-001")
        .unwrap_or_else(|| panic!("expected tombstone for ev-001; got {items:?}"));
    assert_eq!(
        cancelled["status"], "cancelled",
        "tombstone must carry status=cancelled"
    );
    // ev-002 wasn't modified, so it should NOT appear in the
    // delta even though it's still live.
    assert!(
        !items.iter().any(|e| e["id"] == "ev-002"),
        "untouched event must not surface in delta; got {items:?}"
    );
    assert_ne!(follow["nextSyncToken"].as_str().unwrap(), token);
}

#[tokio::test]
async fn gcal_create_surfaces_in_graph_calendar_view_delta() {
    let (gcal_r, graph_r) = cross_protocol_routers();

    // Seed Graph deltaLink.
    let resp = graph_r
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1.0/me/calendars/cal-work/calendarView/delta?startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bootstrap = body_json(resp).await;
    let delta_link = bootstrap["@odata.deltaLink"].as_str().unwrap().to_string();

    // Google Calendar create.
    let (status, _) = http(
        &gcal_r,
        "POST",
        "/calendar/v3/calendars/cal-work/events",
        Some(json!({
            "summary": "Cross-protocol",
            "start": {"dateTime": "2026-05-01T15:00:00Z", "timeZone": "UTC"},
            "end": {"dateTime": "2026-05-01T15:45:00Z", "timeZone": "UTC"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Replay Graph deltaLink.
    let path = delta_link
        .split_once("/v1.0/")
        .map(|(_, rest)| format!("/v1.0/{rest}"))
        .unwrap();
    let resp = graph_r
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let titles: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e.get("subject").and_then(Value::as_str))
        .collect();
    assert!(
        titles.contains(&"Cross-protocol"),
        "expected gcal-created event in Graph delta; got {:?}",
        v["value"]
    );
}

// ── Recurrence ──────────────────────────────────────────────────────

fn recurrence_router() -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/calendar-recurrence-small.toml")).unwrap();
    gcal::router(gcal::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn gcal_event_search_matches_fields_and_rejects_sync_tokens() {
    let r = router();
    let list = "/calendar/v3/calendars/cal-work/events";
    for q in [
        "STANDUP",
        "agenda+in+the+deck",
        "%20conf%20room%20a%20",
        "ALICE",
        "alice%40example.com",
        "BOB",
        "carol%40example.com",
    ] {
        let (status, page) = http(&r, "GET", &format!("{list}?q={q}"), None).await;
        assert_eq!(status, StatusCode::OK, "{q}: {page}");
        assert_eq!(page["items"].as_array().unwrap().len(), 1, "{q}");
        assert_eq!(page["items"][0]["id"], "ev-001");
        assert!(page.get("nextSyncToken").is_none());
    }
    let (_, page) = http(&r, "GET", &format!("{list}?q=ev-001"), None).await;
    assert_eq!(page["items"], json!([]));
    let (_, page) = http(&r, "GET", &format!("{list}?q="), None).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert!(page.get("nextSyncToken").is_none());
    let (status, error) = http(&r, "GET", &format!("{list}?q=&syncToken=x"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["errors"][0]["reason"], "badRequest");
}

#[tokio::test]
async fn gcal_event_search_pages_effective_instances() {
    let r = recurrence_router();
    let list = "/calendar/v3/calendars/cal-work/events";
    let (status, _) = http(
        &r,
        "PATCH",
        &format!("{list}/ev-weekly_20260119T090000Z"),
        Some(json!({"summary": "Sprint demo"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, demo) = http(
        &r,
        "GET",
        &format!("{list}?singleEvents=true&orderBy=startTime&q=SPRINT+DEMO"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(demo["items"].as_array().unwrap().len(), 1);
    assert_eq!(demo["items"][0]["id"], "ev-weekly_20260119T090000Z");

    let search = format!("{list}?singleEvents=true&orderBy=startTime&q=team+sync&maxResults=1");
    let (_, first) = http(&r, "GET", &search, None).await;
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["id"], "ev-weekly_20260121T090000Z");
    let token = first["nextPageToken"].as_str().unwrap();
    let (_, second) = http(&r, "GET", &format!("{search}&pageToken={token}"), None).await;
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["id"], "ev-weekly_20260123T090000Z");
    assert!(second.get("nextSyncToken").is_none());

    for (show_deleted, expected) in [("", 0), ("&showDeleted=true", 2)] {
        let (_, page) = http(
            &r,
            "GET",
            &format!("{list}?singleEvents=true&q=pay-day{show_deleted}"),
            None,
        )
        .await;
        let cancelled = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["status"] == "cancelled")
            .count();
        assert_eq!(cancelled, expected);
    }
}

#[tokio::test]
async fn gcal_event_search_finds_edits_beyond_the_open_ended_series_cap() {
    let r = recurrence_router();
    let list = "/calendar/v3/calendars/cal-work/events";
    let (status, created) = http(
        &r,
        "POST",
        list,
        Some(json!({
            "summary": "Routine check",
            "start": {"dateTime": "2026-01-01T09:00:00Z"},
            "end": {"dateTime": "2026-01-01T09:30:00Z"},
            "recurrence": ["RRULE:FREQ=DAILY"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let master = created["id"].as_str().unwrap();
    let late_slot = format!("{master}_20300101T090000Z");
    let (status, _) = http(
        &r,
        "PATCH",
        &format!("{list}/{late_slot}"),
        Some(json!({"location": "Offsite"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, page) = http(
        &r,
        "GET",
        &format!("{list}?singleEvents=true&orderBy=startTime&q=offsite&showDeleted=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], late_slot);
    assert!(page.get("nextPageToken").is_none());
}

#[tokio::test]
async fn gcal_recurring_event_emits_rrule_array() {
    let r = recurrence_router();
    let (status, v) = http(&r, "GET", "/calendar/v3/calendars/cal-work/events", None).await;
    assert_eq!(status, StatusCode::OK);
    let items = v["items"].as_array().unwrap();
    let weekly = items.iter().find(|e| e["id"] == "ev-weekly").unwrap();
    let rec = weekly["recurrence"].as_array().unwrap();
    assert_eq!(rec.len(), 1);
    assert_eq!(rec[0], "RRULE:FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=10");

    let monthly = items.iter().find(|e| e["id"] == "ev-monthly").unwrap();
    let rec = monthly["recurrence"].as_array().unwrap();
    // RRULE first, then one EXDATE per excluded date.
    assert_eq!(rec.len(), 3);
    assert_eq!(
        rec[0],
        "RRULE:FREQ=MONTHLY;BYMONTHDAY=15;UNTIL=20261215T170000Z"
    );
    assert_eq!(rec[1], "EXDATE:20260315T170000Z");
    assert_eq!(rec[2], "EXDATE:20260715T170000Z");

    let single = items.iter().find(|e| e["id"] == "ev-single").unwrap();
    assert!(
        single.get("recurrence").is_none(),
        "single instance leaked recurrence"
    );
}

// ── Multi-account (Stage 4: OAuth-scoped tokens) ────────────────────

fn multi_account_gcal_router(store: saehrimnir::oauth::TokenStore) -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/multi-account-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix).with_token_store(store);
    gcal::router(gcal::AppState { shared })
}

async fn get_with_bearer(
    router: saehrimnir::web::Router,
    uri: &str,
    token: &str,
) -> (StatusCode, Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let v = body_json(resp).await;
    (status, v)
}

#[tokio::test]
async fn gcal_calendar_list_scopes_by_bearer() {
    let store = saehrimnir::oauth::TokenStore::default();
    let primary_token = store.mint("authorization_code", "account-primary");
    let secondary_token = store.mint("authorization_code", "account-secondary");

    let (_, v) = get_with_bearer(
        multi_account_gcal_router(store.clone()),
        "/calendar/v3/users/me/calendarList",
        &primary_token,
    )
    .await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "cal-primary");

    let (_, v) = get_with_bearer(
        multi_account_gcal_router(store),
        "/calendar/v3/users/me/calendarList",
        &secondary_token,
    )
    .await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "cal-secondary");
}

#[tokio::test]
async fn gcal_events_scope_by_bearer() {
    let store = saehrimnir::oauth::TokenStore::default();
    let secondary_token = store.mint("authorization_code", "account-secondary");

    let (_, v) = get_with_bearer(
        multi_account_gcal_router(store),
        "/calendar/v3/calendars/cal-secondary/events",
        &secondary_token,
    )
    .await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "ev-secondary-001");
}

#[tokio::test]
async fn gcal_cross_account_calendar_returns_404() {
    // A token bound to secondary can't see primary's calendar.
    let store = saehrimnir::oauth::TokenStore::default();
    let secondary_token = store.mint("authorization_code", "account-secondary");
    let (status, _) = get_with_bearer(
        multi_account_gcal_router(store),
        "/calendar/v3/calendars/cal-primary/events",
        &secondary_token,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Recurrence write paths ──────────────────────────────────────────

#[tokio::test]
async fn gcal_create_event_with_recurrence_round_trips() {
    let r = recurrence_router();
    let body = json!({
        "summary": "Weekly sync",
        "start": { "dateTime": "2026-03-02T10:00:00Z", "timeZone": "UTC" },
        "end":   { "dateTime": "2026-03-02T10:30:00Z", "timeZone": "UTC" },
        "recurrence": [
            "RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=8",
            "EXDATE:20260309T100000Z",
        ],
    });
    let (status, v) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-work/events",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let id = v["id"].as_str().unwrap().to_string();
    let rec = v["recurrence"].as_array().unwrap();
    assert_eq!(rec[0], "RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=8");
    assert_eq!(rec[1], "EXDATE:20260309T100000Z");

    // Follow-up list returns the same shape.
    let (_, v) = http(&r, "GET", "/calendar/v3/calendars/cal-work/events", None).await;
    let event = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == Value::String(id.clone()))
        .unwrap();
    let rec = event["recurrence"].as_array().unwrap();
    assert_eq!(rec[0], "RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=8");
    assert_eq!(rec[1], "EXDATE:20260309T100000Z");
}

#[tokio::test]
async fn gcal_patch_recurrence_replaces_and_clears() {
    let r = recurrence_router();
    // First create a non-recurring event to patch.
    let body = json!({
        "summary": "to recur",
        "start": { "dateTime": "2026-04-01T10:00:00Z", "timeZone": "UTC" },
        "end":   { "dateTime": "2026-04-01T10:30:00Z", "timeZone": "UTC" },
    });
    let (_, v) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-work/events",
        Some(body),
    )
    .await;
    let id = v["id"].as_str().unwrap().to_string();

    // PATCH to add recurrence.
    let body = json!({
        "recurrence": ["RRULE:FREQ=DAILY;COUNT=5"],
    });
    let (status, v) = http(
        &r,
        "PATCH",
        &format!("/calendar/v3/calendars/cal-work/events/{id}"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["recurrence"][0], "RRULE:FREQ=DAILY;COUNT=5");

    // PATCH `recurrence: null` clears it.
    let body = json!({ "recurrence": null });
    let (_, v) = http(
        &r,
        "PATCH",
        &format!("/calendar/v3/calendars/cal-work/events/{id}"),
        Some(body),
    )
    .await;
    assert!(
        v.get("recurrence").is_none(),
        "expected recurrence cleared: {v}"
    );
}

/// The sync token each calendar's bootstrap list hands back.
async fn sync_token(r: &saehrimnir::web::Router, calendar: &str) -> String {
    let (_, v) = http(
        r,
        "GET",
        &format!("/calendar/v3/calendars/{calendar}/events"),
        None,
    )
    .await;
    v["nextSyncToken"].as_str().unwrap().to_string()
}

/// `events.move` as a client issues it: POST with `{}` and a
/// `destination` query, the event id kept. The move is a tombstone in
/// the source calendar's sync delta and a live item in the
/// destination's, the event reads back only at the destination, and
/// the source URL no longer addresses it (a PATCH or DELETE aimed at
/// the old placement 404s rather than landing on the moved event).
#[tokio::test]
async fn move_relocates_event_between_calendars() {
    let r = router();
    let work_token = sync_token(&r, "cal-work").await;
    let personal_token = sync_token(&r, "cal-personal").await;

    let (status, moved) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-work/events/ev-002/move?destination=cal-personal",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["id"], "ev-002");
    assert_eq!(moved["summary"], "Quarterly review");

    let (status, _) = http(
        &r,
        "GET",
        "/calendar/v3/calendars/cal-personal/events/ev-002",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = http(
        &r,
        "GET",
        "/calendar/v3/calendars/cal-work/events/ev-002",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, work) = http(
        &r,
        "GET",
        &format!("/calendar/v3/calendars/cal-work/events?syncToken={work_token}"),
        None,
    )
    .await;
    let items = work["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|e| e["id"] == "ev-002" && e["status"] == "cancelled"),
        "source delta must tombstone the moved event: {items:?}"
    );
    let (_, personal) = http(
        &r,
        "GET",
        &format!("/calendar/v3/calendars/cal-personal/events?syncToken={personal_token}"),
        None,
    )
    .await;
    let items = personal["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|e| e["id"] == "ev-002" && e["status"] != "cancelled"),
        "destination delta must carry the moved event live: {items:?}"
    );

    let (status, _) = http(
        &r,
        "PATCH",
        "/calendar/v3/calendars/cal-work/events/ev-002",
        Some(json!({"summary": "stale placement"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = http(
        &r,
        "DELETE",
        "/calendar/v3/calendars/cal-work/events/ev-002",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, v) = http(
        &r,
        "GET",
        "/calendar/v3/calendars/cal-personal/events/ev-002",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["summary"], "Quarterly review");
}

/// The refusals: an unknown destination or source placement 404s, a
/// missing `destination` 400s, an event organized by someone other
/// than the account (ev-001, organized by Alice) is 403
/// `cannotChangeOrganizer` as Google answers it, and a same-calendar
/// move returns the event without advancing the sync token.
#[tokio::test]
async fn move_refusals_and_same_calendar_no_op() {
    let r = router();
    for (uri, want) in [
        (
            "/calendar/v3/calendars/cal-work/events/ev-002/move?destination=cal-nope",
            StatusCode::NOT_FOUND,
        ),
        (
            "/calendar/v3/calendars/cal-personal/events/ev-002/move?destination=cal-work",
            StatusCode::NOT_FOUND,
        ),
        (
            "/calendar/v3/calendars/cal-work/events/ev-002/move",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/calendar/v3/calendars/cal-work/events/ev-001/move?destination=cal-personal",
            StatusCode::FORBIDDEN,
        ),
        (
            "/calendar/v3/calendars/cal-work/events/ev-001/move?destination=cal-work",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let (status, v) = http(&r, "POST", uri, Some(json!({}))).await;
        assert_eq!(status, want, "{uri}: {v}");
    }
    let (_, v) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-work/events/ev-001/move?destination=cal-personal",
        Some(json!({})),
    )
    .await;
    assert_eq!(v["error"]["errors"][0]["reason"], "cannotChangeOrganizer");

    let token = sync_token(&r, "cal-work").await;
    let (status, v) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-work/events/ev-002/move?destination=cal-work",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "ev-002");
    assert_eq!(sync_token(&r, "cal-work").await, token);
}

fn router_with_lua_scenario(scenario: &str) -> saehrimnir::web::Router {
    let (fixture, dispatcher) =
        saehrimnir::lua::load_source_with_dispatcher(scenario, "@cb").unwrap();
    gcal::router(
        gcal::AppState::for_test(SharedHandles::for_test(fixture))
            .with_dispatcher(std::sync::Arc::new(dispatcher)),
    )
}

#[tokio::test]
async fn list_events_lua_callback_receives_search_query() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("gcal", "list_events", function(req)
            if req.q == nil then
                return { status = "400", message = "plain list" }
            end
            return { status = "429", message = "search: " .. req.q }
        end)
    "#;
    let r = router_with_lua_scenario(scenario);
    for (uri, code, message) in [
        ("/calendar/v3/calendars/c1/events", 400, "plain list"),
        ("/calendar/v3/calendars/c1/events?q=", 429, "search: "),
        (
            "/calendar/v3/calendars/c1/events?q=planning+%26+review",
            429,
            "search: planning & review",
        ),
    ] {
        let (status, v) = http(&r, "GET", uri, None).await;
        assert_eq!(status.as_u16(), code, "{uri}: {v}");
        assert_eq!(v["error"]["message"], message);
    }
}

/// The mutating verbs consult Lua callbacks before touching the
/// fixture, with the path segments on `req`. A quoted 4xx / 5xx status
/// becomes that HTTP status with the matching Google reason, which is
/// how a script stages the rate-limit and auth failures a client must
/// recover from after a committed move; a non-numeric status keeps the
/// 400-with-reason contract.
#[tokio::test]
async fn mutating_verbs_consult_lua_callbacks() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("gcal", "create_event", function(req)
            return { status = "quotaExceeded", message = "create " .. req.calendar }
        end)
        on("gcal", "patch_event", function(req)
            return { status = "401", message = "patch " .. req.calendar .. "/" .. req.event }
        end)
        on("gcal", "delete_event", function(req)
            return { status = "503", message = "delete " .. req.event }
        end)
        on("gcal", "move_event", function(req)
            return { status = "429", message = "move to " .. req.destination }
        end)
    "#;
    let r = router_with_lua_scenario(scenario);
    let cases = [
        (
            "POST",
            "/calendar/v3/calendars/c1/events",
            400,
            "quotaExceeded",
            "create c1",
        ),
        (
            "PATCH",
            "/calendar/v3/calendars/c1/events/e1",
            401,
            "authError",
            "patch c1/e1",
        ),
        (
            "DELETE",
            "/calendar/v3/calendars/c1/events/e1",
            503,
            "backendError",
            "delete e1",
        ),
        (
            "POST",
            "/calendar/v3/calendars/c1/events/e1/move?destination=a%26b",
            429,
            "rateLimitExceeded",
            "move to a&b",
        ),
    ];
    for (method, uri, code, reason, message) in cases {
        let body = (method != "DELETE").then(|| json!({}));
        let (status, v) = http(&r, method, uri, body).await;
        assert_eq!(status.as_u16(), code, "{method} {uri}: {v}");
        assert_eq!(v["error"]["errors"][0]["reason"], reason);
        assert_eq!(v["error"]["message"], message);
    }
}

// ── accessRole, etags and If-Match ──────────────────────────────────

fn roles_router() -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/gcal-roles.toml")).unwrap();
    gcal::router(gcal::AppState::for_test(SharedHandles::for_test(fix)))
}

/// `http` with an `If-Match` header.
async fn http_if_match(
    r: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    if_match: &str,
    body: Option<Value>,
) -> StatusCode {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::IF_MATCH, if_match)
        .body(match body {
            Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
            None => Body::empty(),
        })
        .unwrap();
    r.clone().oneshot(req).await.unwrap().status()
}

/// The calendar list serves each calendar's fixture role (owner and writer read
/// as writable), and a write the role does not allow is
/// 403 `requiredAccessLevel` on every verb; a move needs write access at
/// both ends.
#[tokio::test]
async fn access_role_is_served_and_gates_writes() {
    let r = roles_router();
    let (_, v) = http(&r, "GET", "/calendar/v3/users/me/calendarList", None).await;
    let role = |id: &str| {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()["accessRole"]
            .clone()
    };
    assert_eq!(role("cal-own"), "owner");
    assert_eq!(role("cal-team"), "writer");
    assert_eq!(role("cal-holidays"), "reader");
    assert_eq!(role("cal-boss"), "freeBusyReader");

    let create = json!({
        "summary": "x",
        "start": { "dateTime": "2026-03-10T09:00:00Z" },
        "end": { "dateTime": "2026-03-10T10:00:00Z" },
    });
    let base = "/calendar/v3/calendars";
    for (method, uri, body) in [
        (
            "POST",
            format!("{base}/cal-holidays/events"),
            Some(create.clone()),
        ),
        (
            "POST",
            format!("{base}/cal-boss/events"),
            Some(create.clone()),
        ),
        (
            "PATCH",
            format!("{base}/cal-holidays/events/ev-holiday"),
            Some(json!({"summary": "y"})),
        ),
        (
            "DELETE",
            format!("{base}/cal-holidays/events/ev-holiday"),
            None,
        ),
        (
            "POST",
            format!("{base}/cal-holidays/events/ev-holiday/move?destination=cal-own"),
            Some(json!({})),
        ),
        (
            "POST",
            format!("{base}/cal-own/events/ev-own/move?destination=cal-holidays"),
            Some(json!({})),
        ),
    ] {
        let (status, v) = http(&r, method, &uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {v}");
        assert_eq!(v["error"]["errors"][0]["reason"], "requiredAccessLevel");
    }
    // Writer writes, and a move between two writable calendars passes.
    let (status, _) = http(&r, "POST", &format!("{base}/cal-team/events"), Some(create)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = http(
        &r,
        "POST",
        &format!("{base}/cal-own/events/ev-own/move?destination=cal-team"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// The event etag moves with the event (and only with it), and PATCH /
/// DELETE honour `If-Match` with strong comparison: a stale or weak tag
/// is 412 `conditionNotMet`, the current one or a bare `*` passes.
#[tokio::test]
async fn event_etag_moves_and_if_match_is_enforced() {
    let r = roles_router();
    let uri = "/calendar/v3/calendars/cal-own/events/ev-own";
    let (_, before) = http(&r, "GET", uri, None).await;
    let etag = before["etag"].as_str().unwrap().to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    // An unrelated write leaves this etag alone.
    let (_, _) = http(
        &r,
        "PATCH",
        "/calendar/v3/calendars/cal-team/events/ev-team",
        Some(json!({"summary": "Retro v2"})),
    )
    .await;
    let (_, same) = http(&r, "GET", uri, None).await;
    assert_eq!(same["etag"], before["etag"]);

    let patch = || Some(json!({"summary": "Focus v2"}));
    for stale in ["\"nope\"", &format!("W/{etag}"), "\"*\""] {
        assert_eq!(
            http_if_match(&r, "PATCH", uri, stale, patch()).await,
            StatusCode::PRECONDITION_FAILED,
            "{stale}"
        );
    }
    assert_eq!(
        http_if_match(&r, "PATCH", uri, &etag, patch()).await,
        StatusCode::OK
    );
    let (_, after) = http(&r, "GET", uri, None).await;
    assert_ne!(
        after["etag"], before["etag"],
        "etag must move with the event"
    );
    // The old tag is now stale for DELETE too; the new one, or `*`, passes.
    assert_eq!(
        http_if_match(&r, "DELETE", uri, &etag, None).await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        http_if_match(&r, "DELETE", uri, "*", None).await,
        StatusCode::NO_CONTENT
    );
}

/// EXDATE lines are read with their parameters: a `TZID` exclusion is
/// that zone's wall clock and a DATE exclusion belongs to an all-day
/// series (refused on a timed one, where it names no occurrence). They
/// are served back parameter-less, the form clients read. A raw UNTIL
/// whose kind disagrees with the start is refused, and the served RRULE
/// lowers a DATE UNTIL beside a timed start to UTC.
#[tokio::test]
async fn recurrence_lines_read_their_value_kinds() {
    let r = roles_router();
    let url = "/calendar/v3/calendars/cal-own/events";
    let timed = |recurrence: Value| {
        json!({
            "summary": "s",
            "start": { "dateTime": "2026-03-02T09:00:00", "timeZone": "Europe/Oslo" },
            "end": { "dateTime": "2026-03-02T10:00:00", "timeZone": "Europe/Oslo" },
            "recurrence": recurrence,
        })
    };
    let (status, v) = http(
        &r,
        "POST",
        url,
        Some(timed(json!([
            "RRULE:FREQ=WEEKLY;UNTIL=20260427T070000Z",
            "EXDATE;TZID=Europe/Oslo:20260330T090000",
        ]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // 09:00 CEST on 2026-03-30 is 07:00Z.
    assert_eq!(v["recurrence"][1], "EXDATE:20260330T070000Z");
    for bad in [
        json!(["RRULE:FREQ=WEEKLY", "EXDATE;VALUE=DATE:20260330"]),
        json!(["RRULE:FREQ=WEEKLY;UNTIL=20260427"]),
        json!(["RRULE:FREQ=WEEKLY;COUNT=3;UNTIL=20260427T070000Z"]),
        json!([
            "RRULE:FREQ=WEEKLY",
            "RDATE;VALUE=PERIOD:20260401T090000Z/PT1H"
        ]),
        json!([
            "RRULE:FREQ=WEEKLY",
            "RDATE;TZID=Europe/Oslo:20260329T023000"
        ]),
        json!(["RRULE:FREQ=WEEKLY", "RDATE:20260301T090000Z"]),
        json!([
            "RRULE:FREQ=WEEKLY",
            "EXDATE;TZID=Europe/Oslo;TZID=UTC:20260330T090000"
        ]),
        json!(["RRULE:FREQ=WEEKLY", "RDATE:20260401T090000Z\r\nX-A:b"]),
        json!(["EXDATE:20260330T070000Z"]),
        json!(["EXDATE;TZID=Mars/Olympus:20260330T090000"]),
    ] {
        let (status, v) = http(&r, "POST", url, Some(timed(bad.clone()))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    let (status, v) = http(
        &r,
        "POST",
        url,
        Some(json!({
            "summary": "a",
            "start": { "date": "2026-03-02" },
            "end": { "date": "2026-03-03" },
            "recurrence": ["RRULE:FREQ=DAILY;UNTIL=20260310", "EXDATE;VALUE=DATE:20260304"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["recurrence"][0], "RRULE:FREQ=DAILY;UNTIL=20260310");
    assert_eq!(v["recurrence"][1], "EXDATE:20260304");
}

/// A stored fraction is printed on the timed `dateTime`.
#[tokio::test]
async fn timed_output_keeps_fractional_seconds() {
    let r = roles_router();
    let (status, v) = http(
        &r,
        "POST",
        "/calendar/v3/calendars/cal-own/events",
        Some(json!({
            "summary": "f",
            "start": { "dateTime": "2026-03-02T09:00:00.25Z" },
            "end": { "dateTime": "2026-03-02T10:00:00Z" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["start"]["dateTime"], "2026-03-02T09:00:00.25Z");
    assert_eq!(v["end"]["dateTime"], "2026-03-02T10:00:00Z");
}

#[tokio::test]
async fn event_write_request_log_records_bodies_and_bodyless_identifiers() {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let r = gcal::router(gcal::AppState::for_test(shared.clone()));
    let create_body = json!({"summary": "Lunch"});
    let patch_body = json!({"description": "x".repeat(4096)});
    let size = patch_body.to_string().len();
    for (method, suffix, body, expected) in [
        (
            "POST",
            "",
            Some(create_body.clone()),
            json!({"body": create_body}),
        ),
        (
            "PATCH",
            "/event-unknown",
            Some(patch_body),
            json!({"body": {"truncated": true, "size": size}}),
        ),
        ("POST", "", None, json!({"body": null})),
        ("PATCH", "/event-unknown", None, json!({"body": null})),
        (
            "DELETE",
            "/event-unknown",
            None,
            json!({"id": "event-unknown"}),
        ),
        (
            "POST",
            "/event-unknown/move?destination=cal-other",
            None,
            json!({"id": "event-unknown", "destination": "cal-other"}),
        ),
    ] {
        shared.request_log.clear();
        let uri = format!("/calendar/v3/calendars/cal%2Dpersonal/events{suffix}");
        http(&r, method, &uri, body).await;
        let (path, query) = uri
            .split_once('?')
            .map_or((uri.as_str(), None), |(p, q)| (p, Some(q)));
        let rows = shared.request_log.snapshot();
        assert_eq!(rows.len(), 2, "{method} {uri}");
        assert_eq!(rows[0].command, format!("{method} {path}"));
        assert_eq!(rows[1].command, rows[0].command);
        assert_eq!(rows[0].detail, json!({"query": query}));
        assert_eq!(rows[1].detail, expected);
    }
}
