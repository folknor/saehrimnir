#![allow(clippy::unwrap_used)]

//! JMAP calendar integration tests against the
//! `fixtures/graph-calendar-small.toml` scenario.
//!
//! Coverage: session capability advertisement, `Calendar/get`,
//! `CalendarEvent/get`, `CalendarEvent/changes` against the seed
//! state, `CalendarEvent/set` create / update / destroy, and a
//! cross-protocol assertion that a JMAP create surfaces in Graph
//! `calendarView/delta`.

use std::path::Path;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, graph, routes, smtp};

fn router() -> axum::Router {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Two routers (JMAP + Graph) sharing one fixture handle. Used to
/// assert that a JMAP mutation surfaces in a Graph delta call.
fn cross_protocol_routers() -> (axum::Router, axum::Router) {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared_handles = SharedHandles::for_test(fix);
    let jmap_state = routes::AppState {
        shared: shared_handles.clone(),
        submission_log: smtp::SubmissionLog::default(),
        base_url: "http://localhost".into(),
    };
    let graph_state = graph::AppState {
        shared: shared_handles,
    };
    (routes::router(jmap_state), graph::router(graph_state))
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn graph_get(r: &axum::Router, uri: &str) -> Value {
    let resp = r
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
    body_json(resp).await
}

async fn jmap_call(r: &axum::Router, method: &str, args: Value) -> Value {
    let req_body = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:calendars"
        ],
        "methodCalls": [[method, args, "c0"]],
    });
    let resp = r
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    v["methodResponses"][0].clone()
}

#[tokio::test]
async fn calendar_event_query_applies_comparators_before_paging() {
    let r = router();
    let page = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({
            "accountId": "account-1",
            "sort": [{"property": "start", "isAscending": false}],
            "anchor": "ev-002",
            "anchorOffset": 1,
            "limit": 1,
            "calculateTotal": true,
        }),
    )
    .await;
    assert_eq!(page[1]["position"], 1);
    assert_eq!(page[1]["ids"], json!(["ev-001"]));
    assert_eq!(page[1]["total"], 2);

    let created = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "create": {
            "tie": {"calendarIds": {"cal-work": true}, "start": "2026-01-15T09:00:00"}
        }}),
    )
    .await;
    let id = created[1]["created"]["tie"]["id"].as_str().unwrap();
    let sorted = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({
            "accountId": "account-1",
            "sort": [
                {"property": "recurrenceId", "isAscending": false},
                {"property": "start"},
                {"property": "uid", "isAscending": false, "collation": "i;octet"},
            ],
        }),
    )
    .await;
    assert_eq!(sorted[1]["ids"], json!([id, "ev-001", "ev-002"]));

    for sort in [Value::Null, json!([]), json!([{"property": "start"}])] {
        let default_order = jmap_call(
            &r,
            "CalendarEvent/query",
            json!({"accountId": "account-1", "sort": sort}),
        )
        .await;
        assert_eq!(default_order[1]["ids"], json!(["ev-001", id, "ev-002"]));
    }
}

#[tokio::test]
async fn calendar_event_query_uid_sort_uses_collation_and_stable_ties() {
    let mut fixture = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    fixture.events[0].id = "A".into();
    fixture.events[1].id = "a".into();
    let r = routes::router(routes::AppState::for_test(SharedHandles::for_test(fixture)));
    for (sort, ids) in [
        (
            json!({"property": "uid", "isAscending": false}),
            json!(["A", "a"]),
        ),
        (
            json!({"property": "uid", "isAscending": false, "collation": "i;ascii-casemap"}),
            json!(["A", "a"]),
        ),
        (
            json!({"property": "uid", "isAscending": false, "collation": "i;octet"}),
            json!(["a", "A"]),
        ),
    ] {
        let resp = jmap_call(
            &r,
            "CalendarEvent/query",
            json!({"accountId": "account-1", "sort": [sort]}),
        )
        .await;
        assert_eq!(resp[1]["ids"], ids);
    }
}

#[tokio::test]
async fn calendar_event_query_rejects_malformed_arguments_and_unsupported_sort() {
    let r = router();
    for (argument, value, error) in [
        ("timeZone", Value::Null, "invalidArguments"),
        ("calculateTotal", Value::Null, "invalidArguments"),
        ("calculateTotal", json!("true"), "invalidArguments"),
        ("sort", json!({}), "invalidArguments"),
        ("sort", json!(["start"]), "invalidArguments"),
        ("sort", json!([{"property": false}]), "invalidArguments"),
        (
            "sort",
            json!([{"property": "start", "isAscending": null}]),
            "invalidArguments",
        ),
        (
            "sort",
            json!([{"property": "uid", "collation": 5}]),
            "invalidArguments",
        ),
        (
            "sort",
            json!([{"property": "start"}, {"property": "created"}]),
            "unsupportedSort",
        ),
        (
            "sort",
            json!([{"property": "uid", "collation": "unknown"}]),
            "unsupportedSort",
        ),
    ] {
        let mut args = json!({"accountId": "account-1"});
        args[argument] = value;
        let resp = jmap_call(&r, "CalendarEvent/query", args).await;
        assert_eq!(resp[0], "error", "{argument}: {resp}");
        assert_eq!(resp[1]["type"], error, "{argument}: {resp}");
    }
}

#[tokio::test]
async fn calendar_event_set_refuses_malformed_whole_maps_atomically() {
    let r = router();
    let before = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    for (property, value) in [
        ("calendarIds", json!({"cal-work": true, "cal-home": false})),
        ("locations", json!({"a": {"name": "A"}, "b": {"name": "B"}})),
        (
            "locations",
            json!({"a": {"name": "A", "coordinates": "geo:0,0"}}),
        ),
        (
            "alerts",
            json!({"a": {"trigger": {"@type": "OffsetTrigger", "offset": "PT1S", "relativeTo": false}}}),
        ),
        (
            "alerts",
            json!({"a": {"trigger": {"@type": "OffsetTrigger", "offset": "PT0.5S"}}}),
        ),
        (
            "alerts",
            json!({"a": {"trigger": {"@type": "AbsoluteTrigger", "when": "2100-01-01T00:00:00Z"}}}),
        ),
        ("useDefaultAlerts", json!(true)),
        ("participants", json!(0)),
        (
            "participants",
            json!({"valid": {"email": "good@example.test"}, "bad": false}),
        ),
        ("participants", json!({"bad": {}})),
        (
            "participants",
            json!({"bad": {"calendarAddress": "mailto:a%XZ@example.test"}}),
        ),
        (
            "participants",
            json!({"bad": {"email": "a@example.test", "roles": {"owner": false}}}),
        ),
        (
            "participants",
            json!({"bad": {"email": "a@example.test", "participationStatus": "tentativelyAccepted"}}),
        ),
        (
            "participants",
            json!({
                "one": {"email": "a@example.test", "roles": {"owner": true}},
                "two": {"email": "b@example.test", "roles": {"owner": true}}
            }),
        ),
    ] {
        let mut create = json!({"calendarIds": {"cal-work": true}, "start": "2026-01-15T09:00:00"});
        create[property] = value.clone();
        let result = jmap_call(
            &r,
            "CalendarEvent/set",
            json!({
                "accountId": "account-1",
                "create": {"bad": create},
                "update": {"ev-001": {"title": "must not land", (property): value}}
            }),
        )
        .await;
        for error in [
            &result[1]["notCreated"]["bad"],
            &result[1]["notUpdated"]["ev-001"],
        ] {
            assert_eq!(error["type"], "invalidProperties", "{result}");
            assert_eq!(error["properties"], json!([property]));
        }
    }
    let after = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    assert_eq!(before, after);
}

#[tokio::test]
async fn calendar_event_set_projects_whole_maps_and_keeps_supported_alerts() {
    let r = router();
    let maps = json!({
        "locations": {"room": {"name": "Room A"}},
        "alerts": {"reminder": {"trigger": {
            "@type": "OffsetTrigger", "offset": "+P1W2DT1H1S", "relativeTo": "end"
        }}},
        "participants": {
            "owner": {"email": "host@example.test", "roles": {"owner": true}, "participationStatus": "tentative"},
            "guest": {"email": "guest@example.test", "roles": {"optional": true}}
        }
    });
    let mut create = maps.clone();
    create["calendarIds"] = json!({"cal-work": true});
    create["start"] = json!("2026-01-15T09:00:00");
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "create": {"new": create}}),
    )
    .await;
    let created = &response[1]["created"]["new"];
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["locations"]["loc1"]["name"], "Room A");
    assert_eq!(
        created["alerts"]["alert1"]["trigger"]["offset"],
        "+P9DT1H0M1S"
    );
    assert_eq!(
        created["participants"]["org"]["participationStatus"],
        "tentative"
    );

    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {(id): maps}}),
    )
    .await;
    let got = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": [id]}),
    )
    .await;
    for name in ["locations", "alerts", "participants"] {
        let canonical = &got[1]["list"][0][name];
        assert_eq!(created[name], *canonical);
        assert_eq!(response[1]["updated"][id][name], *canonical);
    }

    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {
            (id): {"alerts": {}, "locations": null, "participants": {}}
        }}),
    )
    .await;
    assert_eq!(
        response[1]["updated"][id],
        json!({"alerts": null, "participants": null})
    );
    let got = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": [id]}),
    )
    .await;
    for name in ["locations", "alerts", "participants"] {
        assert!(got[1]["list"][0].get(name).is_none());
    }
}

#[tokio::test]
async fn calendar_event_set_keeps_read_back_alert_order_after_a_deletion() {
    let r = router();
    let mut alerts = serde_json::Map::new();
    for n in 1..=11 {
        alerts.insert(format!("alert{n}"), json!({
            "@type": "Alert", "action": "display",
            "trigger": {"@type": "OffsetTrigger", "offset": format!("PT{n}M"), "relativeTo": "start"}
        }));
    }
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {
            "ev-001": {"alerts": alerts}
        }}),
    )
    .await;
    assert_eq!(response[1]["updated"]["ev-001"], Value::Null);

    alerts.remove("alert3");
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {
            "ev-001": {"alerts": alerts}
        }}),
    )
    .await;
    let projected = &response[1]["updated"]["ev-001"]["alerts"];
    assert_eq!(projected["alert3"]["trigger"]["offset"], "PT4M");
    assert_eq!(projected["alert9"]["trigger"]["offset"], "PT10M");
    assert_eq!(projected["alert10"]["trigger"]["offset"], "PT11M");
}

