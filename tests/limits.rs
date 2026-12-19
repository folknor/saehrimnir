#![allow(clippy::unwrap_used)]

//! The JMAP core limits the session advertises are the ones enforced
//! (`src/jmap_limits.rs`). Also covers `/changes` paging by `maxChanges`.
//!
//! Advertised equals enforced, `maxCallsInRequest`, `requestTooLarge` on
//! `/get` (explicit ids and `ids: null`, an over-limit identity listing
//! included) and `/set` (changing nothing), request body size and
//! concurrency caps, `maxChanges` validation and paging through
//! intermediate states.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{lua, routes};

fn router(path: &str) -> axum::Router {
    let path = std::path::Path::new(path);
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn post(router: &axum::Router, uri: &str, body: &Value) -> (StatusCode, Value) {
    let response = post_body(router, uri, Body::from(serde_json::to_vec(body).unwrap())).await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn post_body(router: &axum::Router, uri: &str, body: Body) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap()
}

/// One method call; returns `(name, args)` of its response.
async fn call(router: &axum::Router, method: &str, args: Value) -> (String, Value) {
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, "c"]],
    });
    let (status, v) = post(router, "/jmap/api", &body).await;
    assert_eq!(status, StatusCode::OK);
    let r = &v["methodResponses"][0];
    (r[0].as_str().unwrap().to_string(), r[1].clone())
}

async fn session_core(router: &axum::Router) -> Value {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/.well-known/jmap")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["capabilities"]["urn:ietf:params:jmap:core"].clone()
}

fn fake_ids(n: usize) -> Value {
    Value::Array((0..n).map(|i| json!(format!("no-such-{i}"))).collect())
}

#[tokio::test]
async fn advertised_values_are_the_enforced_ones() {
    let app = router("fixtures/jmap-incremental.lua");
    let core = session_core(&app).await;
    use saehrimnir::jmap_limits as l;
    assert_eq!(core["maxSizeRequest"], json!(l::MAX_SIZE_REQUEST));
    assert_eq!(core["maxSizeUpload"], json!(l::MAX_SIZE_UPLOAD));
    assert_eq!(
        core["maxConcurrentRequests"],
        json!(l::MAX_CONCURRENT_REQUESTS)
    );
    assert_eq!(core["maxConcurrentUpload"], json!(l::MAX_CONCURRENT_UPLOAD));
    assert_eq!(core["maxCallsInRequest"], json!(l::MAX_CALLS_IN_REQUEST));
    assert_eq!(core["maxObjectsInGet"], json!(l::MAX_OBJECTS_IN_GET));
    assert_eq!(core["maxObjectsInSet"], json!(l::MAX_OBJECTS_IN_SET));
}

const API: &str = "/jmap/api";
const UPLOAD: &str = "/jmap/upload/account-1";
const EMPTY_ENVELOPE: &str = r#"{"using":["urn:ietf:params:jmap:core"],"methodCalls":[]}"#;

async fn assert_limit_problem(response: axum::response::Response, status: StatusCode, limit: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let problem: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(problem["type"], "urn:ietf:params:jmap:error:limit");
    assert_eq!(problem["status"], status.as_u16());
    assert_eq!(problem["limit"], limit);
}

