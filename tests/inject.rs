#![allow(clippy::unwrap_used)]

//! Integration tests for `POST /test/email`: on-demand delivery of a
//! raw RFC 822 message with no authored change step, committed as one
//! transition through the same path a scripted `email_create` takes.
//!
//! One transition visible through `Email/changes`, raw headers and MIME
//! parts reaching `bodyValues`, the script cursor left alone,
//! never-reissued ids, reset dropping the message, and refusals that
//! mint nothing.

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{lua, routes};

fn router() -> saehrimnir::web::Router {
    let path = std::path::Path::new("fixtures/jmap-incremental.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    let handles = SharedHandles::for_test(fix);
    routes::router(routes::AppState::for_test(handles))
}

async fn post(router: &saehrimnir::web::Router, uri: &str, body: &Value) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

async fn jmap(router: &saehrimnir::web::Router, method: &str, args: Value) -> Value {
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, "c"]],
    });
    let (status, v) = post(router, "/jmap/api", &body).await;
    assert_eq!(status, StatusCode::OK);
    v["methodResponses"][0][1].clone()
}

const RAW: &str = "From: Alice <alice@example.org>\r\n\
To: test@example.com\r\n\
Subject: Injected\r\n\
Message-ID: <inj-1@example.org>\r\n\
Authentication-Results: mx.example.com; dkim=pass\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\
\r\n\
--b1\r\n\
Content-Type: text/plain\r\n\
\r\n\
hello\r\n\
--b1\r\n\
Content-Type: application/octet-stream; name=\"a.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\
Content-Disposition: attachment; filename=\"a.bin\"\r\n\
\r\n\
AAEC\r\n\
--b1--\r\n";