#[tokio::test]
async fn calendar_event_set_echoes_occurrence_map_changes_with_their_enclosing_property() {
    let r = router();
    let key = "2026-02-02T14:00:00";
    let write = json!({
        "title": "Preserved title",
        "alerts": {"a": {"trigger": {"@type": "AbsoluteTrigger", "when": "2026-02-01T14:00:00Z"}}},
        "participants": {"guest": {"email": "guest@example.test"}}
    });
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {
            "ev-002": {(format!("recurrenceOverrides/{key}")): write}
        }}),
    )
    .await;
    let got = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-002"]}),
    )
    .await;
    let overrides = &got[1]["list"][0]["recurrenceOverrides"];
    assert_eq!(overrides[key]["title"], "Preserved title");
    assert_eq!(
        overrides[key]["alerts"]["alert1"]["trigger"]["when"],
        "2026-02-01T14:00:00Z"
    );
    assert_eq!(
        response[1]["updated"]["ev-002"]["recurrenceOverrides"],
        *overrides
    );
}

#[tokio::test]
async fn calendar_participant_mailto_round_trips_one_mailbox() {
    let address = "o'jos\u{e9}%tag@example.test";
    let mut fixture = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    fixture.accounts[0].name = address.into();
    let r = routes::router(routes::AppState::for_test(SharedHandles::for_test(fixture)));
    let uri = "mailto:o'jos%C3%A9%25tag@example.test";
    let result = jmap_call(&r, "CalendarEvent/set", json!({
        "accountId": "account-1",
        "update": {"ev-001": {"participants": {
            "p1": {"calendarAddress": uri, "email": "other@example.test", "roles": {"owner": true}}
        }}}
    })).await;
    assert!(result[1]["notUpdated"].is_null(), "{result}");

    let result = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    let participants = result[1]["list"][0]["participants"].as_object().unwrap();
    let participant = participants.values().next().unwrap();
    assert_eq!(participants.len(), 1);
    assert_eq!(participant["calendarAddress"], uri);
    assert_eq!(participant["sendTo"]["imip"], uri);
    assert_eq!(participant["email"], address);
    assert_eq!(result[1]["list"][0]["isOrigin"], true);
    let identity = jmap_call(
        &r,
        "ParticipantIdentity/get",
        json!({"accountId": "account-1"}),
    )
    .await;
    assert_eq!(identity[1]["list"][0]["calendarAddress"], uri);
}

#[tokio::test]
async fn calendar_event_query_filters_by_calendar_and_range() {
    // Range reads combine the calendar and time predicates. The server
    // selects candidate ids before a client can hydrate and prune them.
    let r = router();

    // inCalendar only: both cal-work events, sorted by start.
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({
            "accountId": "account-1",
            "filter": { "operator": "AND", "conditions": [ { "inCalendar": "cal-work" } ] },
            "calculateTotal": true,
        }),
    )
    .await;
    assert_eq!(resp[0], "CalendarEvent/query");
    assert_eq!(resp[1]["ids"], json!(["ev-001", "ev-002"]));
    assert_eq!(resp[1]["total"], 2);

    // after/before narrows to the January event.
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({
            "accountId": "account-1",
            "filter": { "operator": "AND", "conditions": [
                { "inCalendar": "cal-work" },
                { "after": "2026-01-01T00:00:00" },
                { "before": "2026-01-31T00:00:00" },
            ] },
            "calculateTotal": true,
        }),
    )
    .await;
    assert_eq!(resp[1]["ids"], json!(["ev-001"]));
    assert_eq!(resp[1]["total"], 1);

    // The bounds are LocalDateTime only: a UTCDate or a unix integer is
    // the wrong type and is refused, not read as UTC.
    for bad in [json!("2026-01-01T00:00:00Z"), json!(0)] {
        let resp = jmap_call(
            &r,
            "CalendarEvent/query",
            json!({ "accountId": "account-1", "filter": { "after": bad } }),
        )
        .await;
        assert_eq!(resp[0], "error", "{bad}");
        assert_eq!(resp[1]["type"], "invalidArguments", "{bad}");
    }

    // The bounds are read in the query's `timeZone`. ev-001 runs
    // 09:00-09:15Z on 2026-01-15; 23:00-23:10 that day in
    // Pacific/Kiritimati (UTC+14) is 09:00-09:10Z, so it matches there
    // and not when the same digits are read as UTC.
    let window = json!({ "after": "2026-01-15T23:00:00", "before": "2026-01-15T23:10:00" });
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({ "accountId": "account-1", "timeZone": "Pacific/Kiritimati", "filter": window }),
    )
    .await;
    assert_eq!(resp[1]["ids"], json!(["ev-001"]));
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({ "accountId": "account-1", "filter": window }),
    )
    .await;
    assert_eq!(resp[1]["ids"], json!([]));
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({ "accountId": "account-1", "timeZone": "Mars/Olympus" }),
    )
    .await;
    assert_eq!(resp[1]["type"], "invalidArguments");

    // text matches the subject of the February event.
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({ "accountId": "account-1", "filter": { "text": "quarterly" } }),
    )
    .await;
    assert_eq!(resp[1]["ids"], json!(["ev-002"]));
}

#[tokio::test]
async fn calendar_event_query_requires_unexpanded_mode() {
    let fix = fixture::load(Path::new("fixtures/calendar-occurrences.toml")).unwrap();
    let r = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let mut args = json!({
        "accountId": "account-1",
        "filter": {
            "inCalendar": "cal-1",
            "after": "2026-03-29T05:30:00",
            "before": "2026-03-29T05:40:00",
        },
    });
    let omitted = jmap_call(&r, "CalendarEvent/query", args.clone()).await;
    assert_eq!(omitted[0], "CalendarEvent/query");
    assert_eq!(omitted[1]["ids"], json!(["ev-daily", "ev-night"]));

    args["expandRecurrences"] = json!(false);
    assert_eq!(
        jmap_call(&r, "CalendarEvent/query", args.clone()).await,
        omitted
    );

    args["expandRecurrences"] = json!(true);
    let expanded = jmap_call(&r, "CalendarEvent/query", args.clone()).await;
    assert_eq!(expanded[0], "error");
    assert_eq!(expanded[1]["type"], "cannotCalculateOccurrences");
    assert_eq!(
        expanded[1]["description"],
        "Expanded CalendarEvent queries are unsupported"
    );
    args["filter"]["before"] = args["filter"]["after"].clone();
    assert_eq!(
        jmap_call(&r, "CalendarEvent/query", args.clone()).await,
        expanded
    );

    for invalid in [Value::Null, json!("true"), json!(1)] {
        args["expandRecurrences"] = invalid;
        let malformed = jmap_call(&r, "CalendarEvent/query", args.clone()).await;
        assert_eq!(malformed[0], "error");
        assert_eq!(malformed[1]["type"], "invalidArguments");
    }
}

#[tokio::test]
async fn calendar_event_query_pages_nested_filters_and_validates_all_branches() {
    let r = router();
    let nested = json!({"operator": "OR", "conditions": [
        {"operator": "NOT", "conditions": [{"text": "quarterly"}]},
        {"text": "quarterly"}
    ]});
    let page = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({
            "accountId": "account-1", "filter": nested, "limit": 1,
            "anchor": "ev-001", "anchorOffset": 1, "position": 99, "calculateTotal": true
        }),
    )
    .await;
    assert_eq!(page[1]["ids"], json!(["ev-002"]));
    assert_eq!(page[1]["position"], 1);
    assert_eq!(page[1]["total"], 2);

    for (filter, error) in [
        (
            json!({"operator": "XOR", "conditions": []}),
            "invalidArguments",
        ),
        (
            json!({"operator": "AND", "conditions": [], "text": "quarterly"}),
            "invalidArguments",
        ),
        (
            json!({"operator": "OR", "conditions": [{}, {"newProp": true}]}),
            "unsupportedFilter",
        ),
    ] {
        let result = jmap_call(
            &r,
            "CalendarEvent/query",
            json!({
                "accountId": "account-1", "filter": filter
            }),
        )
        .await;
        assert_eq!(result[1]["type"], error, "{result}");
    }
    let result = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({
            "accountId": "account-1", "filter": {"text": "quarterly"}, "anchor": "ev-001"
        }),
    )
    .await;
    assert_eq!(result[1]["type"], "anchorNotFound");
}

#[tokio::test]
async fn calendar_event_query_compares_civil_labels_across_clock_changes() {
    let r = router();
    let created = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "first": {"calendarIds": {"cal-work": true}, "title": "Fold first",
                    "start": "2026-10-25T00:45:00", "timeZone": "UTC", "duration": "PT0S"},
                "second": {"calendarIds": {"cal-work": true}, "title": "Fold second",
                    "start": "2026-10-25T01:15:00", "timeZone": "UTC", "duration": "PT0S"},
                "gap": {"calendarIds": {"cal-work": true}, "title": "Gap",
                    "start": "2026-03-29T01:05:00", "timeZone": "UTC", "duration": "PT0S"}
            }
        }),
    )
    .await;
    let query = |filter| {
        jmap_call(
            &r,
            "CalendarEvent/query",
            json!({
                "accountId": "account-1", "timeZone": "Europe/Oslo", "filter": filter
            }),
        )
    };
    let second = created[1]["created"]["second"]["id"].as_str().unwrap();
    let gap = created[1]["created"]["gap"]["id"].as_str().unwrap();
    let result = query(json!({"text": "Fold", "before": "2026-10-25T02:30:00"})).await;
    assert_eq!(result[1]["ids"], json!([second]));
    let result = query(json!({"text": "Fold", "before": "2026-10-25T02:15:00"})).await;
    assert_eq!(result[1]["ids"], json!([]));
    let result = query(json!({"text": "Fold", "after": "2026-10-25T02:45:00"})).await;
    assert_eq!(result[1]["ids"], json!([]));
    let result = query(json!({
        "text": "Gap", "after": "2026-03-29T02:45:00", "before": "2026-03-29T03:15:00"
    }))
    .await;
    assert_eq!(result[1]["ids"], json!([gap]));
}