#[tokio::test]
async fn body_size_limits_match_the_session() {
    let app = router("fixtures/jmap-incremental.lua");
    let core = session_core(&app).await;
    let api_limit = usize::try_from(core["maxSizeRequest"].as_u64().unwrap()).unwrap();
    let upload_limit = usize::try_from(core["maxSizeUpload"].as_u64().unwrap()).unwrap();
    let envelope_with_size = |size| {
        let mut bytes = EMPTY_ENVELOPE.as_bytes().to_vec();
        bytes.resize(size, b' ');
        Body::from(bytes)
    };

    let response = post_body(&app, API, envelope_with_size(api_limit)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = post_body(&app, API, envelope_with_size(api_limit + 1)).await;
    assert_limit_problem(response, StatusCode::BAD_REQUEST, "maxSizeRequest").await;

    let response = post_body(&app, UPLOAD, Body::from(vec![b'a'; upload_limit + 1])).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let response = post_body(&app, UPLOAD, Body::from(vec![b'a'; upload_limit])).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let upload: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(upload["size"], upload_limit);
}

#[tokio::test]
async fn concurrent_requests_are_capped_independently_for_api_and_upload() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    let fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/jmap-incremental.lua")).unwrap();
    let state = routes::AppState::for_test(SharedHandles::for_test(fixture));
    let latency = state.shared.latency.clone();
    let app = routes::router(state);
    let core = session_core(&app).await;
    latency.set("jmap", 60_000);

    let mut pending = Vec::new();
    for (uri, body, limit) in [
        (API, EMPTY_ENVELOPE, "maxConcurrentRequests"),
        (UPLOAD, "blob", "maxConcurrentUpload"),
    ] {
        for _ in 0..core[limit].as_u64().unwrap() {
            let mut request = Box::pin(post_body(&app, uri, Body::from(body)));
            // Each request reaches the latency knob while holding its slot.
            let mut context = Context::from_waker(Waker::noop());
            assert!(request.as_mut().poll(&mut context).is_pending());
            pending.push(request);
        }
        let mut excess = std::pin::pin!(post_body(&app, uri, Body::from(body)));
        let Poll::Ready(response) = excess
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("{limit} did not reject the excess request immediately");
        };
        assert_limit_problem(response, StatusCode::TOO_MANY_REQUESTS, limit).await;
    }
    drop(pending);
    latency.set("jmap", 0);
    assert_eq!(
        post_body(&app, API, Body::from(EMPTY_ENVELOPE))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post_body(&app, UPLOAD, Body::from("blob")).await.status(),
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn too_many_calls_is_a_request_level_limit_problem() {
    let app = router("fixtures/jmap-incremental.lua");
    let calls = |n: usize| -> Value {
        let c: Vec<Value> = (0..n)
            .map(|i| json!(["Mailbox/get", {"accountId": "account-1", "ids": []}, format!("c{i}")]))
            .collect();
        json!({ "using": ["urn:ietf:params:jmap:core"], "methodCalls": c })
    };
    let (status, _) = post(&app, "/jmap/api", &calls(16)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, v) = post(&app, "/jmap/api", &calls(17)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["type"], "urn:ietf:params:jmap:error:limit");
    assert_eq!(v["limit"], "maxCallsInRequest");
}

#[tokio::test]
async fn get_ids_over_the_limit_is_request_too_large() {
    let app = router("fixtures/jmap-incremental.lua");
    for method in ["Email/get", "Mailbox/get", "Thread/get", "Identity/get"] {
        let (name, v) = call(
            &app,
            method,
            json!({"accountId": "account-1", "ids": fake_ids(500)}),
        )
        .await;
        assert_eq!(name, method, "{method}: {v}");
        assert_eq!(v["notFound"].as_array().unwrap().len(), 500);
        let (name, v) = call(
            &app,
            method,
            json!({"accountId": "account-1", "ids": fake_ids(501)}),
        )
        .await;
        assert_eq!(name, "error", "{method}");
        assert_eq!(v["type"], "requestTooLarge", "{method}");
    }
}

/// `ids: null` returns everything only when everything fits.
#[tokio::test]
async fn get_all_over_the_limit_is_request_too_large_never_truncated() {
    let app = router("fixtures/jmap-bulk.lua");
    let (name, v) = call(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": null}),
    )
    .await;
    assert_eq!(name, "error");
    assert_eq!(v["type"], "requestTooLarge");
    let (name, v) = call(&app, "Mailbox/get", json!({"accountId": "account-1"})).await;
    assert_eq!(name, "Mailbox/get", "{v}");
}

/// An account holding more identities than `maxObjectsInGet` cannot be
/// listed: `Identity/get` without `ids` (a full listing) is
/// `requestTooLarge`, never a truncated list, and JMAP offers no
/// `Identity/query` to page it. A by-id read and a submission naming an
/// identity still work, so the account stays send-capable.
#[tokio::test]
async fn identity_listing_over_the_limit_is_request_too_large() {
    let path = "fixtures/jmap-many-identities.lua";
    let fix = saehrimnir::fixture::load(std::path::Path::new(path)).unwrap();
    assert!(
        fix.send_as_for("account-1").count() > saehrimnir::jmap_limits::MAX_OBJECTS_IN_GET,
        "the fixture must hold more identities than the advertised limit"
    );
    let app = router(path);
    for args in [
        json!({"accountId": "account-1"}),
        json!({"accountId": "account-1", "ids": null, "properties": ["id", "email"]}),
    ] {
        let (name, v) = call(&app, "Identity/get", args.clone()).await;
        assert_eq!(name, "error", "{args}: {v}");
        assert_eq!(v["type"], "requestTooLarge", "{args}");
    }
    let (name, v) = call(
        &app,
        "Identity/get",
        json!({"accountId": "account-1", "ids": ["identity-alias-500", "identity-account-1-test_example_com"]}),
    )
    .await;
    assert_eq!(name, "Identity/get", "{v}");
    assert_eq!(v["list"][0]["email"], "alias-500@example.com");
    assert_eq!(v["list"][1]["email"], "test@example.com");

    let body = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": [["EmailSubmission/set", {
            "accountId": "account-1",
            "create": { "s": {
                "identityId": "identity-account-1-test_example_com",
                "emailId": "draft-001",
            } },
            "onSuccessUpdateEmail": { "#s": { "mailboxIds": { "mbx-sent": true } } },
        }, "c"]],
    });
    let (status, v) = post(&app, "/jmap/api", &body).await;
    assert_eq!(status, StatusCode::OK);
    let set = &v["methodResponses"][0][1];
    assert_eq!(set["created"]["s"]["id"], "submission-1", "{v}");
}

