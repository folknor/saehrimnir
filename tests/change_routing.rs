#![allow(clippy::unwrap_used)]

use std::path::Path;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use saehrimnir::{
    fixture::{self, ChangeOp, ChangeStep, Email, GmailHistory},
    push::GraphSubscription,
    routes, shared,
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
    fixture.change_script = vec![ChangeStep {
        id: "reissue".into(),
        ops: vec![
            ChangeOp::EmailDestroy {
                id: alice.id.clone(),
            },
            ChangeOp::EmailCreate(Box::new(alice)),
            ChangeOp::EmailCreate(Box::new(bob)),
        ],
    }];
    let state = routes::AppState::for_test(shared::handle(fixture));
    let push = state.shared.push.clone();
    for account in ["account-alice", "account-bob"] {
        push.graph_create_subscription(GraphSubscription {
            id: account.into(),
            account_id: account.into(),
            resource: format!("users/{account}/messages"),
            change_type: "created,updated,deleted".into(),
            client_state: None,
            notification_url: "http://127.0.0.1:9/notify".into(),
            expiration: "2026-12-31T00:00:00Z".into(),
        });
    }
    step(&routes::router(state)).await;

    let log = push.graph_log();
    assert_eq!(log.len(), 2);
    for (index, account, kind, id) in [
        (0, "account-alice", "updated", "email-alice-001"),
        (1, "account-bob", "created", "bob-arrival"),
    ] {
        let note = &log[index]["body"]["value"][0];
        assert_eq!(note["subscriptionId"], account);
        assert_eq!(note["changeType"], kind);
        assert_eq!(note["resourceData"]["id"], id);
    }
}

#[tokio::test]
async fn raw_history_adds_follow_the_account_of_each_lifetime() {
    let mut fixture = fixture::load(Path::new("fixtures/shared-rights.toml")).unwrap();
    let mut alice = fixture.emails_for("account-alice").next().unwrap().clone();
    let mut bob = fixture.emails_for("account-bob").next().unwrap().clone();
    let id = "reused";
    alice.id = id.into();
    bob.id = id.into();
    fixture.change_script = vec![ChangeStep {
        id: "reissue".into(),
        ops: vec![
            ChangeOp::EmailCreate(Box::new(alice)),
            ChangeOp::EmailDestroy { id: id.into() },
            ChangeOp::EmailCreate(Box::new(bob)),
        ],
    }];
    let handle = shared::handle(fixture);
    step(&routes::router(routes::AppState::for_test(std::sync::Arc::clone(&handle)))).await;

    let fixture = handle.read().unwrap();
    for (account, deleted) in [("account-alice", vec![id]), ("account-bob", vec![])] {
        let GmailHistory::Delta { records, .. } = fixture.gmail_history_since(account, 1) else {
            panic!("missing history for {account}");
        };
        assert_eq!(records.len(), 1, "{account}");
        assert_eq!(records[0].messages_added, [id], "{account}");
        assert_eq!(records[0].messages_deleted, deleted, "{account}");
    }
}

#[tokio::test]
async fn jmap_import_projects_recipient_headers_and_sent_date() {
    let fixture = fixture::load(Path::new("fixtures/send-small.toml")).unwrap();
    let received_at = fixture.delivery_anchor();
    let router = routes::router(routes::AppState::for_test(shared::handle(fixture)));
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