#[tokio::test]
async fn calendar_event_query_places_floating_duration_in_query_zone() {
    let fix = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let dav = saehrimnir::caldav::router(saehrimnir::caldav::AppState {
        shared: shared.clone(),
    });
    let jmap = routes::router(routes::AppState::for_test(shared));
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:floating-gap\r\n\
                DTSTART:20260329T013000\r\nDURATION:PT1H\r\nSUMMARY:Floating gap\r\n\
                END:VEVENT\r\nEND:VCALENDAR\r\n";
    let response = dav
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/calendars/account-1/cal-work/floating-gap.ics")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let query = |zone| {
        jmap_call(
            &jmap,
            "CalendarEvent/query",
            json!({
                "accountId": "account-1", "timeZone": zone,
                "filter": {"text": "Floating gap", "after": "2026-03-29T03:00:00"}
            }),
        )
    };
    let oslo = query("Europe/Oslo").await;
    assert_eq!(oslo[1]["ids"], json!(["floating-gap"]));
    let utc = query("Etc/UTC").await;
    assert_eq!(utc[1]["ids"], json!([]));
}

#[tokio::test]
async fn session_advertises_calendars_when_fixture_has_calendars() {
    let resp = router()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    let caps = v["capabilities"].as_object().unwrap();
    assert!(caps.contains_key("urn:ietf:params:jmap:calendars"));
    let acct = &v["accounts"]["account-1"]["accountCapabilities"]["urn:ietf:params:jmap:calendars"];
    assert_eq!(
        acct,
        &json!({
            "minDateTime": "1970-01-01T00:00:00Z",
            "maxDateTime": "2099-12-31T23:59:59Z",
            "maxCalendarsPerEvent": 1,
            "maxExpandedQueryDuration": "PT0S",
            "maxParticipantsPerEvent": 256,
            "mayCreateCalendar": false,
        })
    );
    assert_eq!(
        v["primaryAccounts"]["urn:ietf:params:jmap:calendars"],
        "account-1"
    );
}

#[tokio::test]
async fn calendar_event_set_enforces_advertised_date_bounds() {
    let r = router();
    let mut create = json!({});
    for (key, start, zone, all_day) in [
        ("min", "1970-01-01T00:00:00", "Etc/UTC", false),
        ("lastDay", "2099-12-31T00:00:00", "Etc/UTC", true),
        ("early", "1970-01-01T00:00:00", "Asia/Tokyo", false),
        ("late", "2099-12-31T23:59:59.5", "Etc/UTC", false),
    ] {
        create[key] = json!({
            "calendarIds": {"cal-work": true}, "start": start, "timeZone": zone,
            "showWithoutTime": all_day,
        });
    }
    let call = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "create": create}),
    )
    .await;
    assert!(call[1]["created"]["lastDay"]["id"].is_string(), "{call}");
    let min = call[1]["created"]["min"]["id"].as_str().unwrap();
    for key in ["early", "late"] {
        assert_eq!(
            call[1]["notCreated"][key]["type"], "invalidProperties",
            "{call}"
        );
        assert_eq!(call[1]["notCreated"][key]["properties"], json!(["start"]));
    }
    let update = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "update": {
            (min): {"timeZone": "Asia/Tokyo"},
            "ev-001": {"recurrenceRules": [{"frequency": "daily", "until": "2100-01-01T00:00:00"}]},
            "ev-002": {"recurrenceOverrides": {"2100-01-01T14:00:00": {}}},
        }}),
    )
    .await;
    assert_eq!(update[1]["oldState"], update[1]["newState"]);
    for (id, property) in [
        (min, "start"),
        ("ev-001", "recurrenceRules"),
        ("ev-002", "recurrenceOverrides"),
    ] {
        assert_eq!(
            update[1]["notUpdated"][id]["type"], "invalidProperties",
            "{update}"
        );
        assert_eq!(update[1]["notUpdated"][id]["properties"], json!([property]));
    }
}

#[tokio::test]
async fn calendar_event_set_keeps_out_of_range_data_editable() {
    let mut fixture = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let event = fixture
        .events
        .iter_mut()
        .find(|event| event.id == "ev-001")
        .unwrap();
    event.start = "1960-01-15T09:00:00Z".parse().unwrap();
    event.end = "1960-01-15T09:15:00Z".parse().unwrap();
    let extras = (0..256)
        .map(|n| {
            let mut attendee = event.participants[0].clone();
            attendee.address = saehrimnir::fixture::CalendarAddress::from_mailbox(
                format!("extra{n}@example.test"),
                None,
            )
            .unwrap();
            attendee
        })
        .collect::<Vec<_>>();
    event.participants.extend(extras);
    event.recurrence_rule = Some("FREQ=DAILY;COUNT=2".into());
    event.overrides.insert(
        saehrimnir::recurrence::Stamp::Utc(event.start),
        saehrimnir::recurrence::EventOverride {
            participants: Some(Vec::new()),
            ..Default::default()
        },
    );
    let r = routes::router(routes::AppState::for_test(SharedHandles::for_test(fixture)));
    let before = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    let attendees = before[1]["list"][0]["participants"].as_object().unwrap();
    let id = attendees
        .iter()
        .find(|(_, participant)| participant["calendarAddress"] == "mailto:bob@example.com")
        .unwrap()
        .0;
    let rsp = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1", "update": {"ev-001": {
                (format!("participants/{id}/participationStatus")): "declined"
            }},
        }),
    )
    .await;
    assert!(
        rsp[1]["updated"]
            .as_object()
            .unwrap()
            .contains_key("ev-001"),
        "{rsp}"
    );
    let move_date = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1", "update": {"ev-001": {"start": "1960-01-16T09:00:00"}},
        }),
    )
    .await;
    assert_eq!(
        move_date[1]["notUpdated"]["ev-001"]["properties"],
        json!(["start"])
    );
    let remove_override = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1", "update": {"ev-001": {"recurrenceOverrides": null}},
        }),
    )
    .await;
    assert_eq!(
        remove_override[1]["notUpdated"]["ev-001"]["properties"],
        json!(["recurrenceOverrides"])
    );
}

fn participant_payload(count: usize) -> Value {
    Value::Object(
        (0..count)
            .map(|n| {
                let mut participant =
                    json!({"calendarAddress": format!("mailto:p{n}@example.test")});
                if n == 0 {
                    participant["roles"] = json!({"owner": true});
                }
                (format!("p{n}"), participant)
            })
            .collect(),
    )
}

#[tokio::test]
async fn calendar_event_set_limits_master_and_override_participants() {
    let r = router();
    let call = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1", "create": {
                "atLimit": {
                    "calendarIds": {"cal-work": true},
                    "start": "2026-01-15T09:00:00",
                    "participants": participant_payload(256),
                },
                "tooMany": {
                    "calendarIds": {"cal-work": true},
                    "start": "2026-01-15T09:00:00",
                    "participants": participant_payload(257),
                },
            },
        }),
    )
    .await;
    let id = call[1]["created"]["atLimit"]["id"].as_str().unwrap();
    assert_eq!(
        call[1]["notCreated"]["tooMany"]["type"],
        "invalidProperties"
    );
    assert_eq!(
        call[1]["notCreated"]["tooMany"]["properties"],
        json!(["participants"])
    );

    let mut attendees = participant_payload(257);
    attendees["p0"].as_object_mut().unwrap().remove("roles");
    let update = jmap_call(&r, "CalendarEvent/set", json!({
        "accountId": "account-1", "update": {
            (id): {"participants": participant_payload(257)},
            "ev-002": {"recurrenceOverrides": {"2026-02-02T14:00:00": {"participants": attendees}}},
        },
    })).await;
    assert_eq!(update[1]["oldState"], update[1]["newState"]);
    for (id, property) in [(id, "participants"), ("ev-002", "recurrenceOverrides")] {
        assert_eq!(
            update[1]["notUpdated"][id]["type"], "invalidProperties",
            "{update}"
        );
        assert_eq!(update[1]["notUpdated"][id]["properties"], json!([property]));
    }
}

#[tokio::test]
async fn calendar_get_returns_all_calendars() {
    let r = router();
    let resp = jmap_call(&r, "Calendar/get", json!({"accountId": "account-1"})).await;
    assert_eq!(resp[0], "Calendar/get");
    let body = &resp[1];
    let list = body["list"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["id"], "cal-work");
    assert_eq!(list[0]["name"], "Work");
    assert_eq!(list[0]["isDefault"], true);
    assert_eq!(list[0]["color"], "lightBlue");
    assert_eq!(list[0]["myRights"]["mayWriteAll"], true);
    assert_eq!(list[1]["id"], "cal-personal");
    assert_eq!(list[1]["isDefault"], false);
}

#[tokio::test]
async fn calendar_get_filters_by_ids_and_reports_not_found() {
    let r = router();
    let resp = jmap_call(
        &r,
        "Calendar/get",
        json!({"accountId": "account-1", "ids": ["cal-work", "cal-bogus"]}),
    )
    .await;
    let body = &resp[1];
    let list = body["list"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "cal-work");
    assert_eq!(body["notFound"], json!(["cal-bogus"]));
}