#[tokio::test]
async fn set_over_the_limit_is_request_too_large_and_changes_nothing() {
    let app = router("fixtures/jmap-incremental.lua");
    let (_, before) = call(
        &app,
        "Mailbox/get",
        json!({"accountId": "account-1", "ids": []}),
    )
    .await;
    let mut update = serde_json::Map::new();
    for i in 0..250 {
        update.insert(format!("no-such-{i}"), json!({"keywords/$seen": true}));
    }
    let (name, v) = call(
        &app,
        "Email/set",
        json!({"accountId": "account-1", "update": update, "destroy": fake_ids(251)}),
    )
    .await;
    assert_eq!(name, "error");
    assert_eq!(v["type"], "requestTooLarge");
    let (_, after) = call(
        &app,
        "Mailbox/get",
        json!({"accountId": "account-1", "ids": []}),
    )
    .await;
    assert_eq!(before["state"], after["state"]);
    // At the limit the call runs (each id per-item notFound).
    let (name, v) = call(
        &app,
        "Email/set",
        json!({"accountId": "account-1", "update": update, "destroy": fake_ids(250)}),
    )
    .await;
    assert_eq!(name, "Email/set", "{v}");
}

#[tokio::test]
async fn max_changes_must_be_a_positive_integer_or_null() {
    let app = router("fixtures/jmap-incremental.lua");
    for bad in [json!(0), json!(-1), json!("1"), json!(1.5)] {
        let (name, v) = call(
            &app,
            "Email/changes",
            json!({"accountId": "account-1", "sinceState": "inc-0", "maxChanges": bad}),
        )
        .await;
        assert_eq!(name, "error", "{bad}");
        assert_eq!(v["type"], "invalidArguments", "{bad}");
    }
    let (name, v) = call(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "inc-0", "maxChanges": null}),
    )
    .await;
    assert_eq!(name, "Email/changes", "{v}");
    assert_eq!(v["hasMoreChanges"], false);
}

/// The four-step script (new, change, delete, move) paged one change at
/// a time: each page ends at a step's state, the last at the current
/// one, and each newState resumes the walk.
#[tokio::test]
async fn max_changes_pages_through_intermediate_states() {
    let app = router("fixtures/jmap-incremental.lua");
    let mut states = vec!["inc-0".to_string()];
    for expect in ["new", "change", "delete", "move"] {
        let (status, v) = post(&app, "/test/fixture/step", &json!({"expect": expect})).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        states.push(v["state"].as_str().unwrap().to_string());
    }
    let mut since = states[0].clone();
    let mut pages = Vec::new();
    loop {
        let (name, v) = call(
            &app,
            "Email/changes",
            json!({"accountId": "account-1", "sinceState": since, "maxChanges": 1}),
        )
        .await;
        assert_eq!(name, "Email/changes", "{v}");
        let n = ["created", "updated", "destroyed"]
            .iter()
            .map(|k| v[k].as_array().unwrap().len())
            .sum::<usize>();
        assert!(n <= 1, "{v}");
        pages.push(v.clone());
        since = v["newState"].as_str().unwrap().to_string();
        if v["hasMoreChanges"] == false {
            break;
        }
    }
    assert_eq!(pages.len(), 4);
    let ends: Vec<&str> = pages
        .iter()
        .map(|p| p["newState"].as_str().unwrap())
        .collect();
    assert_eq!(
        ends,
        states[1..].iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(pages[0]["created"], json!(["email-003"]));
    assert_eq!(pages[1]["updated"], json!(["email-002"]));
    assert_eq!(pages[2]["destroyed"], json!(["email-001"]));
    assert_eq!(pages[3]["updated"], json!(["email-002"]));

    // Uncapped (and capped generously) is still one page to the end.
    let (_, v) = call(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "inc-0", "maxChanges": 3}),
    )
    .await;
    assert_eq!(v["hasMoreChanges"], false);
    assert_eq!(v["newState"], json!(states[4]));

    // Mailbox/changes pages by the same rule and keeps updatedProperties
    // page-local.
    let (name, v) = call(
        &app,
        "Mailbox/changes",
        json!({"accountId": "account-1", "sinceState": "inc-0", "maxChanges": 1}),
    )
    .await;
    assert_eq!(name, "Mailbox/changes", "{v}");
    assert!(v.get("updatedProperties").is_some(), "{v}");
}