#[tokio::test]
async fn injected_email_lands_as_one_transition_without_moving_the_cursor() {
    let app = router();
    let before = jmap(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1", "ids": null }),
    )
    .await["state"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, v) = post(
        &app,
        "/test/email",
        &json!({ "mailbox_ids": ["mb-inbox"], "raw": RAW, "keywords": ["$flagged"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["ok"], true);
    assert_eq!(v["email_id"], "mock-email-3");
    assert_eq!(v["account_id"], "account-1");
    // Baseline inbox holds two messages, so the new one takes UID 3.
    assert_eq!(v["uids"], json!({ "mb-inbox": 3 }));
    assert_ne!(v["state"], before);

    let changes = jmap(
        &app,
        "Email/changes",
        json!({ "accountId": "account-1", "sinceState": before }),
    )
    .await;
    assert_eq!(changes["created"], json!(["mock-email-3"]));
    assert_eq!(changes["newState"], v["state"]);

    let got = jmap(
        &app,
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": ["mock-email-3"],
            "properties": ["subject", "keywords", "headers", "textBody", "bodyValues", "attachments", "hasAttachment"],
            "fetchAllBodyValues": true
        }),
    )
    .await;
    let email = &got["list"][0];
    assert_eq!(email["subject"], "Injected");
    assert_eq!(email["keywords"], json!({ "$flagged": true }));
    assert!(email["headers"].as_array().unwrap().contains(&json!({
        "name": "Authentication-Results",
        "value": " mx.example.com; dkim=pass"
    })));
    let text_part = email["textBody"][0]["partId"].as_str().unwrap();
    assert_eq!(email["bodyValues"][text_part]["value"], "hello");
    assert_eq!(email["hasAttachment"], true);
    assert_eq!(email["attachments"][0]["name"], "a.bin");
    assert_eq!(email["attachments"][0]["size"], 3);

    // The script cursor never moved: the first scripted step still applies.
    let (status, v) = post(&app, "/test/fixture/step", &json!({ "expect": "new" })).await;
    assert_eq!(status, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn injected_ids_are_never_reissued() {
    let app = router();
    let body = json!({ "mailbox_ids": ["mb-inbox"], "raw": RAW });
    let (_, a) = post(&app, "/test/email", &body).await;
    let (_, b) = post(&app, "/test/email", &body).await;
    assert_eq!(a["email_id"], "mock-email-3");
    assert_eq!(b["email_id"], "mock-email-4");
    assert_eq!(b["uids"], json!({ "mb-inbox": 4 }));
}

#[tokio::test]
async fn reset_drops_injected_mail() {
    let app = router();
    let body = json!({ "mailbox_ids": ["mb-inbox"], "raw": RAW });
    let (status, _) = post(&app, "/test/email", &body).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post(&app, "/test/fixture/reset", &json!({})).await;
    assert!(status.is_success());
    let got = jmap(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["mock-email-3"] }),
    )
    .await;
    assert_eq!(got["notFound"], json!(["mock-email-3"]));
}

#[tokio::test]
async fn refused_requests_change_nothing() {
    let app = router();
    let cases = [
        (json!({ "raw": RAW }), StatusCode::BAD_REQUEST),
        (
            json!({ "mailbox_ids": [], "raw": RAW }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "mailbox_ids": ["mb-inbox", "mb-inbox"], "raw": RAW }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "mailbox_ids": ["mb-inbox"] }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "mailbox_ids": ["mb-inbox"], "raw": RAW, "received_at": "2026-01-01 00:00:00" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "mailbox_ids": ["mb-inbox"], "raw": RAW, "thread_id": "" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "mailbox_ids": ["mb-nope"], "raw": RAW }),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (body, want) in cases {
        let (status, v) = post(&app, "/test/email", &body).await;
        assert_eq!(status, want, "{body} -> {v}");
    }
    // Nothing was minted by the refusals.
    let (_, v) = post(
        &app,
        "/test/email",
        &json!({
            "mailbox_ids": ["mb-inbox"], "raw": RAW,
            "received_at": "2030-05-01T12:00:00Z", "thread_id": "pinned-thread"
        }),
    )
    .await;
    assert_eq!(v["email_id"], "mock-email-3");
    let got = jmap(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["mock-email-3"], "properties": ["receivedAt", "threadId"] }),
    )
    .await;
    assert_eq!(got["list"][0]["receivedAt"], "2030-05-01T12:00:00Z");
    assert_eq!(got["list"][0]["threadId"], "pinned-thread");
}

#[tokio::test]
async fn delivery_and_upload_leave_scripted_ids_available_after_reset_too() {
    let source = r#"
        fixture { name = "reserved" }
        account { id = "a", name = "test@example.org" }
        mailbox { id = "mb", name = "Inbox" }
        function message(id)
            return { id = id, mailbox_ids = {"mb"}, received_at = "2026-01-15T10:00:00Z", body_text = "test" }
        end
        local msg = message("attached")
        msg.attachments = {}
        for i, blob in ipairs({"blob-mock-email-3-text", "uploadblob-1"}) do
            msg.attachments[i] = { blob_id = blob, name = "file", content_type = "text/plain",
                                   data_path = "fixtures/blobs/sample.txt" }
        end
        change { id = "first", email_create = {message("mock-email-1")} }
        change { id = "later", email_create = {message("mock-email-2-html"), msg, message("mock-email-99")} }
    "#;
    let fix = lua::load_source(source, "@reserved").unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    for _ in 0..2 {
        let (status, v) = post(
            &app,
            "/test/email",
            &json!({"mailbox_ids": ["mb"], "raw": RAW}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["email_id"], "mock-email-4");
        let (status, v) = post(&app, "/jmap/upload/a", &json!("data")).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        assert_eq!(v["blobId"], "uploadblob-2");
        for id in ["first", "later"] {
            let (status, v) = post(&app, "/test/fixture/step", &json!({"expect": id})).await;
            assert_eq!(status, StatusCode::OK, "{v}");
        }
        let (status, v) = post(&app, "/test/fixture/reset", &json!({})).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{v}");
    }
}