#[tokio::test]
async fn calendar_event_get_emits_jscalendar_shape() {
    let r = router();
    let resp = jmap_call(&r, "CalendarEvent/get", json!({"accountId": "account-1"})).await;
    let body = &resp[1];
    let list = body["list"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    let ev = &list[0];
    assert_eq!(ev["@type"], "Event");
    assert_eq!(ev["id"], "ev-001");
    assert_eq!(ev["uid"], "ev-001");
    assert_eq!(ev["calendarIds"]["cal-work"], true);
    assert_eq!(ev["title"], "Standup");
    assert_eq!(ev["start"], "2026-01-15T09:00:00");
    assert_eq!(ev["duration"], "PT15M");
    assert_eq!(ev["timeZone"], "UTC");
    assert_eq!(ev["status"], "confirmed");
    assert_eq!(ev["locations"]["loc1"]["name"], "Conf Room A");
    let parts = ev["participants"].as_object().unwrap();
    let org = parts.get("org").unwrap();
    assert_eq!(org["email"], "alice@example.com");
    assert_eq!(org["sendTo"]["imip"], "mailto:alice@example.com");
    assert_eq!(org["roles"]["owner"], true);
    assert_eq!(parts.len(), 3); // organizer + 2 attendees
}

/// The JMAP RSVP path-patch trap. An RSVP does NOT replace the
/// whole `participants` object; the client sends a single path-keyed property
/// `participants/{id}/participationStatus` inside `CalendarEvent/set`
/// `update`. The mock's update handler used to match only a whole
/// `participants` key and silently ignore unknown keys - returning
/// `updated` success while recording nothing (a false success). This
/// pins that the path patch is applied and round-trips: the addressed
/// participant's status moves, and the untouched one does not. The id
/// is read back from `/get`, as a client does, never assumed.
#[tokio::test]
async fn calendar_event_set_applies_participant_path_patch() {
    let r = router();
    // ev-001 has bob and carol as attendees, both needs-action.
    let bob = participant_id(&r, "bob@example.com").await;
    let updated = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {
                "ev-001": { format!("participants/{bob}/participationStatus"): "accepted" }
            }
        }),
    )
    .await;
    assert_eq!(updated[0], "CalendarEvent/set");
    let updated_obj = updated[1]["updated"].as_object().unwrap();
    assert!(
        updated_obj.contains_key("ev-001"),
        "ev-001 not reported updated: {:?}",
        updated[1]
    );

    // The addressed participant is now accepted; carol is not.
    let parts = participants(&r).await;
    assert_eq!(parts[&bob]["participationStatus"], "accepted");
    assert_eq!(parts[&bob]["email"], "bob@example.com");
    let carol = participant_id(&r, "carol@example.com").await;
    assert_eq!(parts[&carol]["participationStatus"], "needs-action");
}

async fn participants(r: &axum::Router) -> serde_json::Map<String, Value> {
    let resp = jmap_call(
        r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    resp[1]["list"][0]["participants"]
        .as_object()
        .unwrap()
        .clone()
}

async fn participant_id(r: &axum::Router, email: &str) -> String {
    participants(r)
        .await
        .into_iter()
        .find(|(_, p)| p["email"] == email)
        .map(|(id, _)| id)
        .unwrap_or_else(|| panic!("no participant {email}"))
}

/// A participant id names the same attendee across a list rewrite: once
/// an earlier attendee is removed, the id a client read before still
/// addresses carol, not whoever moved into carol's position. Ids are in
/// the RFC 8984 `Id` alphabet.
#[tokio::test]
async fn participant_ids_survive_an_attendee_list_rewrite() {
    let r = router();
    let carol = participant_id(&r, "carol@example.com").await;
    assert!(
        carol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{carol}"
    );
    // Drop bob by rewriting the whole map with carol alone.
    let resp = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": { "ev-001": { "participants": {
                "x": { "@type": "Participant", "email": "carol@example.com",
                       "roles": { "attendee": true } }
            } } }
        }),
    )
    .await;
    assert!(resp[1]["updated"].get("ev-001").is_some(), "{resp}");
    assert_eq!(participant_id(&r, "carol@example.com").await, carol);
    let resp = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {
                "ev-001": { format!("participants/{carol}/participationStatus"): "declined" }
            }
        }),
    )
    .await;
    assert!(resp[1]["updated"].get("ev-001").is_some(), "{resp}");
    assert_eq!(
        participants(&r).await[&carol]["participationStatus"],
        "declined"
    );
}

/// A status write that would store nothing is refused, not reported
/// `updated`: an id naming no participant, an unsupported property or
/// an unknown status value.
#[tokio::test]
async fn participant_path_patch_refuses_what_it_cannot_store() {
    let r = router();
    let bob = participant_id(&r, "bob@example.com").await;
    for (path, value) in [
        (
            "participants/att1/participationStatus".to_string(),
            "accepted",
        ),
        (format!("participants/{bob}/participationStatus"), "maybe"),
        (format!("participants/{bob}/name"), "Robert"),
    ] {
        let resp = jmap_call(
            &r,
            "CalendarEvent/set",
            json!({ "accountId": "account-1", "update": { "ev-001": { path.clone(): value } } }),
        )
        .await;
        assert_eq!(
            resp[1]["notUpdated"]["ev-001"]["type"], "invalidProperties",
            "{path}: {resp}"
        );
    }
}

/// A move sends `calendarIds` as member paths, `calendarIds/<old>: null`
/// + `calendarIds/<new>: true`. That form used to fall to the
/// unknown-key catch-all and report `updated` without moving the event.
/// It now goes through the same fold `ContactCard/set` uses: the move
/// lands, and a patch that would leave the event in zero or two calendars
/// is refused naming `calendarIds`.
#[tokio::test]
async fn calendar_event_set_applies_calendar_ids_member_paths() {
    let r = router();
    let moved = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {
                "ev-001": { "calendarIds/cal-work": null, "calendarIds/cal-personal": true }
            }
        }),
    )
    .await;
    assert!(
        moved[1]["updated"]
            .as_object()
            .unwrap()
            .contains_key("ev-001"),
        "{moved:?}"
    );
    let got = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    assert_eq!(
        got[1]["list"][0]["calendarIds"],
        json!({ "cal-personal": true })
    );

    for patch in [
        json!({ "calendarIds/cal-personal": null }),
        json!({ "calendarIds/cal-work": true }),
        json!({ "calendarIds/cal-nope": true, "calendarIds/cal-personal": null }),
    ] {
        let refused = jmap_call(
            &r,
            "CalendarEvent/set",
            json!({ "accountId": "account-1", "update": { "ev-001": patch } }),
        )
        .await;
        let err = &refused[1]["notUpdated"]["ev-001"];
        assert_eq!(err["type"], "invalidProperties", "{patch}: {refused:?}");
        assert_eq!(err["properties"], json!(["calendarIds"]), "{patch}");
    }
    let got = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    assert_eq!(
        got[1]["list"][0]["calendarIds"],
        json!({ "cal-personal": true }),
        "a refused patch must not move the event"
    );
}

#[tokio::test]
async fn calendar_event_changes_returns_empty_at_seed_state() {
    let r = router();
    let resp = jmap_call(
        &r,
        "CalendarEvent/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
    )
    .await;
    let body = &resp[1];
    assert_eq!(body["oldState"], "fixture-state");
    assert_eq!(body["newState"], "fixture-state");
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));
    assert_eq!(body["hasMoreChanges"], false);
}

#[tokio::test]
async fn calendar_event_changes_unknown_state_returns_cannot_calculate() {
    let r = router();
    let resp = jmap_call(
        &r,
        "CalendarEvent/changes",
        json!({"accountId": "account-1", "sinceState": "ancient-and-gone"}),
    )
    .await;
    assert_eq!(resp[0], "error");
    assert_eq!(resp[1]["type"], "cannotCalculateChanges");
}

#[tokio::test]
async fn calendar_event_set_create_update_destroy_round_trip() {
    let r = router();

    // Create.
    let create = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "new1": {
                    "@type": "Event",
                    "calendarIds": {"cal-personal": true},
                    "title": "Lunch",
                    "description": "with Bob",
                    "start": "2026-03-01T12:00:00",
                    "duration": "PT1H",
                    "timeZone": "UTC",
                    "participants": {
                        "p1": {
                            "@type": "Participant",
                            "name": "Bob",
                            "sendTo": {"imip": "mailto:bob@example.com"},
                            "roles": {"attendee": true}
                        }
                    }
                }
            }
        }),
    )
    .await;
    let body = &create[1];
    let new_id = body["created"]["new1"]["id"].as_str().unwrap().to_string();
    assert_eq!(body["created"]["new1"]["uid"], new_id);
    assert_ne!(body["oldState"], body["newState"]);

    // CalendarEvent/get observes the create.
    let after_create = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": [new_id]}),
    )
    .await;
    assert_eq!(after_create[1]["list"][0]["title"], "Lunch");
    assert_eq!(
        after_create[1]["list"][0]["calendarIds"]["cal-personal"],
        true
    );

    // Update.
    let updated = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": { new_id.clone(): {"title": "Lunch (rescheduled)"} }
        }),
    )
    .await;
    let updated_obj = updated[1]["updated"].as_object().unwrap();
    assert!(updated_obj.contains_key(&new_id));
    let after_update = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": [&new_id]}),
    )
    .await;
    assert_eq!(after_update[1]["list"][0]["title"], "Lunch (rescheduled)");

    // Destroy.
    let destroyed = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "destroy": [&new_id]}),
    )
    .await;
    assert_eq!(destroyed[1]["destroyed"], json!([new_id]));
    let after_destroy = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": [&new_id]}),
    )
    .await;
    assert_eq!(after_destroy[1]["list"], json!([]));
    assert_eq!(after_destroy[1]["notFound"], json!([new_id]));
}

#[tokio::test]
async fn calendar_event_set_creates_visible_in_changes_delta() {
    let r = router();
    let seed = "fixture-state";

    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "new1": {
                    "calendarIds": {"cal-work": true},
                    "title": "Late add",
                    "start": "2026-04-01T10:00:00",
                    "duration": "PT30M"
                }
            }
        }),
    )
    .await;

    let delta = jmap_call(
        &r,
        "CalendarEvent/changes",
        json!({"accountId": "account-1", "sinceState": seed}),
    )
    .await;
    let body = &delta[1];
    let created = body["created"].as_array().unwrap();
    assert_eq!(created.len(), 1);
    assert_ne!(body["newState"], seed);
}

#[tokio::test]
async fn calendar_event_set_all_day_flip_recomputes_start_end() {
    // Regression: pre-fix, a patch that set `showWithoutTime=true`
    // alone (no start, no duration) flipped the flag but left
    // start/end timed, so subsequent serialization emitted
    // `2026-01-15T09:00:00` for an all-day event - inconsistent
    // shape, parsers see the T-bearing form and treat it as
    // timed.
    let r = router();

    // ev-001 is timed (09:00-09:15 on 2026-01-15) in the
    // graph-calendar-small fixture.
    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {
                "ev-001": { "showWithoutTime": true }
            }
        }),
    )
    .await;
    let resp = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001"]}),
    )
    .await;
    let ev = &resp[1]["list"][0];
    assert_eq!(ev["showWithoutTime"], true);
    let start = ev["start"].as_str().unwrap();
    assert!(
        !start.contains('T'),
        "all-day start must use date-only shape; got {start:?}"
    );
}

