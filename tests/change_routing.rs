#![allow(clippy::unwrap_used)]

//! Per-lifetime change routing: an id reissued across accounts inside
//! one step lands each raw create in its own account's Gmail history
//! exactly once, Graph push `changeType` follows each account's
//! presence ends (a same-account reissue notifies `updated`), and
//! `Email/import` projects Cc, Bcc, Reply-To and the Date-derived
//! `sentAt`.

use std::path::Path;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use saehrimnir::shared::SharedHandles;
use saehrimnir::{
    fixture::{self, Body as EmailBody, ChangeOp, ChangeStep, Email},
    gmail, graph, routes,
};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn post(
    router: &Router,
    path: &str,
    content_type: &str,
    body: impl Into<Body>,
    expected: StatusCode,
) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::CONTENT_TYPE, content_type)
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        expected,
        "{path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn step(router: &Router) {
    post(
        router,
        "/test/fixture/step",
        "application/json",
        json!({"expect": "reissue"}).to_string(),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn graph_push_classifies_message_presence_per_account() {
    let mut fixture = fixture::load(Path::new("fixtures/shared-rights.toml")).unwrap();
    let alice = fixture.emails_for("account-alice").next().unwrap().clone();
    let mut bob = fixture.emails_for("account-bob").next().unwrap().clone();
    bob.id = "bob-arrival".into();
    let mut second = bob.clone();
    second.id = "bob-second".into();
    fixture.change_script = vec![ChangeStep {
        id: "reissue".into(),
        ops: vec![
            ChangeOp::EmailDestroy {
                id: alice.id.clone(),
            },
            ChangeOp::EmailCreate(Box::new(alice)),
            ChangeOp::EmailCreate(Box::new(bob)),
            ChangeOp::EmailCreate(Box::new(second)),
        ],
    }];
    let state = routes::AppState::for_test(SharedHandles::for_test(fixture));
    let push = state.shared.push.clone();
    let graph = graph::router(graph::AppState::for_test(state.shared.clone()));
    let mut subscriptions = Vec::new();
    for account in ["account-alice", "account-bob"] {
        let sub = post(
            &graph,
            "/v1.0/subscriptions",
            "application/json",
            json!({
                "resource": format!("users/{account}/messages"),
                "notificationUrl": "http://127.0.0.1:9/notify",
            })
            .to_string(),
            StatusCode::CREATED,
        )
        .await;
        subscriptions.push(sub["id"].clone());
    }
    step(&routes::router(state)).await;

    let log = push.graph_log();
    assert_eq!(log.len(), 2);
    for (index, kind, id) in [
        (0, "updated", "email-alice-001"),
        (1, "created", "bob-arrival"),
    ] {
        let note = &log[index]["body"]["value"][0];
        assert_eq!(note["subscriptionId"], subscriptions[index]);
        assert_eq!(note["changeType"], kind);
        assert_eq!(note["resourceData"]["id"], id);
    }
    let bob_changes = log[1]["body"]["value"].as_array().unwrap();
    assert_eq!(bob_changes.len(), 2);
    assert_eq!(bob_changes[1]["resourceData"]["id"], "bob-second");
}

async fn gmail_history(router: &Router, token: &str) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::get("/gmail/v1/users/me/history?startHistoryId=1")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn history_adds_project_each_lifetimes_own_body_and_account() {
    let mut fixture = fixture::load(Path::new("fixtures/shared-rights.toml")).unwrap();
    let mut alice = fixture.emails_for("account-alice").next().unwrap().clone();
    let mut bob = fixture.emails_for("account-bob").next().unwrap().clone();
    let id = "reused";
    alice.id = id.into();
    alice.body = EmailBody::text("Alice lifetime".into());
    bob.id = id.into();
    bob.body = EmailBody::text("Bob lifetime".into());
    fixture.change_script = vec![ChangeStep {
        id: "reissue".into(),
        ops: vec![
            ChangeOp::EmailCreate(Box::new(alice)),
            ChangeOp::EmailDestroy { id: id.into() },
            ChangeOp::EmailCreate(Box::new(bob)),
        ],
    }];
    let handles = SharedHandles::for_test(fixture);
    let mail = gmail::AppState::for_test(handles.clone());
    let tokens = mail.shared.token_store.clone();
    let mail = gmail::router(mail);
    step(&routes::router(routes::AppState::for_test(handles))).await;

    for (account, snippet) in [
        ("account-alice", "Alice lifetime"),
        ("account-bob", "Bob lifetime"),
    ] {
        let token = tokens.mint("authorization_code", account);
        let history = gmail_history(&mail, &token).await;
        let record = &history["history"][0];
        let adds = record["messagesAdded"].as_array().unwrap();
        assert_eq!(adds.len(), 1, "{account}");
        assert_eq!(adds[0]["message"]["id"], id, "{account}");
        assert_eq!(adds[0]["message"]["snippet"], snippet, "{account}");
        if account == "account-alice" {
            assert_eq!(record["messagesDeleted"][0]["message"]["id"], id);
        } else {
            assert!(record.get("messagesDeleted").is_none());
        }
    }
}

#[tokio::test]
async fn gmail_history_preserves_threads_after_later_replacement() {
    let mut fixture = fixture::load(Path::new("fixtures/shared-rights.toml")).unwrap();
    let mut alice = fixture.emails_for("account-alice").next().unwrap().clone();
    let id = "reused";
    alice.id = id.into();
    alice.thread_id = "original-thread".into();
    alice
        .keywords
        .retain(|keyword| keyword != "$seen" && keyword != "$flagged");
    alice.body = EmailBody::text("Original lifetime".into());
    let mut replacement = alice.clone();
    replacement.thread_id = "replacement-thread".into();
    replacement.body = EmailBody::text("Replacement lifetime".into());
    fixture.change_script = vec![
        ChangeStep {
            id: "first".into(),
            ops: vec![ChangeOp::EmailCreate(Box::new(alice))],
        },
        ChangeStep {
            id: "relabel".into(),
            ops: vec![ChangeOp::EmailUpdate {
                id: id.into(),
                patch: json!({"keywords/$seen": true, "keywords/$flagged": true}),
            }],
        },
        ChangeStep {
            id: "retire".into(),
            ops: vec![ChangeOp::EmailDestroy { id: id.into() }],
        },
        ChangeStep {
            id: "replace".into(),
            ops: vec![ChangeOp::EmailCreate(Box::new(replacement))],
        },
    ];
    let handles = SharedHandles::for_test(fixture);
    let mail = gmail::AppState::for_test(handles.clone());
    let token = mail
        .shared
        .token_store
        .mint("authorization_code", "account-alice");
    let admin = routes::router(routes::AppState::for_test(handles));
    for id in ["first", "relabel", "retire", "replace"] {
        post(
            &admin,
            "/test/fixture/step",
            "application/json",
            json!({"expect": id}).to_string(),
            StatusCode::OK,
        )
        .await;
    }

    let history = gmail_history(&gmail::router(mail), &token).await;
    let records = history["history"].as_array().unwrap();
    assert_eq!(records.len(), 4);
    assert_eq!(
        records[0]["messagesAdded"][0]["message"]["snippet"],
        "Original lifetime"
    );
    let original = json!({"id": id, "threadId": "original-thread"});
    assert_eq!(
        records[1]["labelsAdded"],
        json!([{"message": original, "labelIds": ["STARRED"]}])
    );
    assert_eq!(
        records[1]["labelsRemoved"],
        json!([{"message": original, "labelIds": ["UNREAD"]}])
    );
    assert_eq!(
        records[2]["messagesDeleted"],
        json!([{"message": original}])
    );
    assert_eq!(
        records[3]["messagesAdded"][0]["message"]["threadId"],
        "replacement-thread"
    );
    assert_eq!(
        records[3]["messagesAdded"][0]["message"]["snippet"],
        "Replacement lifetime"
    );
}

#[tokio::test]
async fn gmail_labels_compare_only_within_the_same_lifetime() {
    let mut fixture = fixture::load(Path::new("fixtures/shared-rights.toml")).unwrap();
    let mut replacement = fixture.emails_for("account-alice").next().unwrap().clone();
    let id = replacement.id.clone();
    replacement.keywords.retain(|keyword| keyword != "$flagged");
    replacement.keywords.push("$flagged".into());
    // Ensure the two label sets differ even if the fixture starts starred.
    fixture
        .emails
        .iter_mut()
        .find(|email| email.id == id)
        .unwrap()
        .keywords
        .retain(|keyword| keyword != "$flagged");
    fixture.observe_all();
    fixture.change_script = vec![ChangeStep {
        id: "reissue".into(),
        ops: vec![
            ChangeOp::EmailDestroy { id: id.clone() },
            ChangeOp::EmailCreate(Box::new(replacement)),
        ],
    }];
    let handles = SharedHandles::for_test(fixture);
    let mail = gmail::AppState::for_test(handles.clone());
    let token = mail
        .shared
        .token_store
        .mint("authorization_code", "account-alice");
    step(&routes::router(routes::AppState::for_test(handles))).await;

    let history = gmail_history(&gmail::router(mail), &token).await;
    // The reissue is cut into two records of the one transition: a
    // client drains each record adds-first, so "delete then add" of one
    // id must not share a record (it would read Created, Destroyed).
    let records = history["history"].as_array().unwrap();
    assert_eq!(records.len(), 2, "{history:#}");
    assert_eq!(records[0]["id"], records[1]["id"]);
    for record in records {
        assert!(record.get("labelsAdded").is_none());
        assert!(record.get("labelsRemoved").is_none());
    }
    assert!(records[0].get("messagesAdded").is_none());
    assert_eq!(records[0]["messagesDeleted"][0]["message"]["id"], id);
    assert!(records[1].get("messagesDeleted").is_none());
    let message = &records[1]["messagesAdded"][0]["message"];
    assert_eq!(message["id"], id);
    assert!(
        message["labelIds"]
            .as_array()
            .unwrap()
            .contains(&json!("STARRED"))
    );
}

/// An id reissued twice inside one step has three lifetime events past
/// the first delete: the short-lived middle lifetime is added then
/// deleted, and the survivor added last. Each record is drained
/// adds-first, so the history must cut wherever an add follows a delete
/// of the same id: Destroyed, Created, Destroyed, Created.
#[tokio::test]
async fn gmail_history_replays_every_lifetime_of_a_reissued_id_in_order() {
    let mut fixture = fixture::load(Path::new("fixtures/shared-rights.toml")).unwrap();
    let original = fixture.emails_for("account-alice").next().unwrap().clone();
    let id = original.id.clone();
    fixture.change_script = vec![ChangeStep {
        id: "reissue".into(),
        ops: vec![
            ChangeOp::EmailDestroy { id: id.clone() },
            ChangeOp::EmailCreate(Box::new(original.clone())),
            ChangeOp::EmailDestroy { id: id.clone() },
            ChangeOp::EmailCreate(Box::new(original)),
        ],
    }];
    let handles = SharedHandles::for_test(fixture);
    let mail = gmail::AppState::for_test(handles.clone());
    let token = mail
        .shared
        .token_store
        .mint("authorization_code", "account-alice");
    step(&routes::router(routes::AppState::for_test(handles))).await;

    let history = gmail_history(&gmail::router(mail), &token).await;
    let records = history["history"].as_array().unwrap();
    let shape: Vec<(usize, usize)> = records
        .iter()
        .map(|r| {
            let n = |k: &str| r.get(k).and_then(Value::as_array).map_or(0, Vec::len);
            (n("messagesAdded"), n("messagesDeleted"))
        })
        .collect();
    // (messagesAdded, messagesDeleted) per record.
    assert_eq!(shape, [(0, 1), (1, 1), (1, 0)], "{history:#}");
    assert!(records.iter().all(|r| r["id"] == records[0]["id"]));
    for r in records {
        for key in ["messagesAdded", "messagesDeleted"] {
            if let Some(list) = r.get(key).and_then(Value::as_array) {
                assert!(list.iter().all(|m| m["message"]["id"] == id));
            }
        }
    }
}

#[tokio::test]
async fn jmap_import_projects_recipient_headers_and_sent_date() {
    let fixture = fixture::load(Path::new("fixtures/send-small.toml")).unwrap();
    let received_at = fixture.delivery_anchor();
    let router = routes::router(routes::AppState::for_test(SharedHandles::for_test(fixture)));
    let raw = concat!(
        "From: sender@example.com\r\n",
        "Cc: Team: Alice <alice@example.com>, bob@example.com;\r\n",
        "Bcc: private@example.com\r\n",
        "Reply-To: Replies <replies@example.com>\r\n",
        "Date: Tue, 10 Nov 2026 15:24:36 +0530\r\n",
        "\r\nBody\r\n",
    );
    let upload = post(
        &router,
        "/jmap/upload/account-1",
        "message/rfc822",
        raw,
        StatusCode::CREATED,
    )
    .await;
    let response = post(
        &router,
        "/jmap/api",
        "application/json",
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [
                ["Email/import", {
                    "accountId": "account-1",
                    "emails": {"raw": {
                        "blobId": upload["blobId"],
                        "mailboxIds": {"mbx-drafts": true}
                    }}
                }, "import"]
            ]
        })
        .to_string(),
        StatusCode::OK,
    )
    .await;
    let id = response["methodResponses"][0][1]["created"]["raw"]["id"]
        .as_str()
        .unwrap();
    let response = post(
        &router,
        "/jmap/api",
        "application/json",
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [
                ["Email/get", {
                    "accountId": "account-1",
                    "ids": [id],
                    "properties": ["cc", "bcc", "replyTo", "sentAt", "receivedAt"]
                }, "get"]
            ]
        })
        .to_string(),
        StatusCode::OK,
    )
    .await;
    let email = &response["methodResponses"][0][1]["list"][0];
    assert_eq!(
        email["cc"],
        json!([
            {"name": "Alice", "email": "alice@example.com"},
            {"name": null, "email": "bob@example.com"}
        ])
    );
    assert_eq!(email["bcc"][0]["email"], "private@example.com");
    assert_eq!(
        email["replyTo"],
        json!([{"name": "Replies", "email": "replies@example.com"}])
    );
    assert_eq!(email["sentAt"], "2026-11-10T09:54:36Z");
    assert_eq!(email["receivedAt"], format!("{received_at:.0}"));
}

#[test]
fn raw_delivery_uses_received_at_when_date_is_missing_or_invalid() {
    let received_at = fixture::parse_ts("2026-01-15T10:00:00Z").unwrap();
    for raw in [
        "From: sender@example.com\r\n\r\nBody",
        "From: sender@example.com\r\nDate: 31 Feb 2026 10:00:00 +0000\r\n\r\nBody",
    ] {
        let email = Email::from_raw_rfc822(
            "raw".into(),
            "account-1".into(),
            None,
            vec![],
            vec![],
            received_at,
            raw.as_bytes(),
        );
        assert_eq!(email.sent_at, received_at);
    }
}
