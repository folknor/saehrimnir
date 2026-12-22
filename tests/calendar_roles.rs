#![allow(clippy::unwrap_used)]

//! The one calendar role (`Calendar::access_role`) projected and
//! enforced on every calendar listener, against
//! `fixtures/gcal-roles.toml` (one calendar per Google `accessRole`):
//! Graph `canEdit` and its 403 `ErrorAccessDenied` writes, the CalDAV
//! `current-user-privilege-set` and its `need-privileges` refusals, JMAP
//! `myRights` and its `forbidden` SetErrors. Google's own projection is
//! pinned in `tests/gcal.rs`. Also the JMAP `isOrigin` projection, and
//! the CalDAV MKCALENDAR `calendar-timezone` round trip.

use std::path::Path;

use http::{Method, Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{caldav, fixture, gcal, graph, routes, smtp};

const FIXTURE: &str = "fixtures/gcal-roles.toml";

/// Graph, JMAP and CalDAV routers over one fixture handle.
fn routers() -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    saehrimnir::web::Router,
) {
    calendar_routers(fixture::load(Path::new(FIXTURE)).unwrap())
}

fn calendar_routers(
    fixture: fixture::Fixture,
) -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    saehrimnir::web::Router,
) {
    routers_for_handles(SharedHandles::for_test(fixture))
}

fn routers_for_handles(
    handles: SharedHandles,
) -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    saehrimnir::web::Router,
) {
    (
        graph::router(graph::AppState {
            shared: handles.clone(),
        }),
        routes::router(routes::AppState {
            shared: handles.clone(),
            submission_log: smtp::SubmissionLog::default(),
            base_url: "http://localhost".into(),
        }),
        caldav::router(caldav::AppState::for_test(handles)),
    )
}

async fn send(
    r: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: String,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:0");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = r
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn json_call(
    r: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let (status, s) = send(
        r,
        method,
        uri,
        &[("content-type", "application/json")],
        if body.is_null() {
            String::new()
        } else {
            body.to_string()
        },
    )
    .await;
    let v = if s.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&s).unwrap()
    };
    (status, v)
}

async fn jmap(r: &saehrimnir::web::Router, call: Value) -> Value {
    let (_, v) = json_call(
        r,
        "POST",
        "/jmap/api",
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
            "methodCalls": [call],
        }),
    )
    .await;
    v["methodResponses"][0][1].clone()
}

#[tokio::test]
async fn calendar_defaults_scope_by_account_through_delete_recreate_and_reset() {
    let fixture = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "calendar-defaults" })
        account({ id = "primary", name = "primary@example.test", primary = true })
        account({ id = "secondary", name = "secondary@example.test" })
        calendar({ id = "primary-default", name = "Primary", is_default = true })
        calendar({ id = "secondary-first", name = "First", account_id = "secondary" })
        calendar({ id = "secondary-default", name = "Secondary", account_id = "secondary", is_default = true })
        "#,
        "@calendar-defaults",
    )
    .unwrap();
    let (graph, admin, caldav) = calendar_routers(fixture);
    let primary = "/v1.0/me/calendar";
    let secondary = "/v1.0/users/secondary/calendar";
    let collection = "/calendars/secondary/secondary-default/";
    let assert_alias = async |path: &str, id: &str, is_default: bool| {
        let (status, body) = json_call(&graph, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], id);
        assert_eq!(body["isDefaultCalendar"], is_default);
    };

    assert_alias(primary, "primary-default", true).await;
    assert_alias(secondary, "secondary-default", true).await;

    let (status, body) = send(&caldav, "DELETE", collection, &[], String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_alias(secondary, "secondary-first", false).await;

    let (status, body) = send(&caldav, "MKCALENDAR", collection, &[], String::new()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_alias(secondary, "secondary-first", false).await;
    assert_alias(primary, "primary-default", true).await;

    let (status, _) = json_call(&admin, "POST", "/test/fixture/reset", Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_alias(secondary, "secondary-default", true).await;
}

#[tokio::test]
async fn graph_addresses_a_listed_default_id_with_or_without_a_marked_default() {
    let fixture = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "calendar-default-id" })
        account({ id = "primary", name = "primary@example.test", primary = true })
        account({ id = "secondary", name = "secondary@example.test" })
        calendar({ id = "primary-first", name = "Primary" })
        calendar({ id = "secondary-first", name = "First", account_id = "secondary" })
        calendar({ id = "secondary-marked", name = "Marked", account_id = "secondary", is_default = true })
        calendar({ id = "default", name = "Literal", account_id = "secondary" })
        "#,
        "@calendar-default-id",
    )
    .unwrap();
    let (graph, _, caldav) = calendar_routers(fixture);
    let secondary = "/v1.0/users/secondary/calendars";
    let (status, list) = json_call(&graph, "GET", secondary, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["value"][1]["isDefaultCalendar"], true);
    let listed = &list["value"][2];
    assert_eq!(listed["id"], "default");
    let path = format!("{secondary}/{}", listed["id"].as_str().unwrap());
    let (status, calendar) = json_call(&graph, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&calendar, listed);
    assert_eq!(calendar["isDefaultCalendar"], false);

    let (status, calendar) = json_call(&graph, "GET", "/v1.0/me/calendar", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calendar["id"], "primary-first");

    let (status, body) = send(
        &caldav,
        "DELETE",
        "/calendars/secondary/secondary-marked/",
        &[],
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, calendar) = json_call(&graph, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&calendar, listed);
}