#[tokio::test]
async fn calendar_changes_returns_empty_for_known_seed_state() {
    // Regression: pre-fix, Calendar/changes returned
    // cannotCalculateChanges for any non-current state, even
    // seed. Calendars are static in v0; an event mutation bumps
    // fixture.state but doesn't touch the calendar resource type,
    // so the right answer is an empty delta with the new state
    // echoed back.
    let r = router();
    // Bump fixture.state via an unrelated event create.
    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {"any": {
                "calendarIds": {"cal-work": true},
                "title": "x",
                "start": "2026-04-01T10:00:00",
                "duration": "PT15M"
            }}
        }),
    )
    .await;
    // Calendar/changes from the seed state must NOT 410.
    let resp = jmap_call(
        &r,
        "Calendar/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
    )
    .await;
    assert_eq!(resp[0], "Calendar/changes");
    let body = &resp[1];
    assert_eq!(body["oldState"], "fixture-state");
    assert_ne!(body["newState"], "fixture-state");
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));
}

#[tokio::test]
async fn mint_event_id_does_not_collide_after_unrelated_destroy() {
    // Regression: pre-fix every create site computed
    // `format!("mock-event-{}", events.len() + 1)`. After a
    // destroy of any event, `events.len()` shrank, so the next
    // create reused an id that might still be live for a
    // sibling. Now the synthetic_event_seq counter on Fixture
    // advances monotonically.
    let r = router();

    // Create event 1 → counter advances to 3 (fixture seeds with 2 events).
    let c1 = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "a": {
                    "calendarIds": {"cal-work": true},
                    "title": "first",
                    "start": "2026-04-01T10:00:00",
                    "duration": "PT15M"
                }
            }
        }),
    )
    .await;
    let id1 = c1[1]["created"]["a"]["id"].as_str().unwrap().to_string();

    // Destroy a *different* event (ev-001, declared in the
    // fixture). The pre-fix code would now report events.len()
    // == 2, so the next create's id collides with id1.
    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "destroy": ["ev-001"]}),
    )
    .await;

    // Create event 2 → must NOT reuse id1.
    let c2 = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "b": {
                    "calendarIds": {"cal-work": true},
                    "title": "second",
                    "start": "2026-04-02T10:00:00",
                    "duration": "PT15M"
                }
            }
        }),
    )
    .await;
    let id2 = c2[1]["created"]["b"]["id"].as_str().unwrap().to_string();

    assert_ne!(
        id1, id2,
        "second create must mint a fresh id; pre-fix `events.len()+1` reused {id1}"
    );
}

#[tokio::test]
async fn calendar_event_changes_does_not_leak_across_calendars() {
    // Regression: pre-fix, `event_delta_since` filtered tombstones
    // by parent calendar but left created/updated unfiltered, so a
    // create in cal A surfaced in cal B's per-calendar walk and the
    // JMAP cross-calendar union over-reported on multi-calendar
    // fixtures. Post-fix, JMAP uses `event_delta_since_any` which
    // deliberately skips per-calendar filtering, and Graph's
    // per-calendar callers see only their own events because
    // `event_delta_since` filters created/updated against the live
    // event's `calendar_id` too.
    let r = router();

    // Create one event each in cal-work and cal-personal. Both
    // bumps land in the change log between the seed state and
    // current.
    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "wA": {
                    "calendarIds": {"cal-work": true},
                    "title": "in work",
                    "start": "2026-04-01T10:00:00",
                    "duration": "PT30M"
                }
            }
        }),
    )
    .await;
    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "pA": {
                    "calendarIds": {"cal-personal": true},
                    "title": "in personal",
                    "start": "2026-04-02T10:00:00",
                    "duration": "PT30M"
                }
            }
        }),
    )
    .await;

    // Now destroy the cal-work event. With the create+destroy in
    // the same delta window, dominance must cancel them entirely:
    // a sync client should never see the transient event.
    let work_id = {
        let resp = jmap_call(&r, "CalendarEvent/get", json!({"accountId": "account-1"})).await;
        let list = resp[1]["list"].as_array().unwrap();
        list.iter().find(|e| e["title"] == "in work").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let _ = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({"accountId": "account-1", "destroy": [&work_id]}),
    )
    .await;

    // From seed: net delta is one created (cal-personal's pA),
    // because the cal-work event was created and destroyed in
    // the same window. Pre-fix the per-calendar union would have
    // reported the cal-work event as created (cal-personal's
    // walk had it in created over-broadly, cal-work's walk
    // cancelled it under dominance, but the seen-set dedupe
    // kept the cal-personal copy alive).
    let delta = jmap_call(
        &r,
        "CalendarEvent/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
    )
    .await;
    let body = &delta[1];
    let created = body["created"].as_array().unwrap();
    let destroyed = body["destroyed"].as_array().unwrap();
    assert!(
        !created.iter().any(|v| v.as_str() == Some(work_id.as_str())),
        "destroyed-in-same-window event must not surface as created; \
         got created={created:?}"
    );
    assert!(
        !destroyed
            .iter()
            .any(|v| v.as_str() == Some(work_id.as_str())),
        "destroyed-in-same-window event must cancel under dominance, \
         not surface as destroyed either; got destroyed={destroyed:?}"
    );
    assert_eq!(
        created.len(),
        1,
        "only the surviving cal-personal create should remain; got {created:?}"
    );
}

#[tokio::test]
async fn jmap_event_set_surfaces_in_graph_calendar_view_delta() {
    // Two routers, one shared fixture handle. JMAP mutates, Graph
    // reads back through `calendarView/delta`.
    let (jmap, graph_r) = cross_protocol_routers();

    // First Graph delta call returns full bootstrap + a deltaLink we
    // capture as the since-token.
    let g_body = graph_get(
        &graph_r,
        "/v1.0/me/calendars/cal-work/calendarView/delta?startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z",
    )
    .await;
    let delta_link = g_body["@odata.deltaLink"].as_str().unwrap().to_string();

    // JMAP create on the same shared fixture.
    let _ = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "x": {
                    "calendarIds": {"cal-work": true},
                    "title": "Cross-protocol",
                    "start": "2026-05-01T15:00:00",
                    "duration": "PT45M"
                }
            }
        }),
    )
    .await;

    // Replay the deltaLink path on the Graph router.
    let path = delta_link
        .split_once("/v1.0/")
        .map(|(_, rest)| format!("/v1.0/{rest}"))
        .unwrap();
    let g2_body = graph_get(&graph_r, &path).await;
    let value = g2_body["value"].as_array().unwrap();
    let titles: Vec<&str> = value
        .iter()
        .filter_map(|v| v.get("subject").and_then(Value::as_str))
        .collect();
    assert!(
        titles.contains(&"Cross-protocol"),
        "expected JMAP-created event in Graph delta; got {value:?}"
    );
}

#[tokio::test]
async fn jmap_event_move_tombstones_the_calendar_it_left() {
    // A move is one update on the account-wide walk, but a per-calendar
    // walk must see it leave: a tombstone in the source calendar's
    // delta, the event itself in the destination's.
    let (jmap, graph_r) = cross_protocol_routers();
    let window = "?startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z";
    let mut links = Vec::new();
    for cal in ["cal-work", "cal-personal"] {
        let body = graph_get(
            &graph_r,
            &format!("/v1.0/me/calendars/{cal}/calendarView/delta{window}"),
        )
        .await;
        let link = body["@odata.deltaLink"].as_str().unwrap();
        links.push(
            link.split_once("/v1.0/")
                .map(|(_, rest)| format!("/v1.0/{rest}"))
                .unwrap(),
        );
    }
    let changes_since = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": []}),
    )
    .await[1]["state"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {"ev-001": {"calendarIds": {"cal-personal": true}}},
        }),
    )
    .await;
    assert!(resp[1]["updated"].get("ev-001").is_some(), "{resp:?}");

    let source = graph_get(&graph_r, &links[0]).await;
    let source = source["value"].as_array().unwrap();
    assert_eq!(source.len(), 1, "{source:?}");
    assert_eq!(source[0]["id"], "ev-001");
    assert!(source[0].get("@removed").is_some(), "{source:?}");

    let dest = graph_get(&graph_r, &links[1]).await;
    let dest = dest["value"].as_array().unwrap();
    assert_eq!(dest.len(), 1, "{dest:?}");
    assert_eq!(dest[0]["id"], "ev-001");
    assert!(dest[0].get("@removed").is_none(), "{dest:?}");

    // The account-wide JMAP walk still sees one update, no destroy.
    let changes = jmap_call(
        &jmap,
        "CalendarEvent/changes",
        json!({"accountId": "account-1", "sinceState": changes_since}),
    )
    .await;
    assert_eq!(changes[1]["updated"], json!(["ev-001"]), "{changes:?}");
    assert_eq!(changes[1]["destroyed"], json!([]), "{changes:?}");
}

// ── Recurrence ──────────────────────────────────────────────────────

fn recurrence_router() -> axum::Router {
    let fix = fixture::load(Path::new("fixtures/calendar-recurrence-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn jmap_calendar_event_get_emits_recurrence_rules() {
    let r = recurrence_router();
    let resp = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({
            "accountId": "account-1",
            "ids": ["ev-weekly", "ev-monthly", "ev-single"],
        }),
    )
    .await;
    assert_eq!(resp[0], "CalendarEvent/get");
    let body = &resp[1];
    let by_id: std::collections::HashMap<&str, &Value> = body["list"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["id"].as_str().unwrap(), e))
        .collect();

    let weekly = by_id["ev-weekly"];
    let rules = weekly["recurrenceRules"].as_array().unwrap();
    assert_eq!(rules.len(), 1);
    let rule = &rules[0];
    assert_eq!(rule["@type"], "RecurrenceRule");
    assert_eq!(rule["frequency"], "weekly");
    let by_day = rule["byDay"].as_array().unwrap();
    assert_eq!(by_day.len(), 3);
    let days: Vec<&str> = by_day.iter().map(|d| d["day"].as_str().unwrap()).collect();
    assert_eq!(days, vec!["mo", "we", "fr"]);
    assert!(by_day.iter().all(|d| d.get("nthOfPeriod").is_none()));
    assert_eq!(rule["count"], 10);
    assert!(
        rule.get("interval").is_none(),
        "default interval=1 should be omitted"
    );
    assert!(rule.get("until").is_none());

    let monthly = by_id["ev-monthly"];
    let rule = &monthly["recurrenceRules"][0];
    assert_eq!(rule["frequency"], "monthly");
    assert_eq!(rule["byMonthDay"], json!([15]));
    assert_eq!(rule["until"], "2026-12-15T17:00:00");

    let single = by_id["ev-single"];
    assert!(
        single.get("recurrenceRules").is_none(),
        "single instance leaked recurrenceRules"
    );
}

/// RFC 8620 §5.3: an `invalidProperties` SetError names the offending
/// property, so a create against an undeclared calendar points at
/// `calendarIds`.
#[tokio::test]
async fn jmap_calendar_event_set_unknown_calendar_names_calendar_ids() {
    let r = recurrence_router();
    let body = json!({
        "accountId": "account-1",
        "create": {
            "new-1": {
                "@type": "Event",
                "calendarIds": { "cal-nope": true },
                "title": "Nowhere",
                "start": "2026-03-02T10:00:00",
                "duration": "PT30M",
                "timeZone": "UTC"
            }
        }
    });
    let resp = jmap_call(&r, "CalendarEvent/set", body).await;
    assert_eq!(resp[0], "CalendarEvent/set");
    let err = &resp[1]["notCreated"]["new-1"];
    assert_eq!(err["type"], "invalidProperties");
    assert_eq!(err["properties"], json!(["calendarIds"]));
}

#[tokio::test]
async fn jmap_calendar_event_set_create_with_recurrence_rules_round_trips() {
    let r = recurrence_router();
    let body = json!({
        "accountId": "account-1",
        "create": {
            "new-1": {
                "@type": "Event",
                "calendarIds": { "cal-work": true },
                "title": "Weekly via JMAP",
                "start": "2026-03-02T10:00:00",
                "duration": "PT30M",
                "timeZone": "UTC",
                "recurrenceRules": [{
                    "@type": "RecurrenceRule",
                    "frequency": "weekly",
                    "byDay": [{ "@type": "NDay", "day": "mo" }],
                    "count": 8
                }]
            }
        }
    });
    let resp = jmap_call(&r, "CalendarEvent/set", body).await;
    assert_eq!(resp[0], "CalendarEvent/set");
    let created = &resp[1]["created"]["new-1"];
    let server_id = created["id"].as_str().unwrap().to_string();

    // Read it back via CalendarEvent/get.
    let resp = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({ "accountId": "account-1", "ids": [server_id] }),
    )
    .await;
    let event = &resp[1]["list"][0];
    let rules = event["recurrenceRules"].as_array().unwrap();
    assert_eq!(rules.len(), 1);
    let rule = &rules[0];
    assert_eq!(rule["frequency"], "weekly");
    let by_day = rule["byDay"].as_array().unwrap();
    assert_eq!(by_day.len(), 1);
    assert_eq!(by_day[0]["day"], "mo");
    assert_eq!(rule["count"], 8);
}

#[tokio::test]
async fn jmap_calendar_event_set_round_trips_fractional_duration_and_rejects_calendar_units() {
    let r = recurrence_router();
    let event = |duration| {
        json!({
            "calendarIds": { "cal-work": true },
            "start": "2026-03-02T10:00:00.75",
            "duration": duration
        })
    };
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "valid": event("PT1.5S"),
                "invalid": event("P1Y2M3D")
            }
        }),
    )
    .await;
    assert_eq!(
        response[1]["notCreated"]["invalid"]["type"],
        "invalidProperties"
    );
    let id = response[1]["created"]["valid"]["id"].as_str().unwrap();
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": { (id): { "duration": "P1M" } }
        }),
    )
    .await;
    assert_eq!(response[1]["notUpdated"][id]["type"], "invalidProperties");

    let start = "2026-03-02T11:00:00.125";
    let response = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": { (id): { "start": start } }
        }),
    )
    .await;
    assert!(response[1]["updated"].as_object().unwrap().contains_key(id));

    let response = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({
            "accountId": "account-1",
            "ids": [id]
        }),
    )
    .await;
    let event = &response[1]["list"][0];
    assert_eq!(event["start"], start);
    assert_eq!(event["duration"], "PT1.5S");
}

#[tokio::test]
async fn jmap_calendar_event_set_update_clears_recurrence() {
    let r = recurrence_router();
    let body = json!({
        "accountId": "account-1",
        "update": {
            "ev-weekly": { "recurrenceRules": null }
        }
    });
    let resp = jmap_call(&r, "CalendarEvent/set", body).await;
    assert!(
        resp[1]["updated"]
            .as_object()
            .unwrap()
            .contains_key("ev-weekly"),
        "expected updated key: {:?}",
        resp[1]
    );
    let resp = jmap_call(
        &r,
        "CalendarEvent/get",
        json!({ "accountId": "account-1", "ids": ["ev-weekly"] }),
    )
    .await;
    let event = &resp[1]["list"][0];
    assert!(
        event.get("recurrenceRules").is_none(),
        "expected recurrenceRules cleared: {event}"
    );
}

/// `CalendarEvent/set` stores the `timeZone` it is sent and reads the
/// LocalDateTime `start` in it: 09:00 Oslo in March is 08:00Z, and the
/// read renders 09:00 + Europe/Oslo back. A zone-only patch keeps the
/// wall clock (JSCalendar `start` is local) and moves the instant; a
/// duration-only patch keeps the start exactly. An unknown zone is
/// `invalidProperties`.
#[tokio::test]
async fn calendar_event_set_stores_the_written_time_zone() {
    let r = router();
    let resp = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "z": { "calendarIds": { "cal-work": true }, "title": "Zoned",
                       "start": "2026-03-02T09:00:00", "duration": "PT1H",
                       "timeZone": "Europe/Oslo" },
                "bad": { "calendarIds": { "cal-work": true }, "title": "Bad",
                         "start": "2026-03-02T09:00:00", "timeZone": "Mars/Olympus" }
            }
        }),
    )
    .await;
    assert_eq!(
        resp[1]["notCreated"]["bad"]["type"], "invalidProperties",
        "{resp}"
    );
    let id = resp[1]["created"]["z"]["id"].as_str().unwrap().to_string();
    let get = |r: axum::Router, id: String| async move {
        let resp = jmap_call(
            &r,
            "CalendarEvent/get",
            json!({"accountId": "account-1", "ids": [id]}),
        )
        .await;
        resp[1]["list"][0].clone()
    };
    let ev = get(r.clone(), id.clone()).await;
    assert_eq!(ev["start"], "2026-03-02T09:00:00", "{ev}");
    assert_eq!(ev["timeZone"], "Europe/Oslo");
    // The instant is 08:00Z: a UTC query window around it finds it.
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        json!({ "accountId": "account-1", "filter": {
            "inCalendar": "cal-work",
            "after": "2026-03-02T07:50:00", "before": "2026-03-02T08:10:00" } }),
    )
    .await;
    assert!(
        resp[1]["ids"].as_array().unwrap().contains(&json!(id)),
        "{resp}"
    );

    // Zone-only patch: still 09:00, now in New York.
    let resp = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({ "accountId": "account-1",
                "update": { id.clone(): { "timeZone": "America/New_York" } } }),
    )
    .await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    let ev = get(r.clone(), id.clone()).await;
    assert_eq!(ev["start"], "2026-03-02T09:00:00", "{ev}");
    assert_eq!(ev["timeZone"], "America/New_York");

    // Duration-only patch: start untouched.
    let resp = jmap_call(
        &r,
        "CalendarEvent/set",
        json!({ "accountId": "account-1",
                "update": { id.clone(): { "duration": "PT2H" } } }),
    )
    .await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    let ev = get(r.clone(), id.clone()).await;
    assert_eq!(ev["start"], "2026-03-02T09:00:00", "{ev}");
    assert_eq!(ev["duration"], "PT2H");
}

/// A fixture event with a `time_zone` is AUTHORED as that zone's wall
/// clock and stored as the instant. `ev-tzid` is 09:00-09:30
/// Europe/Oslo on 2026-06-02 (UTC+2), i.e. 07:00-07:30Z, and the range
/// filter must compare THAT against a UTC query, not the authored 09:00
/// digits.
#[tokio::test]
async fn calendar_event_query_compares_a_zoned_event_by_its_real_instants() {
    let fix = fixture::load(Path::new("fixtures/calendar-pull-small.toml")).unwrap();
    let r = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let query = |after: &str, before: &str| {
        json!({
            "accountId": "account-1",
            "filter": { "inCalendar": "cal-work", "after": after, "before": before },
        })
    };
    let has_tzid = |resp: &Value| {
        resp[1]["ids"]
            .as_array()
            .unwrap()
            .contains(&json!("ev-tzid"))
    };
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        query("2026-06-02T06:50:00", "2026-06-02T07:10:00"),
    )
    .await;
    assert!(has_tzid(&resp), "{resp}");
    let resp = jmap_call(
        &r,
        "CalendarEvent/query",
        query("2026-06-02T08:50:00", "2026-06-02T09:10:00"),
    )
    .await;
    assert!(!has_tzid(&resp), "{resp}");
}