#[tokio::test]
async fn graph_links_keep_the_calendar_selected_before_caldav_creates_literal_default() {
    let fixture = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let (graph, _, caldav) = calendar_routers(fixture);
    let (status, calendar) = json_call(&graph, "GET", "/v1.0/me/calendar", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{calendar}");
    let selected = format!("/v1.0/me/calendars/{}", calendar["id"].as_str().unwrap());
    let window = "startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z&$top=1";
    let requests = [
        format!("{selected}/events?$top=1"),
        format!("{selected}/calendarView?{window}"),
        format!("{selected}/calendarView/delta?{window}"),
    ];
    let mut continuations = Vec::new();
    for request in &requests {
        let (status, page) = json_call(&graph, "GET", request, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["value"][0]["id"], "ev-001");
        let link = page["@odata.nextLink"].as_str().unwrap();
        continuations.push(link[link.find("/v1.0/").unwrap()..].to_string());
    }

    let (status, body) = send(
        &caldav,
        "MKCALENDAR",
        "/calendars/account-1/default/",
        &[],
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let events = "/v1.0/me/calendars/default/events";
    let (status, created) = json_call(
        &graph,
        "POST",
        events,
        json!({
            "subject": "Literal calendar event",
            "start": {"dateTime": "2026-03-10T09:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-10T10:00:00", "timeZone": "UTC"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, page) = json_call(&graph, "GET", events, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["value"].as_array().unwrap().len(), 1);
    assert_eq!(page["value"][0]["id"], created["id"]);

    for (index, path) in continuations.into_iter().enumerate() {
        assert!(path.starts_with("/v1.0/me/calendars/cal-work/"), "{path}");
        let (status, page) = json_call(&graph, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["value"][0]["id"], "ev-002");
        if index == 2 {
            let link = page["@odata.deltaLink"].as_str().unwrap();
            let path = &link[link.find("/v1.0/").unwrap()..];
            assert!(path.starts_with("/v1.0/me/calendars/cal-work/"), "{path}");
            let (status, page) = json_call(&graph, "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            assert_eq!(page["value"], json!([]));
        }
    }
}

fn restorable_calendar_fixture() -> fixture::Fixture {
    saehrimnir::lua::load_source(
        r#"
        fixture({ name = "calendar-event-visibility" })
        account({ id = "account-1", name = "test@example.com" })
        calendar({ id = "active", name = "Active", is_default = true })
        calendar({ id = "default", name = "Literal default" })
        event({ id = "single", calendar_id = "default", subject = "Single",
                start = "2026-03-10T09:00:00Z", ["end"] = "2026-03-10T10:00:00Z",
                attendees = { "test@example.com" } })
        event({ id = "series", calendar_id = "default", subject = "Series",
                start = "2026-03-10T09:00:00Z", ["end"] = "2026-03-10T10:00:00Z",
                recurrence_rule = "FREQ=DAILY;COUNT=2",
                attendees = { "test@example.com" } })
        "#,
        "@calendar-event-visibility",
    )
    .unwrap()
}

#[tokio::test]
async fn graph_mailbox_events_disappear_until_caldav_restores_their_calendar() {
    let (graph, _, caldav) = calendar_routers(restorable_calendar_fixture());
    let paths = [
        "/v1.0/me/events/single",
        "/v1.0/me/events/series_20260311T090000Z",
        "/v1.0/users/account-1/events/single",
        "/v1.0/users/account-1/events/series_20260311T090000Z",
    ];
    let mut originals = Vec::new();
    for path in paths {
        let (status, body) = json_call(&graph, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        originals.push(body);
    }

    let collection = "/calendars/account-1/default/";
    let (status, body) = send(&caldav, "DELETE", collection, &[], String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    for path in paths {
        for (method, target, request) in [
            ("GET", path.to_string(), Value::Null),
            ("PATCH", path.to_string(), json!({"subject": "Changed"})),
            (
                "POST",
                format!("{path}/accept"),
                json!({"sendResponse": false}),
            ),
            ("DELETE", path.to_string(), Value::Null),
        ] {
            let (status, body) = json_call(&graph, method, &target, request).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {target}: {body}");
            assert_eq!(body["error"]["code"], "ResourceNotFound");
        }
    }

    let (status, body) = send(&caldav, "MKCALENDAR", collection, &[], String::new()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (path, original) in paths.into_iter().zip(originals) {
        let (status, body) = json_call(&graph, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body, original, "{path}");
    }
    let (status, body) = json_call(
        &graph,
        "PATCH",
        paths[0],
        json!({"subject": "Changed after restoration"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["subject"], "Changed after restoration");
}

#[tokio::test]
async fn retained_events_follow_calendar_visibility_without_losing_sync_history() {
    let shared = SharedHandles::for_test(restorable_calendar_fixture());
    let (graph, jmap_app, caldav) = routers_for_handles(shared.clone());
    let google = gcal::router(gcal::AppState::for_test(shared.clone()));
    let caldav_path = "/calendars/account-1/default/";
    let events = "/calendar/v3/calendars/default/events";
    let occurrence = format!("{events}/series_20260311T090000Z");
    let single = format!("{events}/single");
    let account = json!({"accountId": "account-1"});
    let get = |args| json!(["CalendarEvent/get", args, "get"]);
    let changes = |since: &Value| json!(["CalendarEvent/changes", {"accountId": "account-1", "sinceState": since}, "changes"]);

    let (status, _) = json_call(
        &graph,
        "POST",
        "/v1.0/subscriptions",
        json!({
            "resource": "me/events",
            "changeType": "created,updated,deleted",
            "notificationUrl": "http://127.0.0.1:9/none",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let before = jmap(&jmap_app, get(account.clone())).await;
    assert_eq!(before["list"].as_array().unwrap().len(), 2);
    let (status, initial) = json_call(&google, "GET", events, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let resume = format!(
        "{events}?syncToken={}",
        initial["nextSyncToken"].as_str().unwrap()
    );
    let (status, original_instance) = json_call(&google, "GET", &occurrence, Value::Null).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(&caldav, "DELETE", caldav_path, &[], String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let hidden = jmap(&jmap_app, get(account.clone())).await;
    assert_eq!(hidden["list"], json!([]));
    let explicit = jmap(
        &jmap_app,
        get(json!({"accountId": "account-1", "ids": ["single", "series"]})),
    )
    .await;
    assert_eq!(explicit["notFound"], json!(["single", "series"]));
    for filter in [Value::Null, json!({"inCalendar": "default"})] {
        let query = jmap(
            &jmap_app,
            json!(["CalendarEvent/query", {
            "accountId": "account-1", "filter": filter,
        }, "query"]),
        )
        .await;
        assert_eq!(query["ids"], json!([]));
    }
    let write = jmap(
        &jmap_app,
        json!(["CalendarEvent/set", {
        "accountId": "account-1",
        "update": {
            "single": {"title": "Hidden write"},
            "series": {"calendarIds": {"active": true}},
        },
        "destroy": ["single", "series"],
    }, "write"]),
    )
    .await;
    for id in ["single", "series"] {
        assert_eq!(write["notUpdated"][id]["type"], "notFound");
        assert_eq!(write["notDestroyed"][id]["type"], "notFound");
    }
    let removed = jmap(&jmap_app, changes(&before["state"])).await;
    assert_eq!(removed["destroyed"], json!(["single", "series"]));
    assert_eq!(removed["newState"], hidden["state"]);
    let capped = jmap(
        &jmap_app,
        json!(["CalendarEvent/changes", {
        "accountId": "account-1",
        "sinceState": before["state"],
        "maxChanges": 1,
    }, "changes"]),
    )
    .await;
    assert_eq!(capped["type"], "cannotCalculateChanges");
    for item in [&single, &occurrence] {
        for (method, path, body) in [
            ("GET", item.clone(), Value::Null),
            ("PATCH", item.clone(), json!({"summary": "Hidden write"})),
            ("DELETE", item.clone(), Value::Null),
            (
                "POST",
                format!("{item}/move?destination=active"),
                Value::Null,
            ),
        ] {
            let (status, body) = json_call(&google, method, &path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
            assert_eq!(body["error"]["errors"][0]["reason"], "notFound");
        }
    }
    let (status, _) = json_call(&google, "GET", &resume, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A harness mutation can still change retained storage.
    shared.fixture.write().unwrap().mutate(|f| {
        f.events
            .iter_mut()
            .find(|e| e.id == "single")
            .unwrap()
            .subject = "Changed while hidden".into();
        fixture::MutationDiff {
            event_updated: vec!["single".into()],
            ..Default::default()
        }
    });
    let history = jmap(&jmap_app, changes(&hidden["state"])).await;
    for key in ["created", "updated", "destroyed"] {
        assert_eq!(history[key], json!([]));
    }
    assert_eq!(shared.push.graph_log().len(), 1);

    let (status, _) = send(&caldav, "MKCALENDAR", caldav_path, &[], String::new()).await;
    assert_eq!(status, StatusCode::CREATED);
    let restored = jmap(&jmap_app, changes(&hidden["state"])).await;
    assert_eq!(restored["created"], json!(["single", "series"]));
    let spanning = jmap(&jmap_app, changes(&before["state"])).await;
    assert_eq!(spanning["updated"], json!(["single", "series"]));
    assert_eq!(spanning["created"], json!([]));
    assert_eq!(spanning["destroyed"], json!([]));

    let (status, delta) = json_call(&google, "GET", &resume, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{delta}");
    assert_eq!(delta["items"].as_array().unwrap().len(), 1);
    assert_eq!(delta["items"][0]["id"], "single");
    assert_eq!(delta["items"][0]["summary"], "Changed while hidden");
    let (status, restored_instance) = json_call(&google, "GET", &occurrence, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restored_instance, original_instance);

    let log = shared.push.graph_log();
    assert_eq!(log.len(), 2);
    for (entry, kind) in log.iter().zip(["deleted", "created"]) {
        let notes = entry["body"]["value"].as_array().unwrap();
        assert_eq!(notes.len(), 2, "{entry}");
        for (note, id) in notes.iter().zip(["single", "series"]) {
            assert_eq!(note["changeType"], kind);
            assert_eq!(note["resourceData"]["id"], id);
        }
    }

    for collection in ["/calendars/account-1/active/", caldav_path] {
        let (status, _) = send(&caldav, "DELETE", collection, &[], String::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let final_state = jmap(&jmap_app, get(account)).await;
    let jmap_log = shared.push.jmap_log();
    assert_eq!(
        jmap_log.last().unwrap()["changed"]["account-1"]["CalendarEvent"],
        final_state["state"]
    );
}

#[tokio::test]
async fn graph_deleted_literal_default_never_retargets_a_write_or_delta() {
    for prefix in ["/v1.0/me", "/v1.0/users/account-1"] {
        let fixture = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
        let (graph, _, caldav) = calendar_routers(fixture);
        let collection = "/calendars/account-1/default/";
        let literal = format!("{prefix}/calendars/default");
        let events = format!("{literal}/events");
        let delta_start = format!(
            "{literal}/calendarView/delta?startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z"
        );
        let event = json!({
            "subject": "Calendar address lifecycle",
            "start": {"dateTime": "2026-03-10T09:00:00", "timeZone": "UTC"},
            "end": {"dateTime": "2026-03-10T10:00:00", "timeZone": "UTC"}
        });

        let (status, body) = send(&caldav, "MKCALENDAR", collection, &[], String::new()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, original) = json_call(&graph, "POST", &events, event.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{original}");
        let (status, page) = json_call(&graph, "GET", &delta_start, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["value"][0]["id"], original["id"]);
        let (_, delta_resume) = page["@odata.deltaLink"]
            .as_str()
            .unwrap()
            .split_once("/v1.0/")
            .unwrap();
        let delta_resume = format!("/v1.0/{delta_resume}");

        // Pause a POST after its initial lookup so the collection is
        // deleted before the handler acquires its write guard.
        let (body_started, wait_for_body) = tokio::sync::oneshot::channel();
        let (finish_body, wait_for_finish) = tokio::sync::oneshot::channel();
        let (reader, mut writer) = tokio::io::duplex(1);
        let data = event.to_string();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            writer.write_all(data.as_bytes()).await.unwrap();
            body_started.send(()).unwrap();
            wait_for_finish.await.unwrap();
        });
        let request = Request::post(&events)
            .body(Body::reader(reader, None))
            .unwrap();
        let in_flight = tokio::spawn(graph.clone().oneshot(request));
        wait_for_body.await.unwrap();

        let (status, body) = send(&caldav, "DELETE", collection, &[], String::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        finish_body.send(()).unwrap();
        assert_eq!(
            in_flight.await.unwrap().unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let (status, body) = json_call(&graph, "POST", &events, event.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["code"], "ResourceNotFound");
        for path in [&literal, &events, &delta_start, &delta_resume] {
            let (status, body) = json_call(&graph, "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        }

        let (status, selected) = json_call(
            &graph,
            "POST",
            &format!("{prefix}/calendar/events"),
            event.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{selected}");
        let (status, page) = json_call(
            &graph,
            "GET",
            &format!("{prefix}/calendars/cal-work/events"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["value"].as_array().unwrap().len(), 3);
        assert_eq!(page["value"][2]["id"], selected["id"]);

        let (status, body) = send(&caldav, "MKCALENDAR", collection, &[], String::new()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, selected_calendar) =
            json_call(&graph, "GET", &format!("{prefix}/calendar"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{selected_calendar}");
        assert_eq!(selected_calendar["id"], "cal-work");
        let (status, restored) = json_call(&graph, "POST", &events, event).await;
        assert_eq!(status, StatusCode::CREATED, "{restored}");
        let (status, page) = json_call(&graph, "GET", &events, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["value"].as_array().unwrap().len(), 2);
        assert_eq!(page["value"][0]["id"], original["id"]);
        assert_eq!(page["value"][1]["id"], restored["id"]);
        let (status, delta) = json_call(&graph, "GET", &delta_resume, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{delta}");
        assert_eq!(delta["value"].as_array().unwrap().len(), 1);
        assert_eq!(delta["value"][0]["id"], restored["id"]);
    }
}

#[tokio::test]
async fn graph_projects_can_edit_and_refuses_writes_the_role_withholds() {
    let (g, _, _) = routers();
    let (_, v) = json_call(&g, "GET", "/v1.0/me/calendars", Value::Null).await;
    let can_edit = |id: &str| {
        v["value"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()["canEdit"]
            .clone()
    };
    assert_eq!(can_edit("cal-own"), true);
    assert_eq!(can_edit("cal-team"), true);
    assert_eq!(can_edit("cal-holidays"), false);
    assert_eq!(can_edit("cal-boss"), false);

    let body = json!({
        "subject": "x",
        "start": {"dateTime": "2026-03-10T09:00:00", "timeZone": "UTC"},
        "end": {"dateTime": "2026-03-10T10:00:00", "timeZone": "UTC"},
    });
    let (s, v) = json_call(
        &g,
        "POST",
        "/v1.0/me/calendars/cal-holidays/events",
        body.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["code"], "ErrorAccessDenied");
    let (s, _) = json_call(&g, "POST", "/v1.0/me/calendars/cal-team/events", body).await;
    assert_eq!(s, StatusCode::CREATED);

    let (s, _) = json_call(
        &g,
        "PATCH",
        "/v1.0/me/events/ev-holiday",
        json!({"subject": "y"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = json_call(&g, "DELETE", "/v1.0/me/events/ev-holiday", Value::Null).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = json_call(
        &g,
        "POST",
        "/v1.0/me/events/ev-holiday/accept",
        json!({"sendResponse": false}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Nothing was changed by the refusals.
    let (_, v) = json_call(&g, "GET", "/v1.0/me/events/ev-holiday", Value::Null).await;
    assert_eq!(v["subject"], "Holiday");
    let (s, _) = json_call(
        &g,
        "PATCH",
        "/v1.0/me/events/ev-team",
        json!({"subject": "Retro 2"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

const PRIVS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:"><D:prop><D:current-user-privilege-set/></D:prop></D:propfind>"#;

fn ics(uid: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
         DTSTAMP:20260101T000000Z\r\nDTSTART:20260310T090000Z\r\nDTEND:20260310T100000Z\r\n\
         SUMMARY:x\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

#[tokio::test]
async fn caldav_privilege_set_follows_the_role_and_gates_writes() {
    let (_, _, c) = routers();
    let privs = |cal: &'static str| {
        let c = c.clone();
        async move {
            let (s, body) = send(
                &c,
                "PROPFIND",
                &format!("/calendars/account-1/{cal}/"),
                &[("Depth", "0")],
                PRIVS.into(),
            )
            .await;
            assert_eq!(s, StatusCode::MULTI_STATUS, "{body}");
            body
        }
    };
    let team = privs("cal-team").await;
    assert!(team.contains("<D:write/>"), "{team}");
    let holidays = privs("cal-holidays").await;
    assert!(holidays.contains("<D:read/>"), "{holidays}");
    assert!(!holidays.contains("<D:write"), "{holidays}");
    let boss = privs("cal-boss").await;
    assert!(boss.contains("<C:read-free-busy/>"), "{boss}");
    assert!(!boss.contains("<D:write"), "{boss}");

    // Each refusal names the privilege the write needs and the resource
    // it needs it on (RFC 3744): write-content on the event for an
    // update, bind / unbind on the calendar for adding / removing one.
    let need = |body: &str, href: &str, privilege: &str| {
        body.contains("need-privileges")
            && body.contains(&format!("<D:href>{href}</D:href>"))
            && body.contains(&format!("<D:{privilege}/>"))
    };
    let holidays_href = "/calendars/account-1/cal-holidays/";
    let ev = "/calendars/account-1/cal-holidays/ev-holiday.ics";
    let (s, b) = send(
        &c,
        "PUT",
        ev,
        &[("content-type", "text/calendar")],
        ics("ev-holiday"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(need(&b, ev, "write-content"), "{b}");
    let (s, b) = send(
        &c,
        "PUT",
        "/calendars/account-1/cal-holidays/new-1.ics",
        &[("content-type", "text/calendar")],
        ics("new-1"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(need(&b, holidays_href, "bind"), "{b}");
    let (s, b) = send(&c, "DELETE", ev, &[], String::new()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(need(&b, holidays_href, "unbind"), "{b}");
    let (s, b) = send(
        &c,
        "MOVE",
        ev,
        &[("Destination", "/calendars/account-1/cal-own/ev-holiday.ics")],
        String::new(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "source read-only");
    assert!(need(&b, holidays_href, "unbind"), "{b}");
    let (s, b) = send(
        &c,
        "MOVE",
        "/calendars/account-1/cal-team/ev-team.ics",
        &[(
            "Destination",
            "/calendars/account-1/cal-holidays/ev-team.ics",
        )],
        String::new(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "destination read-only");
    assert!(need(&b, holidays_href, "bind"), "{b}");
    // A writer writes events but may not delete the calendar itself.
    let (s, _) = send(
        &c,
        "PUT",
        "/calendars/account-1/cal-team/new-2.ics",
        &[("content-type", "text/calendar")],
        ics("new-2"),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, b) = send(
        &c,
        "DELETE",
        "/calendars/account-1/cal-team/",
        &[],
        String::new(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(need(&b, "/calendars/account-1/", "unbind"), "{b}");
    let (s, _) = send(
        &c,
        "DELETE",
        "/calendars/account-1/cal-own/",
        &[],
        String::new(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn jmap_my_rights_follow_the_role_and_gate_event_set() {
    let (_, j, _) = routers();
    let v = jmap(
        &j,
        json!(["Calendar/get", {"accountId": "account-1"}, "c0"]),
    )
    .await;
    let rights = |id: &str| {
        v["list"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()["myRights"]
            .clone()
    };
    let own = rights("cal-own");
    assert!(
        own.as_object().unwrap().values().all(|b| *b == true),
        "{own}"
    );
    let team = rights("cal-team");
    assert_eq!(team["mayWriteAll"], true);
    assert_eq!(team["mayRSVP"], true);
    assert_eq!(team["mayDelete"], false);
    assert_eq!(team["mayShare"], false);
    let holidays = rights("cal-holidays");
    assert_eq!(holidays["mayReadItems"], true);
    assert_eq!(holidays["mayWriteAll"], false);
    assert_eq!(holidays["mayWriteOwn"], false);
    assert_eq!(holidays["mayDelete"], false);
    let boss = rights("cal-boss");
    assert_eq!(boss["mayReadFreeBusy"], true);
    assert_eq!(boss["mayReadItems"], false);

    let v = jmap(
        &j,
        json!(["CalendarEvent/set", {
            "accountId": "account-1",
            "create": {
                "ro": {"calendarIds": {"cal-holidays": true}, "title": "x",
                       "start": "2026-03-10T09:00:00", "duration": "PT1H"},
                "rw": {"calendarIds": {"cal-team": true}, "title": "x",
                       "start": "2026-03-10T09:00:00", "duration": "PT1H"},
            },
            "update": {
                "ev-holiday": {"title": "y"},
                "ev-own": {"calendarIds": {"cal-holidays": true}},
                "ev-team": {"title": "Retro 2"},
            },
            "destroy": ["ev-holiday"],
        }, "c0"]),
    )
    .await;
    assert_eq!(v["notCreated"]["ro"]["type"], "forbidden", "{v}");
    assert!(v["created"]["rw"].is_object(), "{v}");
    assert_eq!(v["notUpdated"]["ev-holiday"]["type"], "forbidden", "{v}");
    assert_eq!(
        v["notUpdated"]["ev-own"]["type"], "forbidden",
        "move into read-only: {v}"
    );
    assert!(
        v["updated"].as_object().unwrap().contains_key("ev-team"),
        "{v}"
    );
    assert_eq!(v["notDestroyed"]["ev-holiday"]["type"], "forbidden", "{v}");
    let v = jmap(
        &j,
        json!(["CalendarEvent/get", {"accountId": "account-1", "ids": ["ev-own", "ev-holiday"]}, "c0"]),
    )
    .await;
    assert_eq!(v["list"][0]["calendarIds"], json!({"cal-own": true}));
    assert_eq!(v["list"][1]["title"], "Holiday");
}

/// `isOrigin` is true for an event the account organizes (its address
/// matched case-insensitively) or one with no organizer, false for an
/// invitation from someone else: a client requests
/// `sendSchedulingMessages` on an RSVP only when it reads false.
#[tokio::test]
async fn jmap_is_origin_follows_the_organizer() {
    let (_, j, _) = routers();
    let v = jmap(
        &j,
        json!(["CalendarEvent/get", {
            "accountId": "account-1",
            "ids": ["ev-hosted", "ev-invite", "ev-own"],
        }, "c0"]),
    )
    .await;
    let origin: Vec<Value> = v["list"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["isOrigin"].clone())
        .collect();
    assert_eq!(origin, vec![json!(true), json!(false), json!(true)], "{v}");
}

/// A MKCALENDAR `calendar-timezone` sets the collection zone (its TZID
/// resolved in the bundled tzdb) and is served back as submitted; one
/// that is no usable VTIMEZONE fails the whole MKCALENDAR.
#[tokio::test]
async fn caldav_mkcalendar_calendar_timezone_round_trips() {
    let (_, _, c) = routers();
    let vtz = |tzid: &str| {
        format!(
            "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTIMEZONE\nTZID:{tzid}\nBEGIN:STANDARD\n\
             DTSTART:19700101T000000\nTZOFFSETFROM:+0900\nTZOFFSETTO:+0900\nEND:STANDARD\n\
             END:VTIMEZONE\nEND:VCALENDAR\n"
        )
    };
    let mk = |tz: String| {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:set><D:prop>
<D:displayname>Tokyo</D:displayname><C:calendar-timezone>{tz}</C:calendar-timezone>
</D:prop></D:set></C:mkcalendar>"#
        )
    };
    // An unknown TZID, an empty property, an observance closed by the
    // wrong name, one missing TZOFFSETTO, one with DTSTART given twice,
    // and unusable DTSTART / offset values all fail the MKCALENDAR.
    let tokyo = vtz("Asia/Tokyo");
    let bads = [
        vtz("Mars/Olympus"),
        String::new(),
        tokyo.replace("END:STANDARD", "END:DAYLIGHT"),
        tokyo.replace("TZOFFSETTO:+0900\n", ""),
        tokyo.replace(
            "DTSTART:19700101T000000\n",
            "DTSTART:19700101T000000\n".repeat(2).as_str(),
        ),
        tokyo.replace("19700101T000000", "garbage"),
        tokyo.replace("19700101T000000", "19700101T000000Z"),
        tokyo.replace("TZOFFSETFROM:+0900", "TZOFFSETFROM:"),
        tokyo.replace("TZOFFSETTO:+0900", "TZOFFSETTO:banana"),
    ];
    for bad in bads {
        let (s, b) = send(
            &c,
            "MKCALENDAR",
            "/calendars/account-1/cal-bad/",
            &[],
            mk(bad.clone()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{bad}");
        assert!(b.contains("valid-calendar-data"), "{b}");
    }
    // Folded lines and lower-case names are well formed (RFC 5545 3.1).
    let (s, _) = send(
        &c,
        "MKCALENDAR",
        "/calendars/account-1/cal-folded/",
        &[],
        mk(vtz("Asia/Tokyo")
            .replace("TZID:Asia/Tokyo", "TZID:Asia/\n To\n kyo")
            .replace("BEGIN:STANDARD", "begin:standard")),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = send(
        &c,
        "PROPFIND",
        "/calendars/account-1/cal-bad/",
        &[("Depth", "0")],
        PRIVS.into(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "the refused MKCALENDAR created nothing"
    );

    let submitted = vtz("Asia/Tokyo");
    let (s, _) = send(
        &c,
        "MKCALENDAR",
        "/calendars/account-1/cal-tokyo/",
        &[],
        mk(submitted.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, b) = send(
        &c,
        "PROPFIND",
        "/calendars/account-1/cal-tokyo/",
        &[("Depth", "0")],
        r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><C:calendar-timezone/></D:prop></D:propfind>"#
            .into(),
    )
    .await;
    assert!(
        b.contains(&format!(
            "<C:calendar-timezone>{submitted}</C:calendar-timezone>"
        )),
        "{b}"
    );
    // The zone frames the new calendar's all-day dates: a DATE event on
    // 10 May is under way at 9 May 15:30Z in Tokyo.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\n\
               UID:ev-day\r\nDTSTAMP:20260101T000000Z\r\nDTSTART;VALUE=DATE:20260510\r\n\
               DTEND;VALUE=DATE:20260511\r\nSUMMARY:Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let (s, _) = send(
        &c,
        "PUT",
        "/calendars/account-1/cal-tokyo/ev-day.ics",
        &[("content-type", "text/calendar")],
        ics.into(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, b) = send(
        &c,
        "REPORT",
        "/calendars/account-1/cal-tokyo/",
        &[("Depth", "1"), ("content-type", "application/xml")],
        r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
    <C:time-range start="20260509T153000Z" end="20260509T154500Z"/>
  </C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#
            .into(),
    )
    .await;
    assert_eq!(s, StatusCode::MULTI_STATUS, "{b}");
    assert!(b.contains("ev-day.ics"), "{b}");
}