async fn graph_send(r: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let resp = r
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// A zoned JMAP series keeps its `until` as the local reading it was
/// written as and its exclusions as `recurrenceOverrides`; Graph reads
/// the same series' end as the last local day it reaches; a zone-only
/// patch carries the local cutoff with the series. The `duration` is
/// nominal: one day across the spring-forward night stays noon to noon.
#[tokio::test]
async fn zoned_series_until_overrides_and_duration_round_trip() {
    let (jmap, graph_r) = cross_protocol_routers();
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": { "s": {
                "calendarIds": { "cal-work": true },
                "title": "Series",
                "start": "2026-03-28T12:00:00",
                "duration": "P1D",
                "timeZone": "Europe/Oslo",
                "recurrenceRules": [{
                    "@type": "RecurrenceRule",
                    "frequency": "weekly",
                    "until": "2026-04-25T08:00:00"
                }],
                "recurrenceOverrides": {
                    "2026-03-28T12:00:00": { "title": "Series" },
                    "2026-04-04T12:00:00": { "excluded": true }
                }
            }}
        }),
    )
    .await;
    let id = resp[1]["created"]["s"]["id"].as_str().unwrap().to_string();
    let get = || async {
        jmap_call(
            &jmap,
            "CalendarEvent/get",
            json!({ "accountId": "account-1", "ids": [id.clone()] }),
        )
        .await[1]["list"][0]
            .clone()
    };
    let event = get().await;
    assert_eq!(event["duration"], "P1D", "{event}");
    assert_eq!(event["recurrenceRules"][0]["until"], "2026-04-25T08:00:00");
    assert_eq!(
        event["recurrenceOverrides"],
        json!({
            "2026-03-28T12:00:00": { "title": "Series" },
            "2026-04-04T12:00:00": { "excluded": true }
        })
    );
    // Graph: the 12:00 start on 2026-04-25 is past the 08:00 cutoff, so
    // the last day the series reaches is the day before.
    let g = graph_get(&graph_r, &format!("/v1.0/me/events/{id}")).await;
    assert_eq!(g["recurrence"]["range"]["type"], "endDate", "{g}");
    assert_eq!(g["recurrence"]["range"]["endDate"], "2026-04-24");
    // A zone-only patch moves the series and its cutoff together.
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({ "accountId": "account-1", "update": { id.clone(): { "timeZone": "America/New_York" } } }),
    )
    .await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    let event = get().await;
    assert_eq!(event["start"], "2026-03-28T12:00:00");
    assert_eq!(event["recurrenceRules"][0]["until"], "2026-04-25T08:00:00");
    // ... and so do the exclusion and the edit, by the local key the
    // client read.
    assert_eq!(
        event["recurrenceOverrides"],
        json!({
            "2026-03-28T12:00:00": { "title": "Series" },
            "2026-04-04T12:00:00": { "excluded": true }
        })
    );
    // Replacing the rule keeps the exclusions and edits the patch did not
    // touch.
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({ "accountId": "account-1", "update": { id.clone(): {
            "recurrenceRules": [{ "@type": "RecurrenceRule", "frequency": "weekly", "until": "2026-05-30T12:00:00" }]
        } } }),
    )
    .await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    let event = get().await;
    assert_eq!(
        event["recurrenceOverrides"],
        json!({
            "2026-03-28T12:00:00": { "title": "Series" },
            "2026-04-04T12:00:00": { "excluded": true }
        })
    );
    // A whole-map replacement writes an edited instance and clears the old exclusion.
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({ "accountId": "account-1", "update": { id.clone(): {
            "recurrenceOverrides": { "2026-04-11T12:00:00": { "title": "moved" } }
        } } }),
    )
    .await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    assert_eq!(
        get().await["recurrenceOverrides"],
        json!({ "2026-04-11T12:00:00": { "title": "moved" } })
    );
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({ "accountId": "account-1", "update": { id.clone(): {
            "recurrenceOverrides/2026-04-11T12:00:00": null,
            "recurrenceOverrides/2026-04-18T12:00:00": { "start": "2026-04-19T09:00:00", "description": null, "duration": "P1D" }
        } } }),
    ).await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    let expected = json!({ "2026-04-18T12:00:00": {
        "start": "2026-04-19T09:00:00", "description": null, "duration": "P1D"
    } });
    assert_eq!(get().await["recurrenceOverrides"], expected);
    // A patch keyed by a date the rule does not generate adds that
    // occurrence (RFC 8984 4.3.5): an RDATE inclusion carrying the edit.
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({ "accountId": "account-1", "update": { id.clone(): {
            "recurrenceOverrides/2026-04-19T09:00:00": { "title": "extra" }
        } } }),
    )
    .await;
    assert!(resp[1]["updated"].get(&id).is_some(), "{resp}");
    let mut with_extra = expected.clone();
    with_extra["2026-04-19T09:00:00"] = json!({ "title": "extra" });
    assert_eq!(get().await["recurrenceOverrides"], with_extra);
    // A gap reading (New York springs forward on 14 March 2027) names no
    // instant to add.
    let resp = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({ "accountId": "account-1", "update": { id.clone(): {
            "recurrenceOverrides/2027-03-14T02:30:00": { "title": "gap" }
        } } }),
    )
    .await;
    assert_eq!(
        resp[1]["notUpdated"][&id]["type"], "invalidProperties",
        "{resp}"
    );
    assert_eq!(get().await["recurrenceOverrides"], with_extra);
}

/// Graph `relativeYearly` (the nth weekday of a month) is stored and
/// served back; a relative pattern naming several weekdays, or a
/// relativeYearly with no month, is refused rather than stored as a
/// different series.
#[tokio::test]
async fn graph_relative_yearly_round_trips_and_ambiguous_patterns_refuse() {
    let (_, graph_r) = cross_protocol_routers();
    let body = |pattern: Value| {
        json!({
            "subject": "Board",
            "start": { "dateTime": "2026-11-26T10:00:00", "timeZone": "UTC" },
            "end": { "dateTime": "2026-11-26T11:00:00", "timeZone": "UTC" },
            "recurrence": {
                "pattern": pattern,
                "range": { "type": "endDate", "startDate": "2026-11-26", "endDate": "2030-12-31" }
            }
        })
    };
    let uri = "/v1.0/me/calendars/cal-work/events";
    let (status, v) = graph_send(
        &graph_r,
        "POST",
        uri,
        body(json!({ "type": "relativeYearly", "interval": 1, "daysOfWeek": ["thursday"], "index": "fourth", "month": 11 })),
    )
    .await;
    assert!(status.is_success(), "{v}");
    let p = &v["recurrence"]["pattern"];
    assert_eq!(p["type"], "relativeYearly", "{v}");
    assert_eq!(p["daysOfWeek"], json!(["thursday"]));
    assert_eq!(p["index"], "fourth");
    assert_eq!(p["month"], 11);
    assert_eq!(v["recurrence"]["range"]["endDate"], "2030-12-31");
    for bad in [
        json!({ "type": "relativeYearly", "daysOfWeek": ["thursday"], "index": "fourth" }),
        json!({ "type": "relativeMonthly", "daysOfWeek": ["monday", "tuesday"], "index": "first" }),
        // An invalid member is refused, not filtered down to one valid day.
        json!({ "type": "relativeMonthly", "daysOfWeek": ["thursday", "bogus"], "index": "first" }),
        json!({ "type": "relativeMonthly", "daysOfWeek": ["thursday"], "index": "fifth" }),
        json!({ "type": "weekly", "daysOfWeek": ["monday", "funday"] }),
        json!({ "type": "hourly" }),
    ] {
        let (status, v) = graph_send(&graph_r, "POST", uri, body(bad.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
}

/// A series written elsewhere in a shape Graph's patterns cannot hold
/// (an ordinal Graph cannot name, several weekdays, a year-wide ordinal)
/// projects no Graph `recurrence` rather than a different series.
#[tokio::test]
async fn graph_omits_recurrence_it_cannot_express() {
    let (jmap, graph_r) = cross_protocol_routers();
    for rule in [
        json!({ "frequency": "yearly", "byMonth": ["11"], "byDay": [{ "day": "th", "nthOfPeriod": 5 }] }),
        json!({ "frequency": "yearly", "byMonth": ["11"], "byDay": [{ "day": "mo", "nthOfPeriod": 1 }, { "day": "tu", "nthOfPeriod": 2 }] }),
        json!({ "frequency": "yearly", "byDay": [{ "day": "mo", "nthOfPeriod": 20 }] }),
        json!({ "frequency": "monthly", "byDay": [{ "day": "mo" }] }),
    ] {
        let resp = jmap_call(
            &jmap,
            "CalendarEvent/set",
            json!({
                "accountId": "account-1",
                "create": { "x": {
                    "calendarIds": { "cal-work": true },
                    "title": "Odd",
                    "start": "2026-11-02T10:00:00",
                    "duration": "PT1H",
                    "recurrenceRules": [rule.clone()]
                }}
            }),
        )
        .await;
        let id = resp[1]["created"]["x"]["id"].as_str().unwrap().to_string();
        let g = graph_get(&graph_r, &format!("/v1.0/me/events/{id}")).await;
        assert!(g.get("recurrence").is_none(), "{rule}: {g}");
    }
}

#[tokio::test]
async fn cancelled_calendar_events_hydrate_and_stay_live_across_protocols() {
    let (jmap, graph) = cross_protocol_routers();
    let update = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {"ev-001": {"status": "cancelled"}},
        }),
    )
    .await;
    assert!(update[1]["notUpdated"].is_null(), "{update}");

    let query = jmap_call(
        &jmap,
        "CalendarEvent/query",
        json!({"accountId": "account-1", "filter": {"inCalendar": "cal-work"}}),
    )
    .await;
    assert_eq!(query[1]["ids"], json!(["ev-001", "ev-002"]));
    let hydrated = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({"accountId": "account-1", "ids": ["ev-001", "ev-002"]}),
    )
    .await;
    assert_eq!(hydrated[1]["list"][0]["status"], "cancelled");
    assert_eq!(hydrated[1]["list"][1]["status"], "confirmed");
    let row = graph_get(&graph, "/v1.0/me/events/ev-001").await;
    assert_eq!(row["isCancelled"], true);
}

fn calendar_routers() -> (axum::Router, axum::Router, axum::Router, axum::Router) {
    let fixture = fixture::load(Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fixture);
    (
        routes::router(routes::AppState::for_test(shared.clone())),
        graph::router(graph::AppState {
            shared: shared.clone(),
        }),
        saehrimnir::caldav::router(saehrimnir::caldav::AppState::for_test(shared.clone())),
        saehrimnir::gcal::router(saehrimnir::gcal::AppState { shared }),
    )
}

async fn calendar_request(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: &str,
) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(
                    header::CONTENT_TYPE,
                    if method == "PUT" {
                        "text/calendar"
                    } else {
                        "application/json"
                    },
                )
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn draft_calendar_properties_store_or_fail_atomically() {
    let (jmap, graph) = cross_protocol_routers();
    let create = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "create": {
                "a": {
                    "@type": "Event", "calendarIds": {"cal-work": true},
                    "start": "2026-05-02T09:00:00", "title": "Draft recurrence",
                    "status": "tentative", "freeBusyStatus": "free", "privacy": "secret",
                    "recurrenceRule": {"frequency": "weekly", "count": 3},
                }
            }
        }),
    )
    .await;
    let id = create[1]["created"]["a"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{create}"));
    let rejected = jmap_call(&jmap, "CalendarEvent/set", json!({
        "accountId": "account-1", "update": {id: {"title": "Dropped", "excludedRecurrenceRules": []}},
    })).await;
    assert_eq!(
        rejected[1]["notUpdated"][id]["properties"],
        json!(["excludedRecurrenceRules"])
    );
    let read = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({"accountId":"account-1", "ids":[id]}),
    )
    .await;
    let row = &read[1]["list"][0];
    assert_eq!(row["title"], "Draft recurrence");
    assert_eq!(row["recurrenceRules"][0]["count"], 3);
    assert_eq!(row["freeBusyStatus"], "free");
    assert_eq!(row["privacy"], "secret");
    let graph_row = graph_get(&graph, &format!("/v1.0/me/events/{id}")).await;
    assert_eq!(graph_row["showAs"], "free");
    assert_eq!(graph_row["sensitivity"], "confidential");
}

#[tokio::test]
async fn calendar_roster_round_trips_uri_addresses_and_owner_rsvp() {
    let (jmap, graph, caldav, _) = calendar_routers();
    let uri = "/calendars/account-1/cal-work/ev-001.ics";
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\n\
        DTSTART:20260501T090000Z\r\nDTEND:20260501T100000Z\r\n\
        ORGANIZER;CN=Chair:mailto:ops%2Bday@example.test\r\n\
        ATTENDEE;ROLE=CHAIR;CUTYPE=INDIVIDUAL;PARTSTAT=TENTATIVE;RSVP=TRUE:mailto:ops%2Bday@example.test\r\n\
        ATTENDEE;ROLE=OPT-PARTICIPANT;CUTYPE=ROOM:urn:uuid:room\r\n\
        END:VEVENT\r\nEND:VCALENDAR\r\n";
    let written = calendar_request(&caldav, "PUT", uri, body).await;
    assert_eq!(written.status(), StatusCode::NO_CONTENT);
    let read = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({"accountId":"account-1", "ids":["ev-001"]}),
    )
    .await;
    let participants = read[1]["list"][0]["participants"].as_object().unwrap();
    assert_eq!(participants.len(), 2);
    assert_eq!(participants["org"]["email"], "ops+day@example.test");
    assert_eq!(
        participants["org"]["roles"],
        json!({"chair":true,"owner":true})
    );
    assert_eq!(participants["org"]["participationStatus"], "tentative");
    assert_eq!(participants["org"]["expectReply"], true);
    let room = participants
        .values()
        .find(|row| row["calendarAddress"] == "urn:uuid:room")
        .unwrap();
    assert_eq!(room["kind"], "location");
    assert!(room.get("email").is_none());

    let patch = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {"ev-001": {"participants/org/participationStatus": "declined"}},
        }),
    )
    .await;
    assert!(patch[1]["notUpdated"].is_null(), "{patch}");
    let body = json!({"attendees": [{"emailAddress": {"address": "ops+day@example.test"}, "type":"required"}]});
    let written =
        calendar_request(&graph, "PATCH", "/v1.0/me/events/ev-001", &body.to_string()).await;
    assert_eq!(written.status(), StatusCode::OK);
    let graph_row = body_json(written).await;
    assert_eq!(graph_row["attendees"].as_array().unwrap().len(), 1);
    assert_eq!(graph_row["attendees"][0]["status"]["response"], "declined");

    let served = calendar_request(&caldav, "GET", uri, "").await;
    let served = String::from_utf8(
        served
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        served.contains("ORGANIZER;CN=Chair:mailto:ops%2Bday@example.test"),
        "{served}"
    );
    assert!(
        served.contains("PARTSTAT=DECLINED:mailto:ops%2Bday@example.test"),
        "{served}"
    );
    assert!(served.contains("urn:uuid:room"), "{served}");
    assert!(served.contains("ROLE=CHAIR"), "{served}");
    assert!(!served.contains("\r\nSTATUS:"), "{served}");
}

#[tokio::test]
async fn jmap_email_alarm_uses_the_calendar_owner_and_survives_caldav_echo() {
    use saehrimnir::caldav;

    let fix = fixture::load(Path::new("fixtures/multi-account-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let jmap = routes::router(routes::AppState::for_test(shared.clone()));
    let dav = caldav::router(caldav::AppState::for_test(shared));
    let slot = "2026-05-02T09:00:00";
    let created = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-secondary",
            "create": {"s": {
                "calendarIds": {"cal-secondary": true},
                "title": "Series",
                "start": "2026-05-01T09:00:00",
                "recurrenceRules": [{"frequency": "daily", "count": 2}],
                "recurrenceOverrides": {(slot): {"title": "Different title"}},
                "alerts": {"a": {"action": "email", "trigger": {
                    "@type": "OffsetTrigger", "offset": "-PT10M"
                }}}
            }}
        }),
    )
    .await;
    let id = created[1]["created"]["s"]["id"]
        .as_str()
        .expect("event created");
    let uri = format!("/calendars/account-secondary/cal-secondary/{id}.ics");
    let response = calendar_request(&dav, "GET", &uri, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let alarm = concat!(
        "ACTION:EMAIL\r\nDESCRIPTION:Reminder\r\nSUMMARY:Reminder\r\n",
        "ATTENDEE:mailto:secondary@example.com\r\nTRIGGER:-PT10M\r\n"
    );
    assert_eq!(body.matches(alarm).count(), 2, "{body}");
    let reply = calendar_request(&dav, "PUT", &uri, &body).await;
    assert_eq!(reply.status(), StatusCode::NO_CONTENT);
    assert!(reply.headers().contains_key(header::ETAG));

    let read = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({
            "accountId": "account-secondary", "ids": [id]
        }),
    )
    .await;
    let event = &read[1]["list"][0];
    assert_eq!(event["alerts"]["alert1"]["action"], "email");
    let exception = &event["recurrenceOverrides"][slot];
    assert_eq!(exception["title"], "Different title");
    assert!(exception.get("alerts").is_none(), "{exception}");
}

#[tokio::test]
async fn caldav_alarm_bytes_survive_jmap_override_echo_and_cancelled_rows_stay_live() {
    let (jmap, _, caldav, google) = calendar_routers();
    let uri = "/calendars/account-1/cal-work/ev-001.ics";
    let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ev-001\r\n\
        DTSTART:20260501T090000Z\r\nDTEND:20260501T100000Z\r\nRRULE:FREQ=DAILY;COUNT=2\r\nEND:VEVENT\r\n\
        BEGIN:VEVENT\r\nUID:ev-001\r\nRECURRENCE-ID:20260502T090000Z\r\n\
        DTSTART:20260502T090000Z\r\nDTEND:20260502T100000Z\r\nSTATUS:CANCELLED\r\n\
        BEGIN:VALARM\r\nACTION:AUDIO\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\n\
        BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT60M\r\nDESCRIPTION:Original\r\n\
        REPEAT:2\r\nDURATION:PT5M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    assert_eq!(
        calendar_request(&caldav, "PUT", uri, body).await.status(),
        StatusCode::NO_CONTENT
    );
    let read = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({"accountId":"account-1", "ids":["ev-001"]}),
    )
    .await;
    let mut overrides = read[1]["list"][0]["recurrenceOverrides"].clone();
    let slot = "2026-05-02T09:00:00";
    assert_eq!(overrides[slot]["status"], "cancelled");
    assert_eq!(overrides[slot]["alerts"].as_object().unwrap().len(), 1);
    overrides[slot]["alerts"]["alert1"]["trigger"]["offset"] = json!("-PT1H");
    let echo = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1", "update": {"ev-001": {"recurrenceOverrides": overrides}},
        }),
    )
    .await;
    assert!(echo[1]["notUpdated"].is_null(), "{echo}");
    let served = calendar_request(&caldav, "GET", uri, "").await;
    let served = String::from_utf8(
        served
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(served.contains("ACTION:AUDIO"), "{served}");
    assert!(
        served.contains("TRIGGER:-PT60M\r\nDESCRIPTION:Original\r\nREPEAT:2"),
        "{served}"
    );
    assert_eq!(served.matches("STATUS:CANCELLED").count(), 1);

    let list = "/calendar/v3/calendars/cal-work/events?singleEvents=true";
    for show_deleted in [false, true] {
        let response = calendar_request(
            &google,
            "GET",
            &format!("{list}&showDeleted={show_deleted}"),
            "",
        )
        .await;
        let rows = body_json(response).await;
        let cancelled = rows["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["status"] == "cancelled");
        assert_eq!(cancelled.is_some(), show_deleted, "{rows}");
        if let Some(row) = cancelled {
            assert_eq!(row["recurringEventId"], "ev-001");
            assert!(row.get("end").is_some());
        }
    }
}

#[tokio::test]
async fn detached_caldav_echo_does_not_pin_inherited_participants() {
    let (jmap, _, caldav, _) = calendar_routers();
    let slot = "2026-01-16T09:00:00";
    let updated = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {"ev-001": {
                "recurrenceRule": {"frequency":"daily", "count":2},
                "recurrenceOverrides": {slot: {"title":"Edited slot"}},
            }}
        }),
    )
    .await;
    assert!(updated[1]["notUpdated"].is_null(), "{updated}");
    let uri = "/calendars/account-1/cal-work/ev-001.ics";
    let served = calendar_request(&caldav, "GET", uri, "").await;
    let body = String::from_utf8(
        served
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(
        calendar_request(&caldav, "PUT", uri, &body).await.status(),
        StatusCode::NO_CONTENT
    );
    let read = jmap_call(
        &jmap,
        "CalendarEvent/get",
        json!({"accountId":"account-1", "ids":["ev-001"]}),
    )
    .await;
    assert_eq!(
        read[1]["list"][0]["recurrenceOverrides"][slot],
        json!({"title":"Edited slot"})
    );
}

#[tokio::test]
async fn graph_rsvp_refuses_ambiguous_account_match() {
    let (jmap, graph) = cross_protocol_routers();
    let updated = jmap_call(
        &jmap,
        "CalendarEvent/set",
        json!({
            "accountId": "account-1",
            "update": {"ev-001": {"participants":{
                "p1":{"email": "test@example.com"},
                "p2":{"email": "Test@example.com"}
            }}}
        }),
    )
    .await;
    assert!(updated[1]["notUpdated"].is_null(), "{updated}");
    let response = calendar_request(&graph, "POST", "/v1.0/me/events/ev-001/accept", "{}").await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "{}",
        body_json(response).await
    );
}
