#![allow(clippy::unwrap_used)]

//! End-to-end Microsoft Graph mail-sync tests against the canonical
//! fixture, driven via `Router::oneshot` (no socket bind).

use std::sync::Arc;

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, graph, lua};

fn router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn get_json(uri: &str) -> (StatusCode, Value) {
    get_json_with(router(), uri).await
}

async fn get_json_with(router: saehrimnir::web::Router, uri: &str) -> (StatusCode, Value) {
    get_json_with_consistency(router, uri, None).await
}

async fn get_json_with_consistency(
    router: saehrimnir::web::Router,
    uri: &str,
    consistency: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "127.0.0.1:9999")
        .header(header::AUTHORIZATION, "Bearer doesnt-matter");
    if let Some(level) = consistency {
        request = request.header("ConsistencyLevel", level);
    }
    let resp = router
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    (status, v)
}

async fn get_raw(
    router: saehrimnir::web::Router,
    uri: &str,
) -> (StatusCode, Vec<u8>, http::HeaderMap) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, bytes.to_vec(), headers)
}

fn attach_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-attach.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Send a request with an optional JSON body and return (status, body).
/// Clones the router, so the same `app` can be reused across calls.
async fn send_json(
    app: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    send_json_with_headers(app, method, uri, body, &[]).await
}

async fn send_json_with_headers(
    app: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:9999")
        .header(header::AUTHORIZATION, "Bearer doesnt-matter");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let body = match body {
        Some(b) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

#[tokio::test]
async fn graph_create_draft_then_send() {
    let app = router();

    // Create a draft (no Drafts-role mailbox in jmap-small, so it
    // falls back to the first mailbox).
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/messages",
        Some(json!({
            "subject": "Hi",
            "toRecipients": [{ "emailAddress": { "address": "bob@example.com" } }],
            "body": { "contentType": "text", "content": "Hello there" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(v["subject"], "Hi");
    let id = v["id"].as_str().unwrap().to_string();

    // Stored as a draft: a follow-up GET finds it.
    let (status, v) = get_json_with(app.clone(), &format!("/v1.0/me/messages/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["isDraft"], true);
    assert_eq!(
        v["toRecipients"][0]["emailAddress"]["address"],
        "bob@example.com"
    );

    // Send it (an empty body is POSTed); unknown id 404s.
    let (status, _) = send_json(&app, "POST", &format!("/v1.0/me/messages/{id}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _) = send_json(&app, "POST", "/v1.0/me/messages/ghost/send", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Graph serves one `body`: the HTML representation whenever one is
/// stored (with `contentType: html`), else the plain text. A structured
/// draft create with `contentType: "HTML"` stores HTML, which
/// reads back as HTML and assembles into `$value` as a text/html leaf.
#[tokio::test]
async fn graph_body_prefers_html_and_draft_create_stores_it() {
    let fix = fixture::load(std::path::Path::new("fixtures/body-html.toml")).unwrap();
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    for (id, ct, content) in [
        ("email-alt", "html", "<p>HTML version.</p>"),
        ("email-html", "html", "<p>Only HTML.</p>"),
    ] {
        let (_, v) = get_json_with(app.clone(), &format!("/v1.0/me/messages/{id}")).await;
        assert_eq!(v["body"]["contentType"], ct, "{id}");
        assert_eq!(v["body"]["content"], content, "{id}");
    }

    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/messages",
        Some(json!({
            "subject": "Rich",
            "body": { "contentType": "HTML", "content": "<p>rich</p>" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(v["body"]["contentType"], "html");
    let id = v["id"].as_str().unwrap().to_string();
    let (_, v) = get_json_with(app.clone(), &format!("/v1.0/me/messages/{id}")).await;
    assert_eq!(v["body"]["content"], "<p>rich</p>");
    let (_, raw, _) = get_raw(app.clone(), &format!("/v1.0/me/messages/{id}/$value")).await;
    let raw = String::from_utf8(raw).unwrap();
    assert!(
        raw.contains("Content-Type: text/html; charset=utf-8\r\n"),
        "{raw}"
    );
    assert!(raw.ends_with("\r\n\r\n<p>rich</p>"), "{raw}");
}

/// The send's move into Sent and its `$draft` drop land in ONE
/// transition, so everything the change log derives from it sees the
/// whole send: the Gmail label delta names the dropped `DRAFT`, and both
/// mailboxes' counts moved.
#[tokio::test]
async fn graph_send_records_the_draft_drop_in_its_transition() {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = graph::router(graph::AppState::for_test(handles));

    let (status, _) = send_json(&app, "POST", "/v1.0/me/messages/draft-001/send", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, v) = get_json_with(app.clone(), "/v1.0/me/messages/draft-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["isDraft"], false);
    assert_eq!(v["parentFolderId"], "mbx-sent");

    let fix = handle.read().unwrap();
    let fixture::GmailHistory::Delta { records, .. } = fix.gmail_history_since("account-1", 1)
    else {
        panic!("history from the seed is known");
    };
    assert_eq!(records.len(), 1, "one send, one transition: {records:?}");
    assert_eq!(
        records[0].labels_removed,
        vec![("draft-001".to_string(), vec!["DRAFT".to_string()])]
    );
    assert_eq!(
        records[0].labels_added,
        vec![("draft-001".to_string(), vec!["SENT".to_string()])]
    );
    let saehrimnir::fixture::ChangesPage {
        delta, counts_only, ..
    } = fix
        .jmap_changes(
            saehrimnir::fixture::JmapChangesKind::Mailbox,
            "fixture-state",
            "account-1",
            None,
        )
        .unwrap();
    assert_eq!(delta.updated, vec!["mbx-drafts", "mbx-sent"]);
    assert!(counts_only);
}

#[tokio::test]
async fn graph_raw_mime_draft_create_then_send() {
    // Raw MIME import POSTs the base64-encoded RFC 822 octets to
    // `/me/messages` with `Content-Type: text/plain`,
    // creating a draft it then sends. The mock must accept that body
    // shape (the `Json` extractor rejected it) and project the parsed
    // MIME into the draft, addressed per the MIME `To:`.
    let app = router();
    let raw = "From: test@example.com\r\n\
               To: alice@example.com\r\n\
               Subject: Read: your message\r\n\
               Message-ID: <mdn-1@example.com>\r\n\
               Content-Type: text/plain\r\n\r\n\
               Your message was displayed.\r\n";
    let b64 = saehrimnir::b64::encode(raw.as_bytes());
    let malformed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/me/messages")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(format!("{b64}=!")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let bytes = malformed.into_body().bytes().await.unwrap();
    let error: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        error["error"]["code"],
        "ErrorMimeContentInvalidBase64String"
    );

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/me/messages")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(b64))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["subject"], "Read: your message");
    assert_eq!(
        v["toRecipients"][0]["emailAddress"]["address"],
        "alice@example.com"
    );
    let id = v["id"].as_str().unwrap().to_string();

    // Stored as a draft: a follow-up GET finds it.
    let (status, got) = get_json_with(app.clone(), &format!("/v1.0/me/messages/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["isDraft"], true);

    // Send it (an empty body is POSTed to `.../send`). jmap-small has
    // no Sent-role mailbox, so the send acknowledges 202 without a Sent
    // transition.
    let (status, _) = send_json(&app, "POST", &format!("/v1.0/me/messages/{id}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn graph_draft_create_uses_the_named_accounts_live_mailboxes() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "graph-draft-mailboxes" })
        account({ id = "primary", name = "primary@example.test", primary = true })
        account({ id = "secondary", name = "secondary@example.test" })
        mailbox({ id = "primary-drafts", name = "Drafts", role = "drafts", account_id = "primary" })
        mailbox({ id = "secondary-first", name = "First", account_id = "secondary" })
        mailbox({ id = "secondary-drafts", name = "Drafts", role = "drafts", account_id = "secondary" })
        "#,
        "graph-draft-mailboxes",
    )
    .unwrap();
    let handles = SharedHandles::for_test(fix);
    let fixture = Arc::clone(&handles.fixture);
    let app = graph::router(graph::AppState::for_test(handles));
    let remove_mailbox = |id: &str| {
        fixture.write().unwrap().mutate(|fix| {
            let mut diff = fixture::MutationDiff::default();
            fix.destroy_mailbox_cascade(id, fixture::MemberPolicy::UnlinkDestroyOrphans, &mut diff);
            diff
        });
    };
    let post = async |content_type: &str, body: &str| {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1.0/users/secondary/messages")
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().bytes().await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let mime = saehrimnir::b64::encode(b"Subject: A raw draft\r\n\r\nBody\r\n");
    let valid = [
        ("application/json", r#"{"subject":"A JSON draft"}"#),
        ("text/plain", mime.as_str()),
    ];

    remove_mailbox("secondary-drafts");
    for (content_type, body) in valid {
        let (status, draft) = post(content_type, body).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(draft["parentFolderId"], "secondary-first");
        let fix = fixture.read().unwrap();
        let email = fix
            .graph_email("secondary", draft["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(email.mailbox_ids, ["secondary-first"]);
        assert!(fix.live_uid("secondary-first", &email.id).is_some());
        assert!(fix.uid_history("secondary-drafts").is_empty());
    }

    remove_mailbox("secondary-first");
    let state = fixture.read().unwrap().state_for("secondary").to_owned();
    for (content_type, body) in valid
        .into_iter()
        .chain([("application/json", "{"), ("text/plain", "!")])
    {
        let (status, error) = post(content_type, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "ErrorItemNotFound");
    }
    let fix = fixture.read().unwrap();
    assert_eq!(fix.state_for("secondary"), state);
    assert_eq!(fix.emails_for("secondary").count(), 0);
    assert!(fix.uid_history("primary-drafts").is_empty());
    assert!(fix.uid_history("secondary-first").is_empty());
}

#[tokio::test]
async fn graph_raw_mime_reply_stays_in_parent_conversation_after_send() {
    let (app, _) = send_router();
    let (status, parent) = get_json_with(app.clone(), "/v1.0/me/messages/email-001").await;
    assert_eq!(status, StatusCode::OK);
    let conversation = parent["conversationId"].as_str().unwrap();
    let raw = "From: test@example.com\r\n\
               To: alice@example.com\r\n\
               Subject: Re: Hello\r\n\
               Message-ID: <reply@example.com>\r\n\
               In-Reply-To: <email-001@example.com>\r\n\
               References: <email-001@example.com>\r\n\
               Content-Type: text/plain\r\n\r\n\
               Reply body.\r\n";
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/me/messages")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(saehrimnir::b64::encode(raw.as_bytes())))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().bytes().await.unwrap();
    let draft: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(draft["conversationId"], conversation);
    assert_eq!(draft["parentFolderId"], "mbx-drafts");
    let id = draft["id"].as_str().unwrap();

    let (status, _) = send_json(&app, "POST", &format!("/v1.0/me/messages/{id}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, sent) = get_json_with(app, &format!("/v1.0/me/messages/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent["parentFolderId"], "mbx-sent");
    assert_eq!(sent["isDraft"], false);
    assert_eq!(sent["conversationId"], conversation);
}

#[tokio::test]
async fn graph_json_draft_create_stores_file_attachments_and_refuses_unsupported_fields() {
    let (app, fixture) = send_router();
    let attachment = json!({
        "@odata.type": "#microsoft.graph.fileAttachment",
        "name": "sample.png",
        "contentType": "image/png",
        "contentBytes": "AAEC/w==",
        "isInline": true,
        "contentId": "sample@example.com",
    });
    let mut corrupt = attachment.clone();
    corrupt["contentBytes"] = json!("!");
    let (before_state, before_sequence) = {
        let fixture = fixture.read().unwrap();
        (
            fixture.primary_state().to_string(),
            fixture.synthetic_email_seq,
        )
    };
    let malformed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/me/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let bytes = malformed.into_body().bytes().await.unwrap();
    let error: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["error"]["code"], "BadRequest");

    for (field, value) in [
        (
            "internetMessageHeaders",
            json!([{ "name": "X-Test", "value": "test" }]),
        ),
        ("isReadReceiptRequested", json!("true")),
        ("importance", json!("high")),
        ("singleValueExtendedProperties", json!({})),
        (
            "singleValueExtendedProperties",
            json!([{ "id": "Integer 0x1081", "value": 102 }]),
        ),
        ("unmodelled", Value::Null),
        (
            "attachments",
            json!([attachment.clone(), { "@odata.type": "#microsoft.graph.itemAttachment" }]),
        ),
        ("attachments", json!([corrupt])),
        ("toRecipients", json!([{ "emailAddress": {} }])),
    ] {
        let mut body = json!({ "subject": "Refused draft" });
        body[field] = value;
        let (status, response) = send_json(&app, "POST", "/v1.0/me/messages", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {response}");
        assert_eq!(response["error"]["code"], "ErrorInvalidRequest");
    }
    {
        let fixture = fixture.read().unwrap();
        assert_eq!(fixture.primary_state(), before_state);
        assert_eq!(fixture.synthetic_email_seq, before_sequence);
    }

    let (status, draft) = send_json(
        &app,
        "POST",
        "/v1.0/me/messages",
        Some(json!({
            "subject": "With a file",
            "isReadReceiptRequested": true,
            "attachments": [attachment],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["hasAttachments"], true);
    assert_eq!(draft["isReadReceiptRequested"], true);
    let id = draft["id"].as_str().unwrap();
    let (_, stored) = get_json_with(app.clone(), &format!("/v1.0/me/messages/{id}")).await;
    assert_eq!(stored["isReadReceiptRequested"], true);

    let (status, _) = send_json(&app, "POST", &format!("/v1.0/me/messages/{id}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, sent) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/messages/{id}?$expand=attachments"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent["parentFolderId"], "mbx-sent");
    assert_eq!(sent["isReadReceiptRequested"], true);
    let part = &sent["attachments"][0];
    for field in [
        "name",
        "contentType",
        "contentBytes",
        "isInline",
        "contentId",
    ] {
        assert_eq!(part[field], attachment[field], "{field}");
    }
    let bytes = message_bytes(&app, id).await;
    assert!(bytes.contains("\r\nContent-ID: <sample@example.com>\r\n"));
    assert!(bytes.contains("\r\nAAEC/w==\r\n"));

    let (status, _) = send_json(
        &app,
        "POST",
        "/v1.0/users/account-1/messages",
        Some(json!({ "attachments": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn graph_settings_stubs() {
    let app = router();

    // mailboxSettings: GET reports a disabled auto-reply; PATCH echoes.
    let (status, v) = send_json(
        &app,
        "GET",
        "/v1.0/me/mailboxSettings?$select=automaticRepliesSetting",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["automaticRepliesSetting"]["status"], "disabled");

    let (status, v) = send_json(
        &app,
        "PATCH",
        "/v1.0/me/mailboxSettings",
        Some(json!({ "automaticRepliesSetting": { "status": "alwaysEnabled" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["automaticRepliesSetting"]["status"], "alwaysEnabled");

    // messageRules: empty list, create echoes an id.
    let (status, v) = send_json(&app, "GET", "/v1.0/me/mailFolders/inbox/messageRules", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["value"].as_array().unwrap().is_empty());
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/mailFolders/inbox/messageRules",
        Some(json!({ "displayName": "Rule" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(v["id"].is_string());

    // subscriptions: create echoes the expiration; delete is 204.
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/subscriptions",
        Some(json!({ "resource": "/me/messages", "expirationDateTime": "2026-07-01T00:00:00Z" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(v["id"].is_string());
    assert_eq!(v["expirationDateTime"], "2026-07-01T00:00:00Z");
    let (status, _) = send_json(
        &app,
        "DELETE",
        "/v1.0/subscriptions/mock-subscription-1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Folder CRUD needs a Deleted Items folder: a Graph DELETE is
/// recoverable and moves the folder there (see `delete_folder_core`), so
/// an account without one refuses the delete as a fixture gap.
fn router_with_deleted_items() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/mailbox-delete.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn graph_mailfolder_crud_round_trip() {
    let app = router_with_deleted_items();

    // Create a top-level folder.
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/mailFolders",
        Some(json!({ "displayName": "Projects" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(v["displayName"], "Projects");
    let id = v["id"].as_str().unwrap().to_string();

    // Create a child under the inbox.
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/mailFolders/mbx-inbox/childFolders",
        Some(json!({ "displayName": "Sub" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(v["parentFolderId"], "mbx-inbox");

    // Work is already a root folder, so the first rename is refused.
    let (status, v) = send_json(
        &app,
        "PATCH",
        &format!("/v1.0/me/mailFolders/{id}"),
        Some(json!({ "displayName": "work" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["code"], "ErrorInvalidRequest");

    // Renaming to an available path succeeds before the move.
    let (status, v) = send_json(
        &app,
        "PATCH",
        &format!("/v1.0/me/mailFolders/{id}"),
        Some(json!({ "displayName": "Renamed Projects" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["displayName"], "Renamed Projects");

    let (status, v) = send_json(
        &app,
        "POST",
        &format!("/v1.0/me/mailFolders/{id}/move"),
        Some(json!({ "destinationId": "mbx-inbox" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["parentFolderId"], "mbx-inbox");

    // Delete it; it disappears from the folder list.
    let (status, _) = send_json(&app, "DELETE", &format!("/v1.0/me/mailFolders/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, v) = get_json_with(app, "/v1.0/me/mailFolders").await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(!ids.contains(&id.as_str()), "deleted folder still listed");
}

#[tokio::test]
async fn folder_move_resolves_scoped_aliases_and_refuses_invalid_ancestry() {
    let fix = fixture::load(std::path::Path::new("fixtures/mailbox-delete.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let app = graph::router(graph::AppState::for_test(shared.clone()));
    let work = "/v1.0/users/account-1/mailFolders/mbx-work/move";
    for (route, destination) in [
        (work, "missing"),
        (work, "mbx-other-inbox"),
        (work, "mbx-work"),
        (work, "mbx-work-sub"),
        ("/v1.0/me/mailFolders/mbx-inbox/move", "INBOX"),
    ] {
        let (status, body) = send_json(
            &app,
            "POST",
            route,
            Some(json!({"destinationId": destination})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{destination}: {body}");
        assert_eq!(body["error"]["code"], "ErrorInvalidRequest");
    }
    assert_eq!(
        shared.fixture.read().unwrap().primary_state(),
        shared.baseline.primary_state()
    );

    for (destination, parent) in [
        ("ARCHIVE", json!("mbx-archive")),
        ("MSGFOLDERROOT", Value::Null),
    ] {
        let (status, body) = send_json(
            &app,
            "POST",
            work,
            Some(json!({"destinationId": destination})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["parentFolderId"], parent);
    }
}

#[tokio::test]
async fn child_folder_create_resolves_only_live_parents_in_the_account() {
    let fix = fixture::load(std::path::Path::new("fixtures/mailbox-delete.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let app = graph::router(graph::AppState::for_test(shared.clone()));
    let work = "/v1.0/me/mailFolders/mbx-work";
    let (status, _) = send_json(&app, "DELETE", work, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, child) = send_json(
        &app,
        "POST",
        &format!("{work}/childFolders"),
        Some(json!({"displayName": "Child of recoverable folder"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(child["parentFolderId"], "mbx-work");

    let (status, _) = send_json(&app, "DELETE", work, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let before = shared.fixture.read().unwrap().primary_state().to_owned();
    for parent in ["mbx-work", "mbx-other-inbox"] {
        let (status, body) = send_json(
            &app,
            "POST",
            &format!("/v1.0/me/mailFolders/{parent}/childFolders"),
            Some(json!({"displayName": "Refused child"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["code"], "ErrorItemNotFound");
    }
    assert_eq!(shared.fixture.read().unwrap().primary_state(), before);
    let (status, child) = send_json(
        &app,
        "POST",
        "/v1.0/me/mailFolders/INBOX/childFolders",
        Some(json!({"displayName": "Child of inbox"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(child["parentFolderId"], "mbx-inbox");
    assert_eq!(
        child["id"],
        format!("mock-mailbox-{}", shared.baseline.synthetic_mailbox_seq + 2)
    );
}

#[tokio::test]
async fn graph_get_single_message_projects_email() {
    // Message metadata is hydrated via $batch of GET
    // /me/messages/{id}; before this route existed it 404'd.
    let (status, v) = get_json("/v1.0/me/messages/email-001?$select=subject,from").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "email-001");
    assert_eq!(v["subject"], "Hello");
    assert_eq!(v["conversationId"], "email-001");
    assert_eq!(v["parentFolderId"], "mbx-inbox");
    assert_eq!(v["from"]["emailAddress"]["address"], "alice@example.com");

    let (status, v) = get_json("/v1.0/me/messages/no-such-message").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ErrorItemNotFound");
}

#[tokio::test]
async fn graph_message_value_returns_assembled_rfc822() {
    // Real body bytes are deferred to $value.
    let (status, bytes, _headers) = get_raw(router(), "/v1.0/me/messages/email-001/$value").await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(bytes).unwrap();
    assert!(body.contains("Subject: Hello"), "got: {body}");
    assert!(body.contains("alice@example.com"), "from missing: {body}");
    assert!(body.contains("First message body."));

    let (status, _, _) = get_raw(router(), "/v1.0/me/messages/no-such-message/$value").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_messages_collection_filters_by_conversation() {
    // No filter: all account messages, receivedAt descending.
    let (status, v) = get_json("/v1.0/me/messages").await;
    assert_eq!(status, StatusCode::OK);
    let vals = v["value"].as_array().unwrap();
    assert_eq!(vals.len(), 2);
    assert_eq!(vals[0]["id"], "email-002"); // 11:00, newer
    assert_eq!(vals[1]["id"], "email-001");

    // conversationId filter narrows to that thread (the
    // thread fetch).
    let (status, v) = get_json("/v1.0/me/messages?$filter=conversationId%20eq%20'email-002'").await;
    assert_eq!(status, StatusCode::OK);
    let vals = v["value"].as_array().unwrap();
    assert_eq!(vals.len(), 1);
    assert_eq!(vals[0]["id"], "email-002");
    assert_eq!(vals[0]["conversationId"], "email-002");

    // $top paginates with an @odata.nextLink.
    let (status, v) = get_json("/v1.0/me/messages?$top=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert!(v["@odata.nextLink"].is_string());
}

#[tokio::test]
async fn graph_patch_message_updates_flags() {
    let app = router();
    let body = json!({
        "isRead": true,
        "flag": { "flagStatus": "flagged" },
        "categories": ["Work"],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/v1.0/me/messages/email-001")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["isRead"], true);
    assert_eq!(v["flag"]["flagStatus"], "flagged");
    assert_eq!(v["categories"], json!(["Work"]));

    // Persisted: a follow-up GET on the same fixture reflects it.
    let (status, v) = get_json_with(app, "/v1.0/me/messages/email-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["isRead"], true);
    assert_eq!(v["categories"], json!(["Work"]));
}

#[tokio::test]
async fn graph_message_categories_cannot_set_system_keywords() {
    let app = router();
    let path = "/v1.0/me/messages/email-001";
    let (_, before) = get_json_with(app.clone(), path).await;
    for categories in [
        json!(["Work", "$draft"]),
        json!(["$seen"]),
        json!(["$custom"]),
        json!(["Work", null]),
        json!("Work"),
    ] {
        let patch = json!({"isRead": true, "categories": categories});
        let (status, v) = send_json(&app, "PATCH", path, Some(patch)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{categories}: {v}");
        assert_eq!(v["error"]["code"], "ErrorInvalidRequest");
    }
    let (_, batch) = post_batch(
        app.clone(),
        &json!({"requests": [{
            "id": "1", "method": "PATCH", "url": "/me/messages/email-001",
            "body": {"categories": ["$draft"]}
        }]}),
    )
    .await;
    let result = &batch["responses"][0];
    assert_eq!(result["status"], 400, "{batch}");
    assert_eq!(result["body"]["error"]["code"], "ErrorInvalidRequest");
    let (_, after) = get_json_with(app, path).await;
    assert_eq!(after, before);
}

#[tokio::test]
async fn graph_delete_message_removes_it() {
    let app = router();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/messages/email-001")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Gone afterwards.
    let (status, _) = get_json_with(app, "/v1.0/me/messages/email-001").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_move_message_changes_parent_folder() {
    let app = router();
    let body = json!({ "destinationId": "archive" });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/me/messages/email-001/move")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["parentFolderId"], "mbx-archive");

    // Persisted: the message now lives in the archive folder.
    let (status, v) = get_json_with(app, "/v1.0/me/messages/email-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["parentFolderId"], "mbx-archive");
}

#[tokio::test]
async fn graph_move_refuses_missing_and_foreign_folders_without_a_transition() {
    let fixture = fixture::load(std::path::Path::new("fixtures/shared-rights.toml")).unwrap();
    let shared = SharedHandles::for_test(fixture);
    let app = graph::router(graph::AppState::for_test(shared.clone()));
    for destination in ["missing", "mbx-bob-inbox"] {
        let (status, response) = send_json(
            &app,
            "POST",
            "/v1.0/users/account-alice/messages/email-alice-001/move",
            Some(json!({"destinationId": destination})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response["error"]["code"], "ErrorInvalidRequest");
        let (status, response) = send_json(
            &app,
            "POST",
            "/v1.0/$batch",
            Some(json!({
                "requests": [{
                    "id": "move", "method": "POST",
                    "url": "/users/account-alice/messages/email-alice-001/move",
                    "body": {"destinationId": destination}
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["responses"][0]["status"], 400, "{response}");
        assert_eq!(
            response["responses"][0]["body"]["error"]["code"],
            "ErrorInvalidRequest"
        );
    }
    let live = shared.fixture.read().unwrap();
    assert_eq!(live.primary_state(), shared.baseline.primary_state());
    assert_eq!(
        live.graph_email("account-alice", "email-alice-001")
            .unwrap()
            .mailbox_ids,
        ["mbx-alice-inbox"]
    );
}

#[tokio::test]
async fn graph_batch_hydrates_messages() {
    // Per-id GET /me/messages/{id} is batched to hydrate metadata.
    let body = json!({
        "requests": [
            { "id": "1", "method": "GET", "url": "/me/messages/email-001?$select=subject" },
            { "id": "2", "method": "GET", "url": "/me/messages/email-002" },
            { "id": "3", "method": "GET", "url": "/me/messages/no-such-message" },
        ]
    });
    let resp = router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/$batch")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = v["responses"].as_array().unwrap();
    assert_eq!(responses.len(), 3);
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();

    let r1 = by_id("1");
    assert_eq!(r1["status"], 200);
    assert_eq!(r1["body"]["id"], "email-001");
    assert_eq!(r1["body"]["subject"], "Hello");

    let r2 = by_id("2");
    assert_eq!(r2["status"], 200);
    assert_eq!(r2["body"]["id"], "email-002");

    // Unknown id fails per-item, not at the batch level.
    let r3 = by_id("3");
    assert_eq!(r3["status"], 404);
    assert_eq!(r3["body"]["error"]["code"], "ErrorItemNotFound");
}

#[tokio::test]
async fn graph_batch_routes_writes() {
    // Batch flag updates and the permanentDelete action.
    let app = router();
    let body = json!({
        "requests": [
            { "id": "1", "method": "PATCH", "url": "/me/messages/email-001", "body": { "isRead": true } },
            { "id": "2", "method": "POST", "url": "/me/messages/email-002/permanentDelete" },
        ]
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/$batch")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(by_id("1")["status"], 200);
    assert_eq!(by_id("1")["body"]["isRead"], true);
    assert_eq!(by_id("2")["status"], 204);

    // Persisted: email-001 is now read, email-002 is gone.
    let (status, v) = get_json_with(app.clone(), "/v1.0/me/messages/email-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["isRead"], true);
    let (status, _) = get_json_with(app, "/v1.0/me/messages/email-002").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_me_profile_returns_account_identity() {
    // GraphAccountFactory::open's FIRST request. Without this route it
    // hit the catchall 404 and no Graph account could open.
    let (status, v) = get_json("/v1.0/me?$select=displayName,mail,userPrincipalName").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "account-1");
    assert_eq!(v["mail"], "test@example.com");
    assert_eq!(v["userPrincipalName"], "test@example.com");
    assert_eq!(v["displayName"], "test@example.com");
}

#[tokio::test]
async fn graph_users_profile_resolves_named_and_404s_unknown() {
    // `me` alias resolves to the primary account.
    let (status, v) = get_json("/v1.0/users/me").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "account-1");

    // A named declared account resolves directly.
    let (status, v) = get_json("/v1.0/users/account-1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["mail"], "test@example.com");

    // An unknown user 404s with the Graph error envelope.
    let (status, v) = get_json("/v1.0/users/nobody").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_directory_search_matches_accounts() {
    // startswith 'test' matches account-1 (test@example.com).
    let (status, v) = get_json(
        "/v1.0/me/users?$filter=startswith(displayName,'test')%20or%20startswith(mail,'test')",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mails: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u["mail"].as_str())
        .collect();
    assert!(mails.contains(&"test@example.com"), "got {mails:?}");

    // A non-matching prefix yields an empty directory.
    let (status, v) =
        get_json("/v1.0/users?$filter=startswith(displayName,'zzz')%20or%20startswith(mail,'zzz')")
            .await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["value"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn graph_directory_advanced_search_matches_projected_fields() {
    let app = multi_account_graph_router();
    let path = "/v1.0/users?$search=%22displayName%3ASECOND%22%20OR%20%22givenName%3ASECOND%22%20OR%20%22surname%3ASECOND%22%20OR%20%22mail%3ASECOND%22%20OR%20%22userPrincipalName%3ASECOND%22";
    let (status, v) = get_json_with_consistency(app.clone(), path, Some("eventual")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert_eq!(v["value"][0]["id"], "account-secondary");

    let (status, v) = get_json_with_consistency(
        app.clone(),
        "/v1.0/users?$search=%22displayName%3Aexample%22&$filter=startswith(mail,'primary')",
        Some("eventual"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert_eq!(v["value"][0]["id"], "account-primary");

    for expression in [
        "mail%3Aexample",
        "userPrincipalName%3Aexample",
        "givenName%3Aprimary",
        "surname%3Asecondary",
        "displayName%3A%26",
    ] {
        let path = format!("/v1.0/users?$search=%22{expression}%22");
        let (status, v) = get_json_with_consistency(app.clone(), &path, Some("eventual")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["value"], json!([]), "{expression}");
    }
}

#[tokio::test]
async fn graph_directory_search_requires_eventual_and_rejects_bad_queries() {
    let path = "/v1.0/users?$search=%22mail:test%22";
    let (status, v) = get_json(path).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "Request_UnsupportedQuery");

    for suffix in [
        "$search=",
        "$search=%22mail:%22",
        "$search=%22mail:test",
        "$search=%22unknown:test%22",
        "$search=%22mail:test%22%20OR",
        "$search=%22mail:test%22&$search=%22mail:test%22",
        "$filter=contains(mail,'t')",
        "$filter=startswith(mail,'t')&$filter=startswith(mail,'t')",
    ] {
        let uri = format!("/v1.0/users?{suffix}");
        let (status, v) = get_json_with_consistency(router(), &uri, Some("eventual")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{suffix}");
        assert_eq!(v["error"]["code"], "BadRequest", "{suffix}");
    }
}

#[tokio::test]
async fn graph_directory_search_preserves_ampersand_and_header_on_next_page() {
    let app = router_with_lua_scenario(
        r#"
        fixture({ name = "directory" })
        account({ id = "one", name = "r&d.one@example.test", primary = true })
        account({ id = "decoy", name = "rd@example.test" })
        account({ id = "two", name = "r&d.two@example.test" })
        "#,
    );
    let path = "/v1.0/me/users?$search=%22mail:R%2526D%22&$top=1&$select=mail";
    let (status, v) = get_json_with_consistency(app.clone(), path, Some("eventual")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert_eq!(v["value"][0]["id"], "one");

    let next = v["@odata.nextLink"].as_str().unwrap();
    assert!(next.starts_with("http://127.0.0.1:9999/v1.0/me/users?"));
    assert!(next.contains("R%2526D"));
    assert!(next.contains("$select=mail"));
    let (status, v) = get_json_with(app.clone(), next).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "Request_UnsupportedQuery");
    let (status, v) = get_json_with_consistency(app, next, Some("eventual")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert_eq!(v["value"][0]["id"], "two");
    assert!(v.get("@odata.nextLink").is_none());
}

#[tokio::test]
async fn graph_directory_hook_stages_filter_fallback_and_permission_refusal() {
    let app = router_with_lua_scenario(
        r#"
        fixture({ name = "directory" })
        account({ id = "match", name = "o'hara@example.test", primary = true })
        account({ id = "decoy", name = "oscar@example.test" })
        on("graph", "list_users", function(req)
            if req.call_index == 4 then
                error("script diagnostic")
            end
            if req.search == '"mail:R&D"' and req.consistency_level == "eventual" then
                return { status = "Authorization_RequestDenied", message = "Consent required" }
            end
            if req.search then
                return { status = "Request_UnsupportedQuery", message = "Advanced search unavailable" }
            end
        end)
        "#,
    );
    let (status, v) = get_json_with_consistency(
        app.clone(),
        "/v1.0/users?$search=%22mail:o%27hara%22",
        Some("eventual"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "Request_UnsupportedQuery");

    let (status, v) = get_json_with(
        app.clone(),
        "/v1.0/users?$filter=startswith(displayName,'O%27%27Hara')%20or%20startswith(mail,'O%27%27Hara')",
    ).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert_eq!(v["value"][0]["id"], "match");

    let (status, v) = get_json_with_consistency(
        app.clone(),
        "/v1.0/users?$search=%22mail:R%2526D%22",
        Some("eventual"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "Authorization_RequestDenied");
    assert_eq!(v["error"]["message"], "Consent required");
    let (status, v) = get_json_with(app.clone(), "/v1.0/users").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["error"]["code"], "ErrorInternalServerError");
    assert_eq!(get_json_with(app, "/v1.0/me").await.0, StatusCode::OK);
}

#[tokio::test]
async fn graph_list_message_attachments_returns_metadata_with_bytes() {
    let (status, v) =
        get_json_with(attach_router(), "/v1.0/me/messages/email-001/attachments").await;
    assert_eq!(status, StatusCode::OK);
    let arr = v["value"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    let a = &arr[0];
    assert_eq!(a["id"], "blob-att-001");
    assert_eq!(a["name"], "sample.txt");
    assert_eq!(a["contentType"], "text/plain");
    assert_eq!(a["@odata.type"], "#microsoft.graph.fileAttachment");
    assert!(
        a["contentBytes"].as_str().unwrap().ends_with("=")
            || !a["contentBytes"].as_str().unwrap().is_empty()
    );
}

#[tokio::test]
async fn graph_get_message_attachment_value_streams_bytes() {
    let (status, body, headers) = get_raw(
        attach_router(),
        "/v1.0/me/messages/email-001/attachments/blob-att-001/$value",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain");
    assert!(body.starts_with(b"attachment payload"));
}

#[tokio::test]
async fn graph_messages_with_expand_attachments_embeds_them() {
    let (status, v) = get_json_with(
        attach_router(),
        "/v1.0/me/mailFolders/mbx-inbox/messages?$expand=attachments",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let msg = &v["value"][0];
    let atts = msg["attachments"].as_array().unwrap();
    assert_eq!(atts.len(), 1);
    assert_eq!(atts[0]["id"], "blob-att-001");
}

#[tokio::test]
async fn graph_messages_without_expand_omits_attachment_data() {
    let (status, v) =
        get_json_with(attach_router(), "/v1.0/me/mailFolders/mbx-inbox/messages").await;
    assert_eq!(status, StatusCode::OK);
    let msg = &v["value"][0];
    assert_eq!(msg["hasAttachments"], true);
    assert_eq!(msg["attachments"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn list_top_level_folders() {
    let (status, v) = get_json("/v1.0/me/mailFolders").await;
    assert_eq!(status, StatusCode::OK);
    let value = v["value"].as_array().unwrap();
    // The fixture declares two top-level folders (Inbox, Archive).
    assert_eq!(value.len(), 2);
    let inbox = &value[0];
    assert_eq!(inbox["id"], "mbx-inbox");
    assert_eq!(inbox["displayName"], "Inbox");
    assert_eq!(inbox["wellKnownName"], "inbox");
    assert_eq!(inbox["totalItemCount"], 2);
    assert_eq!(inbox["unreadItemCount"], 2);
    let archive = &value[1];
    assert_eq!(archive["wellKnownName"], "archive");
    assert!(v.get("@odata.context").is_some());
}

#[tokio::test]
async fn folder_resolves_by_well_known_alias() {
    let (status, v) = get_json("/v1.0/me/mailFolders/inbox").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "mbx-inbox");
    assert_eq!(v["wellKnownName"], "inbox");
}

#[tokio::test]
async fn folder_resolves_by_opaque_id() {
    let (status, v) = get_json("/v1.0/me/mailFolders/mbx-archive").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "mbx-archive");
}

#[tokio::test]
async fn folder_unknown_returns_404_with_graph_error_envelope() {
    let (status, v) = get_json("/v1.0/me/mailFolders/ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ErrorItemNotFound");
}

#[tokio::test]
async fn list_messages_in_inbox() {
    let (status, v) = get_json("/v1.0/me/mailFolders/inbox/messages").await;
    assert_eq!(status, StatusCode::OK);
    let value = v["value"].as_array().unwrap();
    assert_eq!(value.len(), 2);
    // Determinism: receivedDateTime desc, id-lex tiebreak. email-002
    // is newer (11:00) than email-001 (10:00).
    assert_eq!(value[0]["id"], "email-002");
    assert_eq!(value[1]["id"], "email-001");

    let m = &value[0];
    assert_eq!(m["conversationId"], "email-002");
    assert_eq!(m["parentFolderId"], "mbx-inbox");
    assert_eq!(m["isRead"], false);
    assert_eq!(m["flag"]["flagStatus"], "notFlagged");
    assert_eq!(m["body"]["contentType"], "text");
    assert_eq!(m["body"]["content"], "Reply body.");
    // ISO 8601 with `Z` suffix.
    assert!(m["receivedDateTime"].as_str().unwrap().ends_with("Z"));
    // Recipients shape.
    let from = &m["from"];
    assert_eq!(from["emailAddress"]["address"], "carol@example.com");
    let to = m["toRecipients"].as_array().unwrap();
    assert_eq!(to[0]["emailAddress"]["address"], "bob@example.com");
    // Headers projection.
    let headers = m["internetMessageHeaders"].as_array().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h["name"] == "Message-ID" && h["value"] == "<email-002@example.com>")
    );
    assert!(
        headers
            .iter()
            .any(|h| h["name"] == "In-Reply-To" && h["value"] == "<email-001@example.com>")
    );
}

/// `internetMessageHeaders` is the assembled header block: a raw-bytes
/// email serves the headers it carries (the ones the canonical fields
/// have no slot for), folds undone, while `internetMessageId` stays the
/// canonical convenience field.
#[tokio::test]
async fn internet_message_headers_read_the_raw_header_block() {
    let raw = "From: alice@example.com\r\n\
               Message-ID: <raw@example.com>\r\n\
               Authentication-Results: mx.example.com;\r\n dkim=pass\r\n\
               List-Unsubscribe: <mailto:u@example.com>\r\n\
               List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
               Disposition-Notification-To: alice@example.com\r\n\
               \r\n\
               body\r\n";
    let scenario = format!(
        r#"
        fixture({{ name = "raw-headers" }})
        account({{ id = "account-1", name = "alice@example.com" }})
        mailbox({{ id = "mb-inbox", name = "Inbox", role = "inbox" }})
        email({{
            id = "e1",
            mailbox_ids = {{"mb-inbox"}},
            received_at = "2026-01-15T10:00:00Z",
            message_id = {{"<canonical@example.com>"}},
            body_text = "ignored",
            body_raw_bytes = {raw:?},
        }})
        "#
    );
    let (status, v) =
        get_json_with(router_with_lua_scenario(&scenario), "/v1.0/me/messages/e1").await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["internetMessageHeaders"],
        json!([
            {"name": "From", "value": "alice@example.com"},
            {"name": "Message-ID", "value": "<raw@example.com>"},
            {"name": "Authentication-Results", "value": "mx.example.com; dkim=pass"},
            {"name": "List-Unsubscribe", "value": "<mailto:u@example.com>"},
            {"name": "List-Unsubscribe-Post", "value": "List-Unsubscribe=One-Click"},
            {"name": "Disposition-Notification-To", "value": "alice@example.com"},
        ])
    );
    assert_eq!(v["internetMessageId"], "<canonical@example.com>");
}

#[tokio::test]
async fn list_messages_with_filter_after_drops_older_messages() {
    // Only email-002 received at 2026-01-15T11:00; email-001 at 10:00.
    let (status, v) = get_json(
        "/v1.0/me/mailFolders/inbox/messages?$filter=receivedDateTime%20ge%202026-01-15T10:30:00Z",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["email-002"]);

    // Offsetless is UTC; a malformed value is a 400, not a dropped filter.
    let (status, v) = get_json(
        "/v1.0/me/mailFolders/inbox/messages?$filter=receivedDateTime%20ge%202026-01-15T10:30:00",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    let (status, _) = get_json(
        "/v1.0/me/mailFolders/inbox/messages?$filter=receivedDateTime%20ge%202026-01-15T10:30Z",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_messages_pagination_emits_next_link_with_skiptoken() {
    let (_status, v) = get_json("/v1.0/me/mailFolders/inbox/messages?$top=1").await;
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["email-002"]);
    let next = v["@odata.nextLink"].as_str().unwrap();
    assert!(next.starts_with("http://127.0.0.1:9999/"));
    assert!(next.contains("$skiptoken="));
    assert!(next.contains("$top=1"));

    // Following the nextLink yields the second page; no further nextLink.
    let next_path = next.trim_start_matches("http://127.0.0.1:9999");
    let (_status, v2) = get_json(next_path).await;
    let ids: Vec<&str> = v2["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["email-001"]);
    assert!(v2.get("@odata.nextLink").is_none());
}

#[tokio::test]
async fn delta_initial_emits_messages_then_delta_link() {
    let (_status, v) = get_json("/v1.0/me/mailFolders/inbox/messages/delta").await;
    assert_eq!(v["value"].as_array().unwrap().len(), 2);
    let delta = v["@odata.deltaLink"].as_str().unwrap();
    assert!(delta.contains("$deltatoken="));
    assert!(v.get("@odata.nextLink").is_none());

    // Following the deltaLink (subsequent cycle) returns empty +
    // same-shape deltaLink.
    let path = delta.trim_start_matches("http://127.0.0.1:9999");
    let (_status, v2) = get_json(path).await;
    assert!(v2["value"].as_array().unwrap().is_empty());
    assert!(
        v2["@odata.deltaLink"]
            .as_str()
            .unwrap()
            .contains("$deltatoken=")
    );
}

#[tokio::test]
async fn folder_delta_reports_move_and_delete_at_the_membership_boundaries() {
    let app = router_with_deleted_items();
    let mut links = Vec::new();
    for folder in ["mbx-work", "inbox", "archive", "mbx-tag"] {
        let (status, page) = get_json_with(
            app.clone(),
            &format!("/v1.0/me/mailFolders/{folder}/messages/delta?$deltatoken=latest"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        links.push(page["@odata.deltaLink"].as_str().unwrap().to_string());
    }

    let message = "/v1.0/me/messages/email-shared";
    let (status, _) = send_json(
        &app,
        "POST",
        &format!("{message}/move"),
        Some(json!({"destinationId": "archive"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    for (idx, link) in links.iter_mut().enumerate() {
        let (status, page) = get_json_with(
            app.clone(),
            link.trim_start_matches("http://127.0.0.1:9999"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        match idx {
            0 | 1 => assert_eq!(
                page["value"],
                json!([{"id": "email-shared", "@removed": {"reason": "deleted"}}])
            ),
            2 => {
                assert_eq!(page["value"].as_array().unwrap().len(), 1);
                assert_eq!(page["value"][0]["id"], "email-shared");
                assert_eq!(page["value"][0]["parentFolderId"], "mbx-archive");
                assert!(page["value"][0].get("@removed").is_none());
            }
            _ => assert_eq!(page["value"], json!([])),
        }
        *link = page["@odata.deltaLink"].as_str().unwrap().to_string();
    }

    let (status, _) = send_json(&app, "DELETE", message, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for (idx, link) in links.iter().enumerate() {
        let (status, page) = get_json_with(
            app.clone(),
            link.trim_start_matches("http://127.0.0.1:9999"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let expected = if idx == 2 {
            json!([{"id": "email-shared", "@removed": {"reason": "deleted"}}])
        } else {
            json!([])
        };
        assert_eq!(page["value"], expected);
    }
}

#[tokio::test]
async fn delta_with_deltatoken_latest_emits_empty_dump() {
    // The "$deltatoken=latest" shortcut: client uses this when
    // discovering a brand-new folder mid-cycle and just wants a
    // forward-only cursor, not a full message dump.
    let (_status, v) =
        get_json("/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=latest").await;
    assert!(v["value"].as_array().unwrap().is_empty());
    assert!(v["@odata.deltaLink"].is_string());
}

#[tokio::test]
async fn delta_paginates_when_top_smaller_than_total() {
    // $top=1: first page has email-002 + nextLink (no deltaLink yet).
    let (_status, v) = get_json("/v1.0/me/mailFolders/inbox/messages/delta?$top=1").await;
    assert_eq!(v["value"].as_array().unwrap().len(), 1);
    assert!(v.get("@odata.nextLink").is_some());
    assert!(v.get("@odata.deltaLink").is_none());

    // Second page has email-001 + deltaLink (no nextLink).
    let next = v["@odata.nextLink"].as_str().unwrap();
    let path = next.trim_start_matches("http://127.0.0.1:9999");
    let (_status, v2) = get_json(path).await;
    assert_eq!(v2["value"].as_array().unwrap().len(), 1);
    assert!(v2.get("@odata.nextLink").is_none());
    assert!(v2.get("@odata.deltaLink").is_some());
}

#[tokio::test]
async fn malformed_skiptoken_returns_400_not_silent_restart() {
    // Regression: a $skiptoken we can't decode used to silently
    // fall back to offset 0, which would loop a client forever on
    // a stale or corrupted token. Now it surfaces as 400.
    let (status, v) = get_json("/v1.0/me/mailFolders/inbox/messages?$skiptoken=garbage").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "InvalidQueryParameter");
}

#[tokio::test]
async fn unimplemented_paths_return_graph_shaped_404() {
    let path = "/v1.0/me/calendar/calendarView";
    let (status, v) = get_json(path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotImplemented");
    assert!(v["error"]["message"].as_str().unwrap().contains(path));
}

#[tokio::test]
async fn child_folders_for_top_level_folder() {
    // No fixture mailbox has a child of inbox, so this is empty.
    let (status, v) = get_json("/v1.0/me/mailFolders/inbox/childFolders").await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["value"].as_array().unwrap().is_empty());
}

// ── Reactive-callback tests ────────────────────────────────────────

fn router_with_lua_scenario(scenario: &str) -> saehrimnir::web::Router {
    let (fixture, dispatcher) = lua::load_source_with_dispatcher(scenario, "@cb").unwrap();
    graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fixture))
            .with_dispatcher(Arc::new(dispatcher)),
    )
}

async fn get_json_via(router: saehrimnir::web::Router, uri: &str) -> (StatusCode, Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::HOST, "127.0.0.1:9999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn list_messages_callback_overrides_with_400() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox" })
        on("graph", "list_messages", function(req)
            return { status = "ServerError", message = "synthetic " .. req.folder }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let (status, v) = get_json_via(router, "/v1.0/me/mailFolders/inbox/messages").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "ServerError");
    assert_eq!(v["error"]["message"], "synthetic inbox");
}

#[tokio::test]
async fn delta_messages_callback_call_index_increments() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mbx-inbox", name = "Inbox", role = "inbox" })
        on("graph", "delta_messages", function(req)
            if req.call_index == 2 then
                return { status = "Throttled", message = "second call denied" }
            end
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    // First call passes through (default delta dump).
    let (s1, v1) = get_json_via(router.clone(), "/v1.0/me/mailFolders/inbox/messages/delta").await;
    assert_eq!(s1, StatusCode::OK);
    assert!(v1.get("@odata.deltaLink").is_some());
    // Second call gets the override.
    let (s2, v2) = get_json_via(router, "/v1.0/me/mailFolders/inbox/messages/delta").await;
    assert_eq!(s2, StatusCode::BAD_REQUEST);
    assert_eq!(v2["error"]["code"], "Throttled");
}

#[tokio::test]
async fn graph_batch_hydration_shares_the_direct_read_hook() {
    let app = router_with_lua_scenario(
        r#"
        fixture({ name = "hydration-hooks" })
        account({ id = "a", name = "a@example.com" })
        mailbox({ id = "inbox", name = "Inbox", role = "inbox" })
        email({
            id = "e/1", mailbox_ids = {"inbox"},
            received_at = "2026-01-15T10:00:00Z", body_text = "hello",
        })
        on("graph", "get_message", function(req)
            if req.call_index == 2 then
                return { status = "BlockedRead", message = req.message_id }
            end
            if req.call_index == 3 then
                return false
            end
            return nil
        end)
        "#,
    );
    let (status, _) = get_json_with(app.clone(), "/v1.0/me/messages/e%2F1").await;
    assert_eq!(status, StatusCode::OK);

    let invalid_expand = enc("singleValueExtendedProperties($filter=id ne 'String 0x1042')");
    let (status, batch) = post_batch(
        app,
        &json!({ "requests": [
            { "id": "unknown", "method": "GET", "url": "/users/missing/messages/e%2F1" },
            { "id": "refusal", "method": "GET",
              "url": format!("/users/a%40example.com/messages/e%2F1?$expand={invalid_expand}") },
            { "id": "invalid-hook", "method": "GET", "url": "/me/messages/e%2F1" },
            { "id": "retry", "method": "GET", "url": "/me/messages/e%2F1" },
        ] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let responses = batch["responses"].as_array().unwrap();
    assert_eq!(responses[0]["status"], 404);
    assert_eq!(responses[1]["status"], 400);
    assert_eq!(
        responses[1]["body"]["error"],
        json!({ "code": "BlockedRead", "message": "e/1" })
    );
    assert_eq!(responses[2]["status"], 500);
    assert_eq!(
        responses[2]["body"]["error"]["code"],
        "ErrorInternalServerError"
    );
    assert_eq!(responses[3]["status"], 200);
    assert_eq!(responses[3]["body"]["id"], "e/1");
}

#[tokio::test]
async fn graph_batch_write_hooks_refuse_individual_items() {
    let app = router_with_lua_scenario(
        r#"
        fixture({ name = "batch-hooks" })
        account({ id = "a", name = "a@example.com" })
        mailbox({ id = "inbox", name = "Inbox", role = "inbox" })
        mailbox({ id = "archive", name = "Archive", role = "archive" })
        email({
            id = "e/1", mailbox_ids = {"inbox"},
            received_at = "2026-01-15T10:00:00Z", body_text = "hello",
        })
        on("graph", "patch_message", function(req)
            if req.call_index == 1 then
                return { status = "BlockedPatch", message = req.message_id }
            end
        end)
        on("graph", "move_message", function(req)
            if req.call_index == 1 then
                return { status = "BlockedMove", message = req.message_id }
            end
            return "NO"
        end)
        on("graph", "delete_message", function(req)
            return { status = "BlockedDelete", message = req.message_id .. ":" .. req.call_index }
        end)
        "#,
    );
    let (status, batch) = post_batch(
        app,
        &json!({
            "requests": [
                { "id": "unknown", "method": "PATCH", "url": "/users/missing/messages/e%2F1" },
                { "id": "patch", "method": "PATCH", "url": "/users/a%40example.com/messages/e%2F1", "body": { "isRead": true } },
                { "id": "move-without-body", "method": "POST", "url": "/me/messages/e%2F1/move" },
                { "id": "move", "method": "POST", "url": "/me/messages/e%2F1/move", "body": { "destinationId": "archive" } },
                { "id": "permanent-delete", "method": "POST", "url": "/me/messages/e%2F1/permanentDelete" },
                { "id": "delete", "method": "DELETE", "url": "/me/messages/e%2F1" },
                { "id": "read", "method": "GET", "url": "/me/messages/e%2F1" },
                { "id": "retry", "method": "PATCH", "url": "/me/messages/e%2F1", "body": { "isRead": true } },
                { "id": "read-retry", "method": "GET", "url": "/me/messages/e%2F1" },
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let responses = batch["responses"].as_array().unwrap();
    let item = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();
    for (id, status, code, message) in [
        ("patch", 400, "BlockedPatch", "e/1"),
        ("move-without-body", 400, "BlockedMove", "e/1"),
        (
            "move",
            500,
            "ErrorInternalServerError",
            "Lua callback dispatch failed",
        ),
        ("permanent-delete", 400, "BlockedDelete", "e/1:1"),
        ("delete", 400, "BlockedDelete", "e/1:2"),
    ] {
        assert_eq!(item(id)["status"], status);
        assert_eq!(
            item(id)["body"]["error"],
            json!({ "code": code, "message": message })
        );
    }
    assert_eq!(item("unknown")["status"], 404);
    assert_eq!(item("read")["status"], 200);
    assert_eq!(item("read")["body"]["isRead"], false);
    assert_eq!(item("read")["body"]["parentFolderId"], "inbox");
    assert_eq!(item("retry")["status"], 200);
    assert_eq!(item("read-retry")["body"]["isRead"], true);
}

/// HTTP middleware records `(protocol="graph", command="GET <path>",
/// detail.query)` per request. Verifies path is captured without
/// the query string and that the query lands in `detail`.
#[tokio::test]
async fn graph_middleware_records_request_log_entries() {
    use saehrimnir::request_log::RequestLog;

    let request_log = RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix))
            .with_request_log(request_log.clone()),
    );

    let _ = get_json_with(app.clone(), "/v1.0/me/mailFolders").await;
    let _ = get_json_with(app, "/v1.0/me/mailFolders/inbox/messages?$top=10").await;

    let snap = request_log.snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].protocol, "graph");
    assert_eq!(snap[0].command, "GET /v1.0/me/mailFolders");
    assert!(snap[0].detail["query"].is_null());
    assert_eq!(snap[1].command, "GET /v1.0/me/mailFolders/inbox/messages");
    assert_eq!(snap[1].detail["query"], "$top=10");
}

// ── Calendar surface (Microsoft Graph) ──────────────────────────────

fn calendar_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Router over the RSVP fixture (`calendar-rsvp-small.toml`), whose
/// account address (`self@example.test`) is itself an attendee of
/// `ev-rsvp`. Optionally wires a shared request log.
fn rsvp_router_with_log(
    log: Option<saehrimnir::request_log::RequestLog>,
) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-rsvp-small.toml")).unwrap();
    let state = graph::AppState::for_test(SharedHandles::for_test(fix));
    let state = match log {
        Some(l) => state.with_request_log(l),
        None => state,
    };
    graph::router(state)
}

async fn json_request(
    router: saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req_builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:9999");
    let body = match body {
        Some(v) => {
            req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = router
        .oneshot(req_builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

#[tokio::test]
async fn graph_list_calendars_projects_fixture_in_declaration_order() {
    let (status, v) = get_json_with(calendar_router(), "/v1.0/me/calendars").await;
    assert_eq!(status, StatusCode::OK);
    let arr = v["value"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "cal-work");
    assert_eq!(arr[0]["isDefaultCalendar"], true);
    assert_eq!(arr[0]["name"], "Work");
    assert_eq!(arr[0]["color"], "lightBlue");
    assert_eq!(arr[1]["id"], "cal-personal");
    assert_eq!(arr[1]["isDefaultCalendar"], false);
}

#[tokio::test]
async fn graph_get_calendar_selects_the_marked_default() {
    let (status, v) = get_json_with(calendar_router(), "/v1.0/me/calendar").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "cal-work");
}

#[tokio::test]
async fn graph_get_calendar_404s_unknown_id() {
    let (status, v) = get_json_with(calendar_router(), "/v1.0/me/calendars/ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_list_events_filters_by_calendar() {
    let (status, v) = get_json_with(calendar_router(), "/v1.0/me/calendars/cal-work/events").await;
    assert_eq!(status, StatusCode::OK);
    let arr = v["value"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "ev-001");
    assert_eq!(arr[0]["subject"], "Standup");
    assert_eq!(arr[0]["start"]["dateTime"], "2026-01-15T09:00:00Z");
    assert_eq!(arr[0]["start"]["timeZone"], "UTC");
    assert_eq!(
        arr[0]["organizer"]["emailAddress"]["address"],
        "alice@example.com"
    );
    let attendees = arr[0]["attendees"].as_array().unwrap();
    assert_eq!(attendees.len(), 2);
    assert_eq!(attendees[1]["emailAddress"]["address"], "carol@example.com");
}

#[tokio::test]
async fn graph_event_pages_keep_origin_path_and_query() {
    let app = calendar_router();
    let (status, created) = send_json(
        &app,
        "POST",
        "/v1.0/me/calendar/events",
        Some(json!({
            "start": {"dateTime": "2026-03-01T09:00:00Z"},
            "end": {"dateTime": "2026-03-01T10:00:00Z"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    for prefix in ["me", "users/test%40example.com"] {
        for collection in ["events", "calendarView"] {
            let path = format!("/v1.0/{prefix}/calendars/cal%2Dwork/{collection}");
            let mut query = "%24top=1&$select=id%2Csubject".to_string();
            if collection == "calendarView" {
                query.push_str(&format!("&{CAL_WINDOW}"));
            }
            let mut uri = format!("{path}?%24skip=0&{query}");
            for (index, id) in ["ev-001", "ev-002", created["id"].as_str().unwrap()]
                .iter()
                .enumerate()
            {
                let (status, page) = get_json_with(app.clone(), &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}: {page}");
                assert_eq!(page["value"].as_array().unwrap().len(), 1);
                assert_eq!(page["value"][0]["id"], *id);
                if index < 2 {
                    uri = link_path(&page, "@odata.nextLink");
                    assert_eq!(uri, format!("{path}?{query}&$skiptoken=s.{}", index + 1));
                } else {
                    assert!(page.get("@odata.nextLink").is_none());
                }
            }
        }
    }
}

#[tokio::test]
async fn graph_list_events_for_empty_calendar_returns_empty_array() {
    let (status, v) =
        get_json_with(calendar_router(), "/v1.0/me/calendars/cal-personal/events").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 0);
    assert!(v.get("@odata.nextLink").is_none());
}

/// The bounded window an event inventory names.
const CAL_WINDOW: &str = "startDateTime=2026-01-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z";

/// The path and query of an `@odata.deltaLink` / `@odata.nextLink`.
fn link_path(v: &Value, key: &str) -> String {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} missing: {v}"))
        .strip_prefix("http://127.0.0.1:9999")
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn graph_calendar_view_delta_returns_full_then_empty() {
    let app = calendar_router();
    let (status, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/calendars/cal-work/calendarView/delta?{CAL_WINDOW}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 2);
    let link = link_path(&v, "@odata.deltaLink");
    assert!(link.contains("$deltatoken=s."), "{link}");

    // Nothing changed: an empty round and the same delta link.
    let (_, v2) = get_json_with(app.clone(), &link).await;
    assert_eq!(v2["value"].as_array().unwrap().len(), 0);
    assert_eq!(link_path(&v2, "@odata.deltaLink"), link);

    // The initial request needs both bounds; an unknown token is 410.
    let (status, _) = get_json_with(
        app.clone(),
        "/v1.0/me/calendars/cal-work/calendarView/delta",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for token in ["d.fixture-state", "s.nope", "latest"] {
        let (status, v) = get_json_with(
            app.clone(),
            &format!("/v1.0/me/calendars/cal-work/calendarView/delta?$deltatoken={token}"),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{token}");
        assert_eq!(v["error"]["code"], "syncStateNotFound");
    }
    // A token is bound to its window and calendar.
    let (status, _) = get_json_with(
        app.clone(),
        &format!("{link}&startDateTime=2026-02-01T00:00:00Z&endDateTime=2027-01-01T00:00:00Z"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Another server (an independently loaded fixture) holds no state.
    let (status, _) = get_json_with(calendar_router(), &link).await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn graph_get_event_projects_fixture() {
    let (status, v) = get_json_with(calendar_router(), "/v1.0/me/events/ev-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "ev-001");
    assert_eq!(v["subject"], "Standup");
}

#[tokio::test]
async fn graph_calendar_view_filters_by_range() {
    // A whole-year window: both cal-work events (the non-delta read)
    let (status, v) = get_json_with(
        calendar_router(),
        &format!("/v1.0/me/calendars/cal-work/calendarView?{CAL_WINDOW}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 2);

    // Real Graph requires both bounds: one or none is a 400.
    for q in [
        "",
        "?startDateTime=2026-01-01T00:00:00Z",
        "?endDateTime=2026-01-01T00:00:00Z",
    ] {
        let (status, _) = get_json_with(
            calendar_router(),
            &format!("/v1.0/me/calendars/cal-work/calendarView{q}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{q:?}");
    }

    // A January window keeps only ev-001 (Jan 15); ev-002 is Feb 1.
    let (status, v) = get_json_with(
        calendar_router(),
        "/v1.0/me/calendars/cal-work/calendarView?startDateTime=2026-01-01T00:00:00Z&endDateTime=2026-01-31T00:00:00Z",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let arr = v["value"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "ev-001");

    // Unknown calendar 404s.
    let (status, _) = get_json_with(
        calendar_router(),
        &format!("/v1.0/me/calendars/ghost/calendarView?{CAL_WINDOW}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_event_rsvp() {
    let app = calendar_router();
    // accept -> 202 Accepted. On this fixture the account address is
    // not among ev-001's attendees, so the RSVP is a no-op durably;
    // the status-code contract still holds.
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1.0/me/events/ev-001/accept",
        Some(json!({ "sendResponse": false })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // unknown action -> 400, unknown event -> 404.
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1.0/me/events/ev-001/frobnicate",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1.0/me/events/ghost/accept",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Look up an attendee's `status.response` in a serialized Graph event
/// by address.
fn graph_attendee_response(event: &Value, email: &str) -> Option<String> {
    event["attendees"].as_array()?.iter().find_map(|a| {
        (a["emailAddress"]["address"] == email)
            .then(|| a["status"]["response"].as_str().map(str::to_string))
            .flatten()
    })
}

/// The calendar-scoped event routes a Graph client actually
/// addresses (`/calendars/{cal}/events/{id}` for GET / PATCH / DELETE)
/// exist alongside the mailbox-scoped ones. The calendar-scoped GET
/// serves the same event body as the mailbox-scoped GET.
#[tokio::test]
async fn graph_calendar_scoped_event_routes_get_patch_delete() {
    let app = calendar_router();

    // GET is calendar-scoped and returns the same event the
    // mailbox-scoped GET does.
    let (status, v) = get_json_with(app.clone(), "/v1.0/me/calendars/cal-work/events/ev-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "ev-001");
    assert_eq!(v["subject"], "Standup");

    let stale = format!("W/\"{}\"", v["changeKey"].as_str().unwrap());
    let path = "/v1.0/me/calendars/cal-work/events/ev-001";
    let (status, v) = send_json_with_headers(
        &app,
        "PATCH",
        path,
        Some(json!({ "subject": "Standup (cal-scoped)" })),
        &[("If-Match", &stale)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["subject"], "Standup (cal-scoped)");
    let current = v["@odata.etag"].as_str().unwrap();
    assert_ne!(current, stale);
    assert_eq!(
        get_json_with(app.clone(), "/v1.0/me/events/ev-001").await.1["@odata.etag"],
        current,
    );

    let user_path = "/v1.0/users/account-1/calendars/cal-work/events/ev-001";
    for (method, body) in [
        ("PATCH", Some(json!({ "subject": "Stale" }))),
        ("DELETE", None),
    ] {
        let (status, v) =
            send_json_with_headers(&app, method, user_path, body, &[("If-Match", &stale)]).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(v["error"]["code"], "ErrorPreconditionFailed");
    }
    let (status, _) =
        send_json_with_headers(&app, "DELETE", user_path, None, &[("If-Match", current)]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(get_json_with(app, path).await.0, StatusCode::NOT_FOUND);
}

/// Graph RSVP durably records the authenticated user's participation
/// status against its own attendee record, and the read projection
/// serves it back under `attendees[].status.response`. The action
/// touches only the self attendee - the other attendee's authored
/// status is untouched.
#[tokio::test]
async fn graph_rsvp_records_participation_status() {
    let log = saehrimnir::request_log::RequestLog::default();
    let app = rsvp_router_with_log(Some(log.clone()));

    // Baseline: self is needs-action (notResponded), other is declined.
    let (status, v) = get_json_with(app.clone(), "/v1.0/me/calendars/cal-1/events/ev-rsvp").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        graph_attendee_response(&v, "self@example.test").as_deref(),
        Some("notResponded")
    );
    assert_eq!(v["responseStatus"]["response"], "notResponded");
    assert_eq!(
        graph_attendee_response(&v, "other@example.test").as_deref(),
        Some("declined")
    );

    // Mailbox-scoped accept flips self to accepted, leaves other.
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1.0/me/events/ev%2Drsvp/accept",
        Some(json!({ "comment": null, "sendResponse": false })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, v) = get_json_with(app.clone(), "/v1.0/me/calendars/cal-1/events/ev-rsvp").await;
    assert_eq!(
        graph_attendee_response(&v, "self@example.test").as_deref(),
        Some("accepted")
    );
    assert_eq!(v["responseStatus"]["response"], "accepted");
    assert_eq!(
        graph_attendee_response(&v, "other@example.test").as_deref(),
        Some("declined")
    );

    // Calendar-scoped tentativelyAccept moves self again.
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1.0/me/calendars/cal-1/events/ev%2Drsvp/tentativelyAccept",
        Some(json!({ "comment": null, "sendResponse": false })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, v) = get_json_with(app, "/v1.0/me/calendars/cal-1/events/ev-rsvp").await;
    assert_eq!(
        graph_attendee_response(&v, "self@example.test").as_deref(),
        Some("tentativelyAccepted")
    );
    assert_eq!(v["responseStatus"]["response"], "tentativelyAccepted");

    // The RSVP is recorded in the request log with the resolved status.
    let snap = log.snapshot();
    assert!(
        snap.iter()
            .any(|e| e.command == "POST /v1.0/me/events/ev%2Drsvp/accept"
                && e.detail["response"] == "accepted"),
        "rsvp accept row missing: {:?}",
        snap.iter().map(|e| &e.command).collect::<Vec<_>>()
    );
    assert!(snap.iter().any(|e| {
        e.command == "POST /v1.0/me/calendars/cal-1/events/ev%2Drsvp/tentativelyAccept"
            && e.detail["event"] == "ev-rsvp"
            && e.detail["response"] == "tentativelyAccepted"
    }));
}

#[tokio::test]
async fn graph_create_event_echoes_body_and_logs_request() {
    let log = saehrimnir::request_log::RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log.clone()),
    );

    let body = serde_json::json!({
        "subject": "New meeting",
        "start": { "dateTime": "2026-03-01T10:00:00Z", "timeZone": "UTC" },
        "end":   { "dateTime": "2026-03-01T11:00:00Z", "timeZone": "UTC" },
    });
    let (status, v) = json_request(
        app,
        "POST",
        "/v1.0/users/test%40example.com/calendars/cal%2Dwork/events",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // POST now mutates the fixture: response is the freshly created
    // event projected via `serialize_event`. Server id is
    // `mock-event-N` where N counts existing events at create time
    // (the small calendar fixture has two events, so the new event
    // is mock-event-3).
    assert_eq!(v["id"], "mock-event-3");
    assert_eq!(v["calendarId"], "cal-work");
    assert_eq!(v["subject"], "New meeting");
    assert_eq!(v["start"]["dateTime"], "2026-03-01T10:00:00Z");

    // The detail-bearing entry is the handler-emitted one (the
    // middleware also records a path-level entry without the body).
    let snap = log.snapshot();
    let mutation = snap
        .iter()
        .find(|e| {
            e.command == "POST /v1.0/users/test%40example.com/calendars/cal%2Dwork/events"
                && !e.detail["body"].is_null()
        })
        .expect("mutation entry recorded");
    assert_eq!(mutation.detail["body"]["subject"], "New meeting");
}

#[tokio::test]
async fn graph_patch_event_echoes_body_and_logs_request() {
    let log = saehrimnir::request_log::RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log.clone()),
    );
    let body = serde_json::json!({ "subject": "Renamed" });
    let (status, v) = json_request(
        app,
        "PATCH",
        "/v1.0/me/calendars/cal-work/events/ev%2D001",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // PATCH now mutates the fixture: response is the post-patch
    // event projected via `serialize_event`.
    assert_eq!(v["id"], "ev-001");
    assert_eq!(v["calendarId"], "cal-work");
    assert_eq!(v["subject"], "Renamed");

    let snap = log.snapshot();
    let entry = snap
        .iter()
        .find(|e| {
            e.command == "PATCH /v1.0/me/calendars/cal-work/events/ev%2D001"
                && !e.detail["body"].is_null()
        })
        .expect("patch entry recorded");
    assert_eq!(entry.detail["body"]["subject"], "Renamed");
}

#[tokio::test]
async fn graph_delete_event_returns_204_and_logs_request() {
    let log = saehrimnir::request_log::RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log.clone()),
    );

    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/events/ev%2D001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let snap = log.snapshot();
    assert!(
        snap.iter()
            .any(|e| e.command == "DELETE /v1.0/me/events/ev%2D001" && e.detail["id"] == "ev-001")
    );
}

#[tokio::test]
async fn graph_patch_event_404s_unknown_id() {
    let log = saehrimnir::request_log::RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log.clone()),
    );
    let body = serde_json::json!({ "subject": "Renamed" });
    let (status, v) = json_request(app, "PATCH", "/v1.0/me/events/ev-missing", Some(body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
    // The middleware still records the (method, path) envelope,
    // but the 404 short-circuits before the body is parsed and
    // attached, so no `body` detail leaks into the log.
    let snap = log.snapshot();
    assert!(!snap.iter().any(|e| !e.detail["body"].is_null()));
}

#[tokio::test]
async fn graph_delete_event_404s_unknown_id() {
    let log = saehrimnir::request_log::RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/graph-calendar-small.toml")).unwrap();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log.clone()),
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/events/ev-missing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let bytes = saehrimnir::web::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["error"]["code"], "ResourceNotFound");
    let snap = log.snapshot();
    assert!(
        !snap
            .iter()
            .any(|e| e.command.starts_with("DELETE /v1.0/me/events/") && !e.detail["id"].is_null())
    );
}

// ── Calendar mutation round-trip through events/delta ──────────────

/// Regression: a tombstone for an event destroyed in calendar A
/// must NOT surface in calendar B's `calendarView/delta` walk. The
/// destroyed-id walk used to ignore parent_id; folder/calendar
/// scoping is now enforced via `event_destroyed_parents` on each
/// transition.
#[tokio::test]
async fn graph_calendar_view_delta_does_not_leak_tombstones_across_calendars() {
    let app = calendar_router();

    // Bootstrap both calendars and capture their deltaLinks.
    let (_, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/calendars/cal-personal/calendarView/delta?{CAL_WINDOW}"),
    )
    .await;
    assert_eq!(v["value"].as_array().unwrap().len(), 0);
    let cal_personal_link = v["@odata.deltaLink"].as_str().unwrap().to_string();
    let (_, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/calendars/cal-work/calendarView/delta?{CAL_WINDOW}"),
    )
    .await;
    let cal_work_link = link_path(&v, "@odata.deltaLink");

    // Delete an event that lives in cal-work.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/events/ev-001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // cal-personal's follow-up delta must be empty: the destroy
    // happened in a sibling calendar.
    let path = cal_personal_link
        .split_once("/v1.0/")
        .map(|(_, s)| format!("/v1.0/{s}"))
        .expect("deltaLink starts with /v1.0/");
    let (status, v) = get_json_with(app.clone(), &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["value"].as_array().unwrap().len(),
        0,
        "cal-personal saw cross-calendar tombstone: {v:?}"
    );

    // Sanity: cal-work's delta DOES see the tombstone.
    let (_, v) = get_json_with(app, &cal_work_link).await;
    let value = v["value"].as_array().unwrap();
    assert!(
        value
            .iter()
            .any(|e| e["id"] == "ev-001" && e["@removed"]["reason"] == "deleted"),
        "cal-work missed the tombstone it should see: {value:?}"
    );
}

/// Create + patch + delete events, then verify each shows up in the
/// next `calendarView/delta` cycle. Proves the mutation surface
/// actually persists into the change log and round-trips through
/// the Graph delta endpoint - closes the M6.10 audit gap on item 3.
#[tokio::test]
async fn graph_event_write_reads_offsetless_date_time_in_its_time_zone() {
    // Real Graph sends `dateTime` offsetless (often with a seven-digit
    // fraction) beside a separate `timeZone`, a Windows or IANA id.
    let app = calendar_router();
    let create = |start: &str, end: &str, tz: &str| {
        serde_json::json!({
            "subject": "Zoned",
            "start": { "dateTime": start, "timeZone": tz },
            "end":   { "dateTime": end, "timeZone": tz },
        })
    };
    for (start, end, tz, want_start, want_end) in [
        (
            "2026-04-01T09:00:00.0000000",
            "2026-04-01T10:00:00.0000000",
            "UTC",
            "2026-04-01T09:00:00Z",
            "2026-04-01T10:00:00Z",
        ),
        // Oslo is UTC+2 in April (DST).
        (
            "2026-04-01T09:00:00",
            "2026-04-01T10:00:00",
            "W. Europe Standard Time",
            "2026-04-01T07:00:00Z",
            "2026-04-01T08:00:00Z",
        ),
        (
            "2026-04-01T09:00:00",
            "2026-04-01T10:00:00",
            "Europe/Oslo",
            "2026-04-01T07:00:00Z",
            "2026-04-01T08:00:00Z",
        ),
        // An explicit offset on dateTime wins over timeZone.
        (
            "2026-04-01T09:00:00+01:00",
            "2026-04-01T10:00:00+01:00",
            "Europe/Oslo",
            "2026-04-01T08:00:00Z",
            "2026-04-01T09:00:00Z",
        ),
    ] {
        let (status, v) = json_request(
            app.clone(),
            "POST",
            "/v1.0/me/calendars/cal-work/events",
            Some(create(start, end, tz)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{tz} {start}: {v}");
        assert_eq!(v["start"]["dateTime"], want_start, "{tz} {start}");
        assert_eq!(v["end"]["dateTime"], want_end, "{tz} {start}");
    }

    // A zone neither vocabulary knows, and the jiff-superset shapes a
    // strict parser refuses, are 400 rather than a UTC guess.
    for (start, tz) in [
        ("2026-04-01T09:00:00", "Mars Standard Time"),
        ("2026-04-01 09:00:00", "UTC"),
        ("2026-04-01T09:00", "UTC"),
    ] {
        let (status, _) = json_request(
            app.clone(),
            "POST",
            "/v1.0/me/calendars/cal-work/events",
            Some(create(start, "2026-04-01T10:00:00", tz)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{tz} {start}");
    }
    // A present non-string zone is refused even beside an offset.
    let (status, _) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(serde_json::json!({
            "start": { "dateTime": "2026-04-01T09:00:00Z", "timeZone": null },
            "end":   { "dateTime": "2026-04-01T10:00:00Z", "timeZone": "UTC" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // PATCH takes the same shape.
    let (status, v) = json_request(
        app.clone(),
        "PATCH",
        "/v1.0/me/events/ev-001",
        Some(serde_json::json!({
            "start": { "dateTime": "2026-01-15T10:00:00", "timeZone": "W. Europe Standard Time" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["start"]["dateTime"], "2026-01-15T09:00:00Z");
}

/// The zone a Graph write names is stored and read back as the series
/// anchor, so a client expands a recurrence in it rather than in UTC
/// (where a weekly 09:00 Oslo series would drift an hour at DST).
/// `start` / `end` stay UTC; `originalStartTimeZone` and
/// `range.recurrenceTimeZone` carry the zone, and every local default -
/// `startDate`, the implicit weekday - is read in it: Monday 00:30 Oslo
/// is Sunday 23:30Z, and the series is still a Monday series.
#[tokio::test]
async fn graph_event_write_stores_its_zone_as_the_recurrence_anchor() {
    let app = calendar_router();
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(serde_json::json!({
            "subject": "Standup",
            "start": { "dateTime": "2026-03-02T00:30:00", "timeZone": "Europe/Oslo" },
            "end":   { "dateTime": "2026-03-02T01:00:00", "timeZone": "Europe/Oslo" },
            "recurrence": {
                "pattern": { "type": "weekly", "interval": 1, "daysOfWeek": [] },
                "range": { "type": "noEnd", "startDate": "2026-03-02" }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["start"]["dateTime"], "2026-03-01T23:30:00Z");
    assert_eq!(v["start"]["timeZone"], "UTC");
    assert_eq!(v["originalStartTimeZone"], "Europe/Oslo");
    assert_eq!(v["originalEndTimeZone"], "Europe/Oslo");
    let range = &v["recurrence"]["range"];
    assert_eq!(range["startDate"], "2026-03-02", "{v}");
    assert_eq!(range["recurrenceTimeZone"], "Europe/Oslo");
    assert_eq!(
        v["recurrence"]["pattern"]["daysOfWeek"],
        serde_json::json!(["monday"])
    );

    // A client reading in UTC moves a recurring event's start
    // without restating the series with a PATCH that carries a UTC start and
    // the recurrence it read back (Oslo zone, new startDate). The series
    // keeps its Oslo anchor.
    let id = v["id"].as_str().unwrap().to_string();
    let mut recurrence = v["recurrence"].clone();
    recurrence["range"]["startDate"] = serde_json::json!("2026-03-09");
    let (status, v) = json_request(
        app.clone(),
        "PATCH",
        &format!("/v1.0/me/events/{id}"),
        Some(serde_json::json!({
            "start": { "dateTime": "2026-03-08T23:30:00.0000000", "timeZone": "UTC" },
            "end":   { "dateTime": "2026-03-09T00:00:00.0000000", "timeZone": "UTC" },
            "recurrence": recurrence,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["originalStartTimeZone"], "Europe/Oslo", "{v}");
    assert_eq!(v["recurrence"]["range"]["startDate"], "2026-03-09");
    // A start-only PATCH keeps the end, so jumping a week past it fails.
    let (status, refused) = json_request(
        app.clone(),
        "PATCH",
        &format!("/v1.0/me/events/{id}"),
        Some(serde_json::json!({
            "start": { "dateTime": "2026-03-15T23:30:00", "timeZone": "UTC" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    // A start-only edit within the interval keeps the series anchor.
    let (status, v) = json_request(
        app.clone(),
        "PATCH",
        &format!("/v1.0/me/events/{id}"),
        Some(json!({
            "start": { "dateTime": "2026-03-08T23:45:00", "timeZone": "UTC" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["end"]["dateTime"], "2026-03-09T00:00:00Z");
    assert_eq!(v["originalStartTimeZone"], "Europe/Oslo", "{v}");

    // A UTC event reads back with UTC as its original zone.
    let (_, v) = get_json_with(app.clone(), "/v1.0/me/events/ev-001").await;
    assert_eq!(v["originalStartTimeZone"], "UTC");

    // A named recurrenceTimeZone is the series anchor even when the
    // start is spelled in another zone; an end in another zone resolves
    // to its own instant.
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(serde_json::json!({
            "start": { "dateTime": "2026-03-02T08:00:00", "timeZone": "UTC" },
            "end":   { "dateTime": "2026-03-02T10:00:00", "timeZone": "Europe/Oslo" },
            "recurrence": {
                "pattern": { "type": "daily", "interval": 1 },
                "range": { "type": "noEnd", "startDate": "2026-03-02",
                           "recurrenceTimeZone": "Europe/Oslo" }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["originalStartTimeZone"], "Europe/Oslo");
    assert_eq!(v["end"]["dateTime"], "2026-03-02T09:00:00Z");

    // Flipping a timed Oslo event to all-day turns both sides into the
    // local date labels (00:30 Oslo on June 2 is June 1 in UTC).
    let (_, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(serde_json::json!({
            "start": { "dateTime": "2026-06-02T00:30:00", "timeZone": "Europe/Oslo" },
            "end":   { "dateTime": "2026-06-02T01:30:00", "timeZone": "Europe/Oslo" },
        })),
    )
    .await;
    let flip = v["id"].as_str().unwrap().to_string();
    let (status, v) = json_request(
        app.clone(),
        "PATCH",
        &format!("/v1.0/me/events/{flip}"),
        Some(serde_json::json!({ "isAllDay": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["start"]["dateTime"], "2026-06-02T00:00:00Z", "{v}");
    assert_eq!(v["end"]["dateTime"], "2026-06-03T00:00:00Z");

    // An all-day value is a date label read from the written digits, not
    // from the instant (Oslo midnight is the previous day in UTC).
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(serde_json::json!({
            "subject": "Holiday",
            "isAllDay": true,
            "start": { "dateTime": "2026-05-17T00:00:00", "timeZone": "Europe/Oslo" },
            "end":   { "dateTime": "2026-05-18T00:00:00", "timeZone": "Europe/Oslo" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["start"]["dateTime"], "2026-05-17T00:00:00Z");
    assert_eq!(v["end"]["dateTime"], "2026-05-18T00:00:00Z");
}

#[tokio::test]
async fn graph_all_day_reread_recovers_civil_bounds_with_the_same_change_key() {
    let app = calendar_router();
    for (written_zone, original_zone) in [
        ("America/New_York", "Eastern Standard Time"),
        ("Europe/Oslo", "Europe/Oslo"),
        ("UTC", "UTC"),
    ] {
        let (status, created) = send_json(
            &app,
            "POST",
            "/v1.0/me/calendars/cal-work/events",
            Some(json!({
                "isAllDay": true,
                "start": { "dateTime": "2026-03-08T00:00:00", "timeZone": written_zone },
                "end": { "dateTime": "2026-03-09T00:00:00", "timeZone": written_zone },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap();
        let path = format!("/v1.0/me/calendars/cal-work/events/{id}");
        let (_, ordinary) = get_json_with(app.clone(), &path).await;
        assert_eq!(ordinary["start"]["dateTime"], "2026-03-08T00:00:00Z");
        assert_eq!(ordinary["originalStartTimeZone"], original_zone);
        let prefer = format!("outlook.timezone=\"{original_zone}\"");
        let (status, named) = send_json_with_headers(
            &app,
            "GET",
            &path,
            None,
            &[("Prefer", "odata.maxpagesize=10"), ("Prefer", &prefer)],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(named["id"], id);
        assert_eq!(named["changeKey"], ordinary["changeKey"]);
        assert_eq!(named["changeKey"], created["changeKey"]);
        assert_eq!(named["originalEndTimeZone"], original_zone);
        assert_eq!(
            named["start"],
            json!({ "dateTime": "2026-03-08T00:00:00", "timeZone": original_zone })
        );
        assert_eq!(
            named["end"],
            json!({ "dateTime": "2026-03-09T00:00:00", "timeZone": original_zone })
        );

        let old = named["@odata.etag"].as_str().unwrap();
        let (status, updated) = send_json_with_headers(
            &app,
            "PATCH",
            &path,
            Some(json!({
                "end": { "dateTime": "2026-03-10T00:00:00", "timeZone": original_zone },
            })),
            &[("If-Match", old)],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_ne!(updated["changeKey"], named["changeKey"]);
        assert_eq!(updated["originalStartTimeZone"], original_zone);
        assert_eq!(updated["start"]["dateTime"], ordinary["start"]["dateTime"]);
        assert_eq!(updated["end"]["dateTime"], "2026-03-10T00:00:00Z");
    }
}

/// A fixture event authored with `time_zone` is served at its real
/// instant on Graph: `ev-tzid` is 09:00 Oslo (07:00Z) on 2026-06-02.
/// Graph used to read the authored digits as UTC and serve 09:00Z.
#[tokio::test]
async fn graph_serves_a_zoned_fixture_event_at_its_real_instant() {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-pull-small.toml")).unwrap();
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    let (status, v) = get_json_with(app, "/v1.0/me/events/ev-tzid").await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["start"]["dateTime"], "2026-06-02T07:00:00Z");
    assert_eq!(v["originalStartTimeZone"], "Europe/Oslo");
}

#[tokio::test]
async fn graph_calendar_view_refuses_a_malformed_bound() {
    let (status, _) = get_json_with(
        calendar_router(),
        "/v1.0/me/calendars/cal-work/calendarView?startDateTime=2026-01-01%2000:00:00&endDateTime=2026-02-01T00:00:00",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn graph_calendar_mutations_round_trip_through_delta() {
    // Pin one router so every request hits the same fixture handle.
    let app = calendar_router();

    // Initial bootstrap: capture the `@odata.deltaLink` so the
    // follow-up call can prove "since this state, here's what
    // changed".
    let (_, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/calendars/cal-work/calendarView/delta?{CAL_WINDOW}"),
    )
    .await;
    let initial_delta_link = v["@odata.deltaLink"].as_str().unwrap().to_string();
    let initial_events = v["value"].as_array().unwrap().len();

    // 1. Create a new event.
    let create_body = serde_json::json!({
        "subject": "Round-trip event",
        "start": { "dateTime": "2026-04-01T09:00:00Z", "timeZone": "UTC" },
        "end":   { "dateTime": "2026-04-01T10:00:00Z", "timeZone": "UTC" },
    });
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(create_body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created_id = v["id"].as_str().unwrap().to_string();

    // 2. Patch one of the seeded events.
    let (status, _) = json_request(
        app.clone(),
        "PATCH",
        "/v1.0/me/events/ev-001",
        Some(serde_json::json!({ "subject": "Renamed in round-trip" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 3. Delete another seeded event.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/events/ev-002")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // 4. Follow-up delta against the original deltaLink. Should
    // contain: the new event (full body), the patched event (full
    // body with new subject), and a tombstone for the deleted event.
    let path_with_token = initial_delta_link
        .split_once("/v1.0/")
        .map(|(_, s)| format!("/v1.0/{s}"))
        .expect("deltaLink starts with /v1.0/");
    let (status, v) = get_json_with(app.clone(), &path_with_token).await;
    assert_eq!(status, StatusCode::OK);
    let value = v["value"].as_array().unwrap();
    assert_eq!(
        value.len(),
        3,
        "expected created+updated+destroyed: {value:?}"
    );

    // The created event projects with its full body.
    let created_in_delta = value
        .iter()
        .find(|e| e["id"] == serde_json::Value::String(created_id.clone()))
        .expect("created event missing from delta");
    assert_eq!(created_in_delta["subject"], "Round-trip event");

    // The patched event projects with its updated subject.
    let patched_in_delta = value
        .iter()
        .find(|e| e["id"] == "ev-001")
        .expect("patched event missing from delta");
    assert_eq!(patched_in_delta["subject"], "Renamed in round-trip");

    // The deleted event appears as a Graph-style tombstone.
    let deleted_in_delta = value
        .iter()
        .find(|e| e["id"] == "ev-002")
        .expect("deleted event missing from delta");
    assert_eq!(deleted_in_delta["@removed"]["reason"], "deleted");

    // The fresh deltaLink in this response carries the post-mutation
    // state, so a second follow-up returns empty.
    let new_delta_link = v["@odata.deltaLink"].as_str().unwrap().to_string();
    let path_with_new_token = new_delta_link
        .split_once("/v1.0/")
        .map(|(_, s)| format!("/v1.0/{s}"))
        .expect("deltaLink starts with /v1.0/");
    let (_, v2) = get_json_with(app.clone(), &path_with_new_token).await;
    assert_eq!(v2["value"].as_array().unwrap().len(), 0);

    // Sanity: the initial bootstrap had two events; current cal-work
    // event count is 2 (one created + one survivor after delete).
    let (_, v3) = get_json_with(app, "/v1.0/me/calendars/cal-work/events").await;
    assert_eq!(v3["value"].as_array().unwrap().len(), 2);
    let _ = initial_events; // documenting the pre-state was 2 too.
}

// ── Contact sync ─────────────────────────────────────────────────────

fn router_contacts() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Real Graph's `/contactFolders` lists only the children of the
/// default Contacts folder: never the default folder itself (a client synthesises that book as
/// `contacts`), and a parentless fixture
/// folder reports the default folder as its `parentFolderId`.
#[tokio::test]
async fn graph_contact_folders_list_excludes_the_default_folder() {
    let (status, v) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders?$select=id,displayName,parentFolderId&$top=250",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["@odata.context"],
        "https://graph.microsoft.com/v1.0/$metadata#me/contactFolders"
    );
    let folders = v["value"].as_array().unwrap();
    assert_eq!(folders.len(), 1, "{v}");
    assert_eq!(folders[0]["id"], "cf-vendors");
    assert_eq!(folders[0]["parentFolderId"], "cf-default");
    // No nextLink: the page fits in one shot.
    assert!(v.get("@odata.nextLink").is_none());
}

/// A discovery walk in its exact request shape: list
/// `/contactFolders`, then `childFolders` of each folder returned.
/// Over a default + child + grandchild tree it must see each real
/// folder exactly once and never the default folder (which it
/// already holds as the synthetic `contacts` book).
#[tokio::test]
async fn graph_contact_folder_discovery_walk_sees_each_folder_once() {
    let mut fix =
        fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    let account_id = fix.contact_folders[0].account_id.clone();
    fix.contact_folders
        .push(saehrimnir::fixture::ContactFolder {
            id: "cf-europe".to_string(),
            account_id,
            display_name: "Europe".to_string(),
            parent_folder_id: Some("cf-vendors".to_string()),
            is_default: false,
        });
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));

    let select = "$select=id,displayName,parentFolderId&$top=250";
    let mut seen: Vec<String> = Vec::new();
    let mut pending = vec![format!("/v1.0/me/contactFolders?{select}")];
    while let Some(url) = pending.pop() {
        let (status, v) = get_json_with(app.clone(), &url).await;
        assert_eq!(status, StatusCode::OK, "{url}: {v}");
        for f in v["value"].as_array().unwrap() {
            let id = f["id"].as_str().unwrap().to_string();
            pending.push(format!(
                "/v1.0/me/contactFolders/{id}/childFolders?{select}"
            ));
            seen.push(id);
        }
    }
    seen.sort();
    assert_eq!(seen, ["cf-europe", "cf-vendors"]);

    // The grandchild names its real parent.
    let (_, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/contactFolders/cf-vendors/childFolders?{select}"),
    )
    .await;
    assert_eq!(v["value"][0]["parentFolderId"], "cf-vendors");

    // The default folder's own childFolders are the top-level listing.
    let (_, v) = get_json_with(
        app,
        &format!("/v1.0/me/contactFolders/cf-default/childFolders?{select}"),
    )
    .await;
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["cf-vendors"]);
}

#[tokio::test]
async fn graph_contact_folder_by_id_returns_single_folder() {
    let (status, v) = get_json_with(router_contacts(), "/v1.0/me/contactFolders/cf-default").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "cf-default");
    assert_eq!(v["displayName"], "Contacts");
}

#[tokio::test]
async fn graph_contact_folder_default_alias_resolves_to_is_default_folder() {
    let (status, v) = get_json_with(router_contacts(), "/v1.0/me/contactFolders/default").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "cf-default");
}

#[tokio::test]
async fn graph_contact_folder_unknown_id_returns_404() {
    let (status, _) = get_json_with(router_contacts(), "/v1.0/me/contactFolders/cf-bogus").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_contacts_in_folder_emit_full_projection() {
    let (status, v) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders/cf-default/contacts?$select=id,displayName,emailAddresses,parentFolderId&$top=999",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let contacts = v["value"].as_array().unwrap();
    // Three contacts in cf-default: contact-001, contact-002, contact-003.
    // contact-100 is in cf-vendors and must NOT appear here.
    assert_eq!(contacts.len(), 3);
    let ids: Vec<&str> = contacts.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["contact-001", "contact-002", "contact-003"]);

    // Wire shape: id, parentFolderId, displayName, emailAddresses.
    let alice = &contacts[0];
    assert_eq!(alice["parentFolderId"], "cf-default");
    assert_eq!(alice["displayName"], "Alice Anderson");
    let emails = alice["emailAddresses"].as_array().unwrap();
    assert_eq!(emails.len(), 2);
    assert_eq!(emails[0]["address"], "alice@example.com");
    assert_eq!(emails[0]["name"], "Alice Anderson");
    // Bare-string sugar gets folded into {address} with no name.
    assert_eq!(emails[1]["address"], "alice.anderson@example.org");
    assert!(emails[1].get("name").is_none());

    // A contact without email addresses still has an empty array.
    let charlie = &contacts[2];
    assert!(charlie["emailAddresses"].as_array().unwrap().is_empty());
    assert!(charlie.get("displayName").is_none());
}

#[tokio::test]
async fn graph_contacts_in_unknown_folder_returns_404() {
    let (status, _) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders/cf-bogus/contacts",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_single_contact_in_folder_returns_one_body() {
    let (status, v) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders/cf-default/contacts/contact-002",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "contact-002");
    assert_eq!(v["displayName"], "Bob Bell");

    // Wrong folder for that id: 404.
    let (status, _) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders/cf-vendors/contacts/contact-002",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_single_contact_folder_agnostic_resolves_by_id() {
    let (status, v) = get_json_with(router_contacts(), "/v1.0/me/contacts/contact-100").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "contact-100");
    assert_eq!(v["parentFolderId"], "cf-vendors");
}

#[tokio::test]
async fn graph_bare_contact_list_only_lists_the_default_folder() {
    let (status, v) = get_json_with(
        router_contacts(),
        "/v1.0/me/contacts?$select=id,displayName",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["contact-001", "contact-002", "contact-003"]);

    // $top paginates with an @odata.nextLink.
    let (status, v) = get_json_with(router_contacts(), "/v1.0/me/contacts?$top=2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 2);
    assert!(v["@odata.nextLink"].is_string());
}

#[tokio::test]
async fn graph_contact_crud_and_email_filter() {
    let app = router_contacts();

    // Create in the default folder.
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/contacts",
        Some(json!({
            "displayName": "New Person",
            "emailAddresses": [{ "address": "new@example.com" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(v["displayName"], "New Person");
    assert_eq!(v["parentFolderId"], "cf-default");
    let id = v["id"].as_str().unwrap().to_string();

    let path = format!("/v1.0/me/contacts/{id}");
    let etag = v["@odata.etag"].as_str().unwrap().to_owned();
    let (_, from_folder) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/contactFolders/cf-default/contacts/{id}"),
    )
    .await;
    assert_eq!(from_folder["@odata.etag"], etag);
    let patch = json!({ "displayName": "Renamed" });
    let (status, v) = send_json_with_headers(
        &app,
        "PATCH",
        &path,
        Some(patch.clone()),
        &[("If-Match", &etag)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["displayName"], "Renamed");
    let current = v["@odata.etag"].as_str().unwrap();
    assert_ne!(current, etag);
    for (method, body) in [("PATCH", Some(patch)), ("DELETE", None)] {
        let (status, error) =
            send_json_with_headers(&app, method, &path, body, &[("If-Match", &etag)]).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(error["error"]["code"], "ErrorPreconditionFailed");
    }
    assert_eq!(
        get_json_with(app.clone(), &path).await.1["@odata.etag"],
        current
    );

    // $filter by email narrows the list to the matching contact.
    let (status, v) = get_json_with(
        app.clone(),
        "/v1.0/me/contactFolders/cf-default/contacts?$filter=emailAddresses/any(a:a/address%20eq%20'bob@example.com')",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["contact-002"]);

    let (status, _) =
        send_json_with_headers(&app, "DELETE", &path, None, &[("If-Match", current)]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(get_json_with(app, &path).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_contacts_delta_initial_dump_then_latest_shortcut() {
    let app = router_contacts();

    // Bootstrap: full dump + deltaLink (cf-default has 3 contacts,
    // small enough to fit in one page).
    let (status, v) = get_json_with(
        app.clone(),
        "/v1.0/me/contactFolders/cf-default/contacts/delta?$select=id",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let value = v["value"].as_array().unwrap();
    assert_eq!(value.len(), 3);
    let delta_link = v["@odata.deltaLink"].as_str().unwrap().to_string();

    // Follow up with the deltaLink's path: empty value, fresh
    // deltaLink. (Token pinned to current state; nothing changed.)
    let path_with_token = delta_link
        .split_once("/v1.0/")
        .map(|(_, p)| format!("/v1.0/{p}"))
        .unwrap();
    let (_, v2) = get_json_with(app.clone(), &path_with_token).await;
    assert_eq!(v2["value"].as_array().unwrap().len(), 0);
    assert!(v2["@odata.deltaLink"].is_string());

    // `?$deltatoken=latest` shortcut: empty page, fresh deltaLink,
    // no contact dump regardless of what's in the fixture.
    let (status, v3) = get_json_with(
        app,
        "/v1.0/me/contactFolders/cf-default/contacts/delta?$deltatoken=latest",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v3["value"].as_array().unwrap().len(), 0);
    assert!(v3["@odata.deltaLink"].is_string());
}

/// The synthetic default book uses the mailbox-level delta route.
#[tokio::test]
async fn graph_default_book_contacts_delta_walk() {
    let app = router_contacts();
    let (status, v) = get_json_with(
        app.clone(),
        "/v1.0/me/contacts/delta?$select=id,displayName,emailAddresses,parentFolderId&$top=250",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let ids: Vec<&str> = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["contact-001", "contact-002", "contact-003"]);
    let delta_link = v["@odata.deltaLink"].as_str().unwrap();
    assert!(
        delta_link.contains("/v1.0/me/contacts/delta?"),
        "{delta_link}"
    );
    let follow = delta_link
        .split_once("/v1.0/")
        .map(|(_, p)| format!("/v1.0/{p}"))
        .unwrap();
    let (status, v2) = get_json_with(app.clone(), &follow).await;
    assert_eq!(status, StatusCode::OK);
    assert!(v2["value"].as_array().unwrap().is_empty());
    assert!(v2["@odata.deltaLink"].is_string());

    // The /users/{id} twin.
    let (status, v3) = get_json_with(
        app,
        "/v1.0/users/account-1/contacts/delta?$select=id,displayName,emailAddresses,parentFolderId&$top=250",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v3["value"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn graph_default_contact_delta_reconciles_a_retired_and_reissued_folder() {
    let fix = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "contact-handoff" })
        account({ id = "a", name = "a@example.com" })
        contact_folder({ id = "old-book", display_name = "Old", is_default = true })
        contact({ id = "departed", folder_id = "old-book", emails = {} })
        contact({ id = "reused", folder_id = "old-book", emails = {} })
        change({ id = "empty", contact_destroy = { "departed", "reused" } })
        change({ id = "retire", contact_folder_destroy = { "old-book" } })
        change({
            id = "replace",
            contact_folder_create = {
                { id = "new-book", display_name = "New", is_default = true },
                { id = "old-book", display_name = "Reissued" },
            },
            contact_create = {
                { id = "new-contact", folder_id = "new-book", emails = {} },
                { id = "reused", folder_id = "old-book", emails = {} },
            },
        })
        "#,
        "@contact-handoff",
    )
    .unwrap();
    let shared = SharedHandles::for_test(fix);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let graph = graph::router(graph::AppState::for_test(shared));
    let bare = "/v1.0/me/contacts/delta";
    let alias = "/v1.0/users/a/contactFolders/default/contacts/delta";
    let path = |body: &Value, key: &str| {
        let link = body[key].as_str().unwrap();
        format!("/v1.0/{}", link.split_once("/v1.0/").unwrap().1)
    };

    let (_, bare_first) = get_json_with(graph.clone(), bare).await;
    let (_, alias_first) = get_json_with(graph.clone(), alias).await;
    let (_, page_one) = get_json_with(graph.clone(), &format!("{alias}?$top=1")).await;
    assert_eq!(page_one["value"][0]["id"], "departed");

    for step in ["empty", "retire"] {
        let (status, body) = send_json(
            &admin,
            "POST",
            "/test/fixture/step",
            Some(json!({"expect": step})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, gap) = get_json_with(graph.clone(), &path(&alias_first, "@odata.deltaLink")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        gap["value"],
        json!([
            {"id": "departed", "@removed": {"reason": "deleted"}},
            {"id": "reused", "@removed": {"reason": "deleted"}},
        ])
    );
    assert_eq!(
        get_json_with(graph.clone(), alias).await.0,
        StatusCode::NOT_FOUND
    );

    let (status, body) = send_json(
        &admin,
        "POST",
        "/test/fixture/step",
        Some(json!({"expect": "replace"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, page_two) =
        get_json_with(graph.clone(), &path(&page_one, "@odata.nextLink")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page_two["value"].as_array().unwrap().len(), 1);
    assert_eq!(page_two["value"][0]["id"], "reused");

    for prior in [&bare_first, &alias_first, &page_two] {
        let (status, body) = get_json_with(graph.clone(), &path(prior, "@odata.deltaLink")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["value"][0]["id"], "new-contact");
        assert_eq!(body["value"][0]["parentFolderId"], "new-book");
        assert_eq!(
            body["value"].as_array().unwrap()[1..],
            gap["value"].as_array().unwrap()[..]
        );
        let (_, steady) = get_json_with(graph.clone(), &path(&body, "@odata.deltaLink")).await;
        assert_eq!(steady["value"], json!([]));
    }
    let (_, from_empty) = get_json_with(graph, &path(&gap, "@odata.deltaLink")).await;
    assert_eq!(from_empty["value"].as_array().unwrap().len(), 1);
    assert_eq!(from_empty["value"][0]["id"], "new-contact");
}

#[tokio::test]
async fn paged_default_contact_bootstrap_accounts_for_rows_created_between_pages() {
    let app = router_contacts();
    let (_, first) = get_json_with(app.clone(), "/v1.0/me/contacts/delta?$top=2").await;
    let (status, created) = send_json(
        &app,
        "POST",
        "/v1.0/me/contacts",
        Some(json!({"displayName": "Late"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap();
    let follow = |body: &Value, key: &str| {
        format!(
            "/v1.0/{}",
            body[key].as_str().unwrap().split_once("/v1.0/").unwrap().1
        )
    };
    let (status, last) = get_json_with(app.clone(), &follow(&first, "@odata.nextLink")).await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert_eq!(last["value"][1]["id"], id);
    let (status, _) = send_json(&app, "DELETE", &format!("/v1.0/me/contacts/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, next) = get_json_with(app, &follow(&last, "@odata.deltaLink")).await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(
        next["value"],
        json!([{"id": id, "@removed": {"reason": "deleted"}}])
    );
}

#[tokio::test]
async fn graph_contact_delta_bootstrap_keeps_untouched_rows_after_a_delete() {
    for route in [
        "/v1.0/me/contacts/delta",
        "/v1.0/me/contactFolders/cf-default/contacts/delta",
        "/v1.0/users/account-1/contactFolders/default/contacts/delta",
    ] {
        let app = router_contacts();
        let (_, first) = get_json_with(app.clone(), &format!("{route}?$top=1")).await;
        assert_eq!(first["value"][0]["id"], "contact-001");
        let (status, _) = send_json(&app, "DELETE", "/v1.0/me/contacts/contact-001", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, second) =
            get_json_with(app.clone(), &link_path(&first, "@odata.nextLink")).await;
        assert_eq!(status, StatusCode::OK, "{route}: {second}");
        assert_eq!(second["value"][0]["id"], "contact-002");
        let (status, last) =
            get_json_with(app.clone(), &link_path(&second, "@odata.nextLink")).await;
        assert_eq!(status, StatusCode::OK, "{route}: {last}");
        assert_eq!(last["value"][0]["id"], "contact-003");
        let (status, delta) = get_json_with(app, &link_path(&last, "@odata.deltaLink")).await;
        assert_eq!(status, StatusCode::OK, "{route}: {delta}");
        assert_eq!(
            delta["value"],
            json!([{"id": "contact-001", "@removed": {"reason": "deleted"}}])
        );
    }
}

#[tokio::test]
async fn graph_contact_delta_reconciles_an_insert_behind_the_page_boundary() {
    let fix = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "contacts-before-boundary" })
        account({ id = "a", name = "a@example.com" })
        contact_folder({ id = "contacts/team", display_name = "Team", is_default = true })
        contact({ id = "y-contact", folder_id = "contacts/team", emails = {} })
        contact({ id = "z-contact", folder_id = "contacts/team", emails = {} })
        "#,
        "@contacts-before-boundary",
    )
    .unwrap();
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    let (status, first) = get_json_with(
        app.clone(),
        "/v1.0/users/a/contactFolders/contacts%2Fteam/contacts/delta?$top=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["value"][0]["id"], "y-contact");

    let (status, created) = send_json(
        &app,
        "POST",
        "/v1.0/me/contacts",
        Some(json!({"displayName": "Inserted"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, last) = get_json_with(app.clone(), &link_path(&first, "@odata.nextLink")).await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert_eq!(last["value"].as_array().unwrap().len(), 1);
    assert_eq!(last["value"][0]["id"], "z-contact");
    let (status, delta) = get_json_with(app, &link_path(&last, "@odata.deltaLink")).await;
    assert_eq!(status, StatusCode::OK, "{delta}");
    assert_eq!(delta["value"], json!([created]));
}

#[tokio::test]
async fn graph_contact_delta_refuses_unknown_and_evicted_links() {
    let app = router_contacts();
    let bare = "/v1.0/me/contacts/delta";
    let fixed = "/v1.0/me/contactFolders/cf-default/contacts/delta";
    for route in [bare, fixed] {
        assert_contact_sync_state_gone(app.clone(), &format!("{route}?$deltatoken=d.unknown"))
            .await;
    }
    let (_, first) = get_json_with(app.clone(), &format!("{bare}?$top=1")).await;
    let (_, steady) = get_json_with(app.clone(), &format!("{fixed}?$deltatoken=latest")).await;
    for change in 0..=fixture::ChangeLog::MAX_TRANSITIONS {
        let (status, body) = send_json(
            &app,
            "PATCH",
            "/v1.0/me/contacts/contact-003",
            Some(json!({"displayName": format!("Edit {change}")})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_contact_sync_state_gone(app.clone(), &link_path(&first, "@odata.nextLink")).await;
    assert_contact_sync_state_gone(app.clone(), &link_path(&steady, "@odata.deltaLink")).await;
    let (status, restarted) = get_json_with(app, fixed).await;
    assert_eq!(status, StatusCode::OK, "{restarted}");
    assert_eq!(restarted["value"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn graph_contact_delta_refuses_links_from_before_fixture_reset() {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let graph = graph::router(graph::AppState::for_test(shared));
    let route = "/v1.0/me/contacts/delta";
    let (_, first) = get_json_with(graph.clone(), &format!("{route}?$top=1")).await;
    let (_, steady) = get_json_with(graph.clone(), &format!("{route}?$deltatoken=latest")).await;
    let (status, _) = send_json(&admin, "POST", "/test/fixture/reset", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_contact_sync_state_gone(graph.clone(), &link_path(&first, "@odata.nextLink")).await;
    assert_contact_sync_state_gone(graph, &link_path(&steady, "@odata.deltaLink")).await;
}

async fn assert_contact_sync_state_gone(app: saehrimnir::web::Router, path: &str) {
    let (status, body) = get_json_with(app, path).await;
    assert_eq!(status, StatusCode::GONE, "{path}: {body}");
    assert_eq!(body["error"]["code"], "syncStateNotFound");
    assert!(body.get("value").is_none());
    assert!(body.get("@odata.deltaLink").is_none());
}

#[tokio::test]
async fn scripted_contact_parent_clear_and_reserved_default_id() {
    let fix = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "contact-folder-authoring" })
        account({ id = "a", name = "a@example.com" })
        contact_folder({ id = "default", display_name = "Contacts", is_default = true })
        contact_folder({ id = "parent", display_name = "Parent" })
        contact_folder({ id = "child", display_name = "Child", parent_folder_id = "parent" })
        change({
            id = "rename", contact_folder_update = {{ id = "child", display_name = "Renamed" }},
        })
        change({ id = "clear", contact_folder_update = {{ id = "child", clear_parent_folder_id = true }} })
        change({ id = "retire", contact_folder_destroy = { "default" } })
        change({ id = "invalid", contact_folder_create = {{ id = "default", display_name = "Reserved" }} })
        "#,
        "@contact-folder-authoring",
    )
    .unwrap();
    let shared = SharedHandles::for_test(fix);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(shared.clone()));
    let graph = graph::router(graph::AppState::for_test(shared));
    for (step, parent) in [("rename", "parent"), ("clear", "default")] {
        let (status, body) = send_json(
            &admin,
            "POST",
            "/test/fixture/step",
            Some(json!({"expect": step})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, child) = get_json_with(graph.clone(), "/v1.0/me/contactFolders/child").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(child["parentFolderId"], parent);
    }
    for (step, expected) in [
        ("retire", StatusCode::OK),
        ("invalid", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (status, body) = send_json(
            &admin,
            "POST",
            "/test/fixture/step",
            Some(json!({"expect": step})),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        if step == "invalid" {
            assert_eq!(body["kind"], "invalidProperties");
        }
    }
    assert_eq!(
        get_json_with(graph, "/v1.0/me/contactFolders/default")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

/// A mail-only fixture (no contact folders at all - the shape of the
/// consumer's `graph-initial`) still has the default book that is
/// always discovered, so its delta is an empty page plus deltaLink.
#[tokio::test]
async fn graph_default_book_contacts_delta_without_contact_folders() {
    let (status, v) = get_json(
        "/v1.0/me/contacts/delta?$select=id,displayName,emailAddresses,parentFolderId&$top=250",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["value"].as_array().unwrap().is_empty());
    assert!(v["@odata.deltaLink"].is_string());
}

/// Address-book discovery walks `childFolders` of every
/// folder `/contactFolders` returns; a leaf answers an empty
/// collection, an unknown folder 404s.
#[tokio::test]
async fn graph_contact_child_folders_walk() {
    let (status, v) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders/cf-vendors/childFolders?$select=id,displayName,parentFolderId&$top=250",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["value"].as_array().unwrap().is_empty());
    assert!(v.get("@odata.nextLink").is_none());

    let (status, _) = get_json_with(
        router_contacts(),
        "/v1.0/me/contactFolders/cf-bogus/childFolders?$select=id,displayName,parentFolderId&$top=250",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Master categories ───────────────────────────────────────────────

fn categories_router_with_log(log: saehrimnir::request_log::RequestLog) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-categories-small.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log))
}

fn categories_router() -> saehrimnir::web::Router {
    categories_router_with_log(saehrimnir::request_log::RequestLog::default())
}

#[tokio::test]
async fn graph_list_categories_projects_fixture_in_declaration_order() {
    let (status, v) = get_json_with(categories_router(), "/v1.0/me/outlook/masterCategories").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["@odata.context"],
        "https://graph.microsoft.com/v1.0/$metadata#me/outlook/masterCategories"
    );
    let arr = v["value"].as_array().unwrap();
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0]["id"], "cat-work");
    assert_eq!(arr[0]["displayName"], "Work");
    assert_eq!(arr[0]["color"], "preset0");
    // No-color category omits the field entirely (matches real Graph
    // behaviour for "color = none" categories, where the property is
    // serialised as the string "none" - we leave it absent instead so
    // a client that round-trips the object can distinguish "unset" from
    // "explicit none").
    assert_eq!(arr[2]["id"], "cat-no-color");
    assert!(arr[2].get("color").is_none());
}

#[tokio::test]
async fn graph_get_category_returns_single_resource() {
    let (status, v) = get_json_with(
        categories_router(),
        "/v1.0/me/outlook/masterCategories/cat-personal",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "cat-personal");
    assert_eq!(v["displayName"], "Personal");
    assert_eq!(v["color"], "preset3");
}

#[tokio::test]
async fn graph_get_category_404s_unknown_id() {
    let (status, v) = get_json_with(
        categories_router(),
        "/v1.0/me/outlook/masterCategories/cat-missing",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_create_category_mints_id_when_absent_and_bumps_state() {
    let log = saehrimnir::request_log::RequestLog::default();
    let app = categories_router_with_log(log.clone());

    let body = serde_json::json!({
        "displayName": "Urgent",
        "color": "preset5",
    });
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/outlook/masterCategories",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // The fixture seeds `synthetic_category_seq` to the highest of
    // (a) the largest `mock-category-N` declared (0 here) and
    // (b) the number of declared categories (3). First mint is 4.
    assert_eq!(v["id"], "mock-category-4");
    assert_eq!(v["displayName"], "Urgent");
    assert_eq!(v["color"], "preset5");

    // Body landed in the request log.
    let snap = log.snapshot();
    let entry = snap
        .iter()
        .find(|e| {
            e.command == "POST /v1.0/me/outlook/masterCategories" && !e.detail["body"].is_null()
        })
        .expect("mutation entry recorded");
    assert_eq!(entry.detail["body"]["displayName"], "Urgent");

    // Follow-up list reflects the new category.
    let (_, v) = get_json_with(app, "/v1.0/me/outlook/masterCategories").await;
    assert_eq!(v["value"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn graph_create_category_refuses_client_supplied_id() {
    let app = categories_router();
    let path = "/v1.0/me/outlook/masterCategories";
    let before = get_json_with(app.clone(), path).await;

    for id in [
        json!("cat-custom"),
        json!("cat-work"),
        Value::Null,
        json!(42),
    ] {
        let body = json!({ "id": id, "displayName": "Custom" });
        let (status, v) = json_request(app.clone(), "POST", path, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"]["code"], "BadRequest");
    }

    assert_eq!(get_json_with(app.clone(), path).await, before);
    let (status, created) =
        json_request(app, "POST", path, Some(json!({ "displayName": "Custom" }))).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["id"], "mock-category-4");
}

#[tokio::test]
async fn graph_create_category_400s_without_display_name() {
    let app = categories_router();
    let body = serde_json::json!({ "color": "preset0" });
    let (status, v) =
        json_request(app, "POST", "/v1.0/me/outlook/masterCategories", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "BadRequest");
}

#[tokio::test]
async fn graph_patch_category_updates_color_and_refuses_display_name() {
    let app = categories_router();
    let path = "/v1.0/me/outlook/masterCategories/cat-work";
    let (status, updated) =
        send_json(&app, "PATCH", path, Some(json!({"color": "preset12"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["id"], "cat-work");
    assert_eq!(updated["displayName"], "Work");
    assert_eq!(updated["color"], "preset12");

    let (status, error) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({"displayName": "Renamed", "color": "preset5"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "BadRequest");
    assert_eq!(get_json_with(app, path).await, (StatusCode::OK, updated));
}

#[tokio::test]
async fn graph_patch_category_404s_unknown_id() {
    let app = categories_router();
    let body = serde_json::json!({ "displayName": "x" });
    let (status, _) = json_request(
        app,
        "PATCH",
        "/v1.0/me/outlook/masterCategories/cat-missing",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_delete_category_returns_204_and_removes_resource() {
    let log = saehrimnir::request_log::RequestLog::default();
    let app = categories_router_with_log(log.clone());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/outlook/masterCategories/cat-work")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Follow-up GET 404s and follow-up list is short by one.
    let (status, _) =
        get_json_with(app.clone(), "/v1.0/me/outlook/masterCategories/cat-work").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, v) = get_json_with(app, "/v1.0/me/outlook/masterCategories").await;
    assert_eq!(v["value"].as_array().unwrap().len(), 2);

    let snap = log.snapshot();
    assert!(snap.iter().any(
        |e| e.command == "DELETE /v1.0/me/outlook/masterCategories/cat-work"
            && e.detail["id"] == "cat-work"
    ));
}

#[tokio::test]
async fn graph_delete_category_404s_unknown_id() {
    let app = categories_router();
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1.0/me/outlook/masterCategories/cat-missing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_category_mutation_records_change_log_transition() {
    // POST -> PATCH -> DELETE should bump fixture.state three times
    // and append three transitions tagged with the right ids.
    let fix = fixture::load(std::path::Path::new("fixtures/graph-categories-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let initial_state = handle.read().unwrap().primary_state().to_string();
    let app = graph::router(graph::AppState::for_test(handles));

    let body = serde_json::json!({ "displayName": "New" });
    let (s1, created) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/outlook/masterCategories",
        Some(body),
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap();
    let path = format!("/v1.0/me/outlook/masterCategories/{id}");

    let body = serde_json::json!({ "color": "preset12" });
    let (s2, _) = json_request(app.clone(), "PATCH", &path, Some(body)).await;
    assert_eq!(s2, StatusCode::OK);

    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(path.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let fix = handle.read().unwrap();
    assert_ne!(fix.primary_state(), initial_state.as_str());
    let account_id = fix.primary_account().id.clone();
    let trans: Vec<_> = fix.change_log_transitions_for(&account_id).collect();
    assert_eq!(trans.len(), 3);
    assert_eq!(trans[0].category_created, [id]);
    assert_eq!(trans[1].category_updated, [id]);
    assert_eq!(trans[2].category_destroyed, [id]);
    // Sibling categories untouched.
    assert!(fix.categories.iter().any(|c| c.id == "cat-work"));
    assert!(!fix.categories.iter().any(|c| c.id == id));
}

// ── Calendar recurrence ─────────────────────────────────────────────

fn recurrence_calendar_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new(
        "fixtures/calendar-recurrence-small.toml",
    ))
    .unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn graph_event_get_emits_weekly_recurrence_structured() {
    let app = recurrence_calendar_router();
    let (status, v) = get_json_with(app, "/v1.0/me/events/ev-weekly").await;
    assert_eq!(status, StatusCode::OK);
    let rec = &v["recurrence"];
    assert_eq!(rec["pattern"]["type"], "weekly");
    assert_eq!(rec["pattern"]["interval"], 1);
    // Preserve BYDAY order in Graph daysOfWeek for stable snapshots.
    assert_eq!(
        rec["pattern"]["daysOfWeek"],
        json!(["monday", "wednesday", "friday"])
    );
    assert_eq!(rec["range"]["type"], "numbered");
    assert_eq!(rec["range"]["numberOfOccurrences"], 10);
    assert_eq!(rec["range"]["startDate"], "2026-01-19");
}

#[tokio::test]
async fn graph_event_get_emits_monthly_recurrence_with_end_date() {
    let app = recurrence_calendar_router();
    let (status, v) = get_json_with(app, "/v1.0/me/events/ev-monthly").await;
    assert_eq!(status, StatusCode::OK);
    let rec = &v["recurrence"];
    assert_eq!(rec["pattern"]["type"], "absoluteMonthly");
    assert_eq!(rec["pattern"]["dayOfMonth"], 15);
    assert_eq!(rec["pattern"]["interval"], 1);
    assert_eq!(rec["range"]["type"], "endDate");
    assert_eq!(rec["range"]["endDate"], "2026-12-15");
    assert_eq!(rec["range"]["startDate"], "2026-01-15");
}

#[tokio::test]
async fn graph_single_instance_event_omits_recurrence() {
    let app = recurrence_calendar_router();
    let (status, v) = get_json_with(app, "/v1.0/me/events/ev-single").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        v.get("recurrence").is_none(),
        "single instance leaked recurrence"
    );
}

// ── Multi-account mail routing (Stage 3) ────────────────────────────
//
// Stage 3 grows `/v1.0/users/{userId}/...` parallel routes for the
// Graph mail surface. `me` is an alias for the primary account;
// other userIds must match a declared `[[account]]`. The same
// inner handlers power both path families, scoped to the resolved
// account.

fn multi_account_graph_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn graph_me_mailfolders_scopes_to_primary() {
    let (status, v) = get_json_with(multi_account_graph_router(), "/v1.0/me/mailFolders").await;
    assert_eq!(status, StatusCode::OK);
    let folders = v["value"].as_array().unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["id"], "mbx-primary-inbox");
}

#[tokio::test]
async fn graph_users_named_account_lists_that_accounts_folders() {
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/mailFolders",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let folders = v["value"].as_array().unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["id"], "mbx-secondary-inbox");
}

#[tokio::test]
async fn graph_users_me_alias_resolves_to_primary() {
    let (status, v) =
        get_json_with(multi_account_graph_router(), "/v1.0/users/me/mailFolders").await;
    assert_eq!(status, StatusCode::OK);
    let folders = v["value"].as_array().unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["id"], "mbx-primary-inbox");
}

#[tokio::test]
async fn graph_users_unknown_account_returns_404_resource_not_found() {
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-bogus/mailFolders",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_users_messages_scope_by_account() {
    // /me/...inbox/messages: primary's email only.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/mailFolders/mbx-primary-inbox/messages",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let msgs = v["value"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["id"], "email-primary-001");

    // /users/{secondary}/...inbox/messages: secondary's email.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/mailFolders/mbx-secondary-inbox/messages",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let msgs = v["value"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["id"], "email-secondary-001");

    // Cross-account access: primary cannot resolve secondary's
    // mailbox id (folder lookup scoped to the named account).
    let (status, _) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/mailFolders/mbx-secondary-inbox/messages",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_inbox_alias_resolves_within_named_account() {
    // The well-known `inbox` alias resolves to the named account's
    // inbox, not the primary's. Both accounts declare an inbox-role
    // mailbox, so the aliased lookup picks the right one per path.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/mailFolders/inbox/messages",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let msgs = v["value"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["id"], "email-secondary-001");
}

#[tokio::test]
async fn graph_users_calendars_scope_by_account() {
    // /me/calendars sees primary; /users/{secondary}/calendars sees
    // the secondary account's calendar.
    let (status, v) = get_json_with(multi_account_graph_router(), "/v1.0/me/calendars").await;
    assert_eq!(status, StatusCode::OK);
    let cals = v["value"].as_array().unwrap();
    assert_eq!(cals.len(), 1);
    assert_eq!(cals[0]["id"], "cal-primary");

    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/calendars",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cals = v["value"].as_array().unwrap();
    assert_eq!(cals.len(), 1);
    assert_eq!(cals[0]["id"], "cal-secondary");
}

#[tokio::test]
async fn graph_users_events_scope_by_account() {
    // Primary's calendar can be listed via /me/calendars/{id}/events;
    // secondary's via /users/{secondary}/calendars/{id}/events. Cross-
    // account lookup of a sibling-account event id returns 404.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/calendars/cal-secondary/events",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let evs = v["value"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["id"], "ev-secondary-001");

    // Primary's /me/events/{event} doesn't see secondary's event.
    let (status, _) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/events/ev-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // /users/{secondary}/events/{event} does.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/events/ev-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["subject"], "Secondary review");
}

#[tokio::test]
async fn graph_users_contact_folders_scope_by_account() {
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/contactFolders",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let folders = v["value"].as_array().unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["id"], "cf-secondary");

    // /me's only folder is primary's DEFAULT folder, which real Graph
    // never lists (it is the synthetic default book), so the listing
    // is empty - and in particular carries no secondary folder.
    let (status, v) = get_json_with(multi_account_graph_router(), "/v1.0/me/contactFolders").await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["value"].as_array().unwrap().is_empty(), "{v}");
    // The default folder is still addressable by id.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/contactFolders/cf-primary",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "cf-primary");
}

#[tokio::test]
async fn graph_default_contact_routes_without_a_declared_default() {
    let app = multi_account_graph_router();
    let (status, body) = send_json(
        &app,
        "POST",
        "/v1.0/users/account-secondary/contactFolders/default/contacts",
        Some(json!({"unsupported": true})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "ResourceNotFound");

    let (status, body) = send_json(
        &app,
        "POST",
        "/v1.0/users/account-secondary/contacts",
        Some(json!({"displayName": "New Contact"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "ResourceNotFound");

    for path in [
        "/v1.0/users/account-secondary/contacts",
        "/v1.0/users/account-secondary/contacts/delta",
    ] {
        let (status, body) = get_json_with(app.clone(), path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["value"], json!([]));
        if path.ends_with("/delta") {
            assert!(body["@odata.deltaLink"].is_string());
        }
    }

    let (status, body) = send_json(
        &app,
        "POST",
        "/v1.0/users/account-secondary/contactFolders/cf-secondary/contacts",
        Some(json!({"displayName": "New Contact"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["id"], "mock-contact-3");
    assert_eq!(body["parentFolderId"], "cf-secondary");
}

#[tokio::test]
async fn graph_users_contacts_scope_by_account() {
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/contactFolders/cf-secondary/contacts",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cs = v["value"].as_array().unwrap();
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0]["id"], "contact-secondary-001");

    // Folder-agnostic single-contact lookup: /me sees primary; the
    // secondary's path sees secondary.
    let (status, _) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/contacts/contact-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/contacts/contact-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["displayName"], "Bob (secondary)");
}

#[tokio::test]
async fn graph_users_category_writes_log_the_addressed_path() {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let log = saehrimnir::request_log::RequestLog::default();
    let app = graph::router(
        graph::AppState::for_test(SharedHandles::for_test(fix)).with_request_log(log.clone()),
    );
    let collection = "/v1.0/users/account%2Dsecondary/outlook/masterCategories";
    let (status, created) = send_json(
        &app,
        "POST",
        &format!("{collection}?unused=true"),
        Some(json!({"displayName": "New"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let member = format!("{collection}/{}", created["id"].as_str().unwrap());
    let (status, _) = send_json(&app, "PATCH", &member, Some(json!({"color": "preset5"}))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(&app, "DELETE", &member, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let entries = log.snapshot();
    for (command, detail_key) in [
        (format!("POST {collection}"), "body"),
        (format!("PATCH {member}"), "body"),
        (format!("DELETE {member}"), "id"),
    ] {
        assert!(
            entries
                .iter()
                .any(|e| e.command == command && !e.detail[detail_key].is_null()),
            "missing mutation row for {command}"
        );
    }
}

#[tokio::test]
async fn graph_users_categories_scope_by_account() {
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/outlook/masterCategories",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cats = v["value"].as_array().unwrap();
    assert_eq!(cats.len(), 1);
    assert_eq!(cats[0]["id"], "cat-secondary-urgent");

    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/outlook/masterCategories",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cats = v["value"].as_array().unwrap();
    assert_eq!(cats.len(), 1);
    assert_eq!(cats[0]["id"], "cat-primary-work");
}

#[tokio::test]
async fn graph_users_unknown_for_each_resource_family_returns_404() {
    for path in [
        "/v1.0/users/account-bogus/calendars",
        "/v1.0/users/account-bogus/contactFolders",
        "/v1.0/users/account-bogus/outlook/masterCategories",
    ] {
        let (status, v) = get_json_with(multi_account_graph_router(), path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "expected 404 for {path}");
        assert_eq!(v["error"]["code"], "ResourceNotFound", "for {path}");
    }
}

// ── Shared-mailbox per-message twins on /users/{id} ─────────────────
//
// The collection reads above cover folder / calendar / contact
// scoping. These pin the per-message treatments the A5 shared-mailbox
// mail-sync harness leans on - single-message GET, `$value`, `$batch`
// sub-requests, and calendarView - on the `/users/{id}` prefix, and
// assert cross-account isolation through each.

#[tokio::test]
async fn graph_users_single_message_scopes_by_account() {
    // /users/{secondary}/messages/{id} hydrates the secondary's mail.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/messages/email-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "email-secondary-001");
    assert_eq!(v["subject"], "Hello secondary");
    assert_eq!(
        v["from"]["emailAddress"]["address"],
        "elsewhere@example.com"
    );

    // Primary's /me can't reach the secondary's message id.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/messages/email-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ErrorItemNotFound");

    // Unknown user 404s ResourceNotFound (not ErrorItemNotFound).
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-bogus/messages/email-secondary-001",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_users_message_value_twin_returns_rfc822() {
    let (status, bytes, _) = get_raw(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/messages/email-secondary-001/$value",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(bytes).unwrap();
    assert!(body.contains("Subject: Hello secondary"), "got: {body}");
    assert!(
        body.contains("elsewhere@example.com"),
        "from missing: {body}"
    );
    assert!(body.contains("Secondary account inbox email."));

    // Cross-account: /me can't assemble the secondary's bytes.
    let (status, _, _) = get_raw(
        multi_account_graph_router(),
        "/v1.0/me/messages/email-secondary-001/$value",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn graph_users_batch_subrequests_scope_by_account() {
    // A single $batch mixing a /users/{secondary} sub-request (hits)
    // with a cross-account /me sub-request for the same id (misses).
    let body = json!({
        "requests": [
            { "id": "1", "method": "GET",
              "url": "/users/account-secondary/messages/email-secondary-001" },
            { "id": "2", "method": "GET",
              "url": "/me/messages/email-secondary-001" },
        ]
    });
    let resp = multi_account_graph_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/$batch")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();

    // Secondary-prefixed sub-request hydrates the message.
    let r1 = by_id("1");
    assert_eq!(r1["status"], 200);
    assert_eq!(r1["body"]["id"], "email-secondary-001");
    assert_eq!(r1["body"]["subject"], "Hello secondary");

    // /me sub-request for the same id misses per-item (primary scope).
    let r2 = by_id("2");
    assert_eq!(r2["status"], 404);
    assert_eq!(r2["body"]["error"]["code"], "ErrorItemNotFound");
}

/// Real Graph takes the object id or the userPrincipalName in
/// `users/{user}`; every shape resolves through one resolver: the routed
/// twins, `$batch` sub-request URLs, and a subscription resource.
#[tokio::test]
async fn graph_users_segment_accepts_the_account_name() {
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/Secondary@Example.com/mailFolders",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["value"][0]["id"], "mbx-secondary-inbox");

    let (status, v) = send_json(
        &multi_account_graph_router(),
        "POST",
        "/v1.0/$batch",
        Some(json!({"requests": [{ "id": "1", "method": "GET",
            "url": "/users/secondary%40example.com/messages/email-secondary-001" }]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["responses"][0]["status"], 200, "{v}");
    assert_eq!(v["responses"][0]["body"]["id"], "email-secondary-001");

    let handles = SharedHandles::for_test(
        fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap(),
    );
    let state = graph::AppState::for_test(handles);
    let push = state.shared.push.clone();
    let app = graph::router(state);
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/subscriptions",
        Some(
            json!({"resource": "users/secondary@example.com/mailFolders('inbox')/messages",
               "changeType": "created", "notificationUrl": "http://127.0.0.1:1/hook"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    let subs = push.graph_subscriptions();
    assert_eq!(subs[0]["account_id"], "account-secondary", "{subs:?}");

    // An unknown user is a 404, not a subscription silently bound to
    // the bearer's own account.
    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/subscriptions",
        Some(json!({"resource": "users/nobody@example.com/messages",
               "changeType": "created", "notificationUrl": "http://127.0.0.1:1/hook"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "ResourceNotFound");
    assert_eq!(push.graph_subscriptions().len(), 1);
}

#[tokio::test]
async fn graph_users_calendar_view_twin_scopes_by_account() {
    // Range read of the secondary's calendar via the /users/{id} twin.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/calendars/cal-secondary/calendarView\
         ?startDateTime=2026-02-01T00:00:00Z&endDateTime=2026-02-28T00:00:00Z",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let evs = v["value"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["id"], "ev-secondary-001");
    assert_eq!(evs[0]["subject"], "Secondary review");

    // The calendarView/delta twin walks the same account-scoped set.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        &format!(
            "/v1.0/users/account-secondary/calendars/cal-secondary/calendarView/delta?{CAL_WINDOW}"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let evs = v["value"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["id"], "ev-secondary-001");

    // Cross-account: primary's /me can't resolve the secondary calendar.
    let (status, _) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/calendars/cal-secondary/calendarView\
         ?startDateTime=2026-02-01T00:00:00Z&endDateTime=2026-02-28T00:00:00Z",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Graph groups ────────────────────────────────────────────────────

#[tokio::test]
async fn graph_groups_lists_every_declared_group() {
    let (status, v) = get_json_with(multi_account_graph_router(), "/v1.0/groups").await;
    assert_eq!(status, StatusCode::OK);
    let groups = v["value"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    let by_id: std::collections::HashMap<&str, &Value> = groups
        .iter()
        .map(|g| (g["id"].as_str().unwrap(), g))
        .collect();
    let eng = by_id["grp-eng"];
    assert_eq!(eng["displayName"], "Engineering");
    assert_eq!(eng["mail"], "engineering@example.com");
    assert_eq!(eng["mailEnabled"], true);
    assert_eq!(eng["securityEnabled"], true);
    // The members list is NOT inlined on `/groups` - clients call
    // `/groups/{id}/members` to expand. Real Graph behaves the same.
    assert!(eng.get("members").is_none());
}

#[tokio::test]
async fn graph_groups_single_returns_resource_or_404() {
    let (status, v) = get_json_with(multi_account_graph_router(), "/v1.0/groups/grp-leads").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "grp-leads");

    let (status, v) = get_json_with(multi_account_graph_router(), "/v1.0/groups/grp-bogus").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_group_members_projects_accounts_as_users() {
    let (status, v) =
        get_json_with(multi_account_graph_router(), "/v1.0/groups/grp-eng/members").await;
    assert_eq!(status, StatusCode::OK);
    let members = v["value"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    let ids: Vec<&str> = members.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"account-primary"));
    assert!(ids.contains(&"account-secondary"));
    // Each member is projected as a #microsoft.graph.user with
    // mail / userPrincipalName populated from account.name.
    let primary = members
        .iter()
        .find(|m| m["id"] == "account-primary")
        .unwrap();
    assert_eq!(primary["@odata.type"], "#microsoft.graph.user");
    assert_eq!(primary["mail"], "primary@example.com");
    assert_eq!(primary["userPrincipalName"], "primary@example.com");
}

#[tokio::test]
async fn graph_me_memberof_scopes_by_bearer_token() {
    // No bearer -> primary; primary is in both groups.
    let (_, v) = get_json_with(multi_account_graph_router(), "/v1.0/me/memberOf").await;
    let groups = v["value"].as_array().unwrap();
    let ids: Vec<&str> = groups.iter().map(|g| g["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"grp-eng"));
    assert!(ids.contains(&"grp-leads"));
    assert_eq!(groups.len(), 2);
}

#[tokio::test]
async fn graph_users_memberof_scopes_by_account() {
    // Secondary is only in grp-eng (Engineering), not Leadership.
    let (_, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/memberOf",
    )
    .await;
    let groups = v["value"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["id"], "grp-eng");

    // Unknown user 404s.
    let (status, _) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-bogus/memberOf",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // `me` resolves to primary on the users/{} path too.
    let (_, v) = get_json_with(multi_account_graph_router(), "/v1.0/users/me/memberOf").await;
    let groups = v["value"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
}

#[tokio::test]
async fn graph_group_transitive_members_mirrors_direct_members() {
    // No nested groups in v0, so transitiveMembers == members.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/groups/grp-eng/transitiveMembers",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let members = v["value"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    let ids: Vec<&str> = members.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"account-primary"));
    assert!(ids.contains(&"account-secondary"));

    // The microsoft.graph.user type-cast is all-pass in v0 (every
    // member is user-typed); same result set.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/groups/grp-eng/transitiveMembers/microsoft.graph.user",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let members = v["value"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["@odata.type"], "#microsoft.graph.user");

    // Unknown group still 404s through the transitive twin.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/groups/grp-bogus/transitiveMembers",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ResourceNotFound");
}

#[tokio::test]
async fn graph_memberof_group_type_cast_mirrors_plain_memberof() {
    // /me/memberOf/microsoft.graph.group == /me/memberOf in v0.
    let (status, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/me/memberOf/microsoft.graph.group",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let groups = v["value"].as_array().unwrap();
    assert_eq!(groups.len(), 2);

    // Path-resolved twin scopes by account and honours the cast.
    let (_, v) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-secondary/memberOf/microsoft.graph.group",
    )
    .await;
    let groups = v["value"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["id"], "grp-eng");

    // Unknown user 404s through the type-cast twin.
    let (status, _) = get_json_with(
        multi_account_graph_router(),
        "/v1.0/users/account-bogus/memberOf/microsoft.graph.group",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Calendar recurrence writes ──────────────────────────────────────

#[tokio::test]
async fn graph_timed_writes_compare_resolved_instants_after_merging() {
    let app = calendar_router();
    let path = "/v1.0/me/events/ev-001";
    let (_, before) = get_json_with(app.clone(), path).await;
    let start = json!({"dateTime": "2026-01-15T09:00:00Z"});
    let early = json!({"dateTime": "2026-01-15T09:59:59", "timeZone": "Europe/Oslo"});
    for (method, uri, body) in [
        (
            "POST",
            "/v1.0/me/calendar/events",
            json!({"start": start, "end": early}),
        ),
        ("PATCH", path, json!({"subject": "Lost", "end": early})),
        (
            "PATCH",
            path,
            json!({"start": {"dateTime": "2026-01-15T09:15:00.001Z"}}),
        ),
    ] {
        let (status, v) = send_json(&app, method, uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"]["code"], "ErrorInvalidRequest");
    }
    let (_, after) = get_json_with(app.clone(), path).await;
    assert_eq!(after, before);

    let (status, v) = send_json(
        &app,
        "POST",
        "/v1.0/me/calendar/events",
        Some(json!({
            "start": start, "end": {"dateTime": "2026-01-15T10:00:00+01:00"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["start"], v["end"]);
    assert_eq!(v["id"], "mock-event-3");
}

async fn assert_event_writes_refused(field: &str, values: Vec<Value>) {
    let app = calendar_router();
    let path = "/v1.0/me/events/ev-001";
    let (_, before) = get_json_with(app.clone(), path).await;
    let valid = json!({
        "subject": "Replacement",
        "start": {"dateTime": "2026-01-15T09:00:00Z"},
        "end": {"dateTime": "2026-01-15T09:15:00Z"}
    });
    for value in values {
        let mut body = valid.clone();
        body[field] = value;
        for (method, uri) in [("POST", "/v1.0/me/calendar/events"), ("PATCH", path)] {
            let (status, v) = send_json(&app, method, uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {body}: {v}");
            assert_eq!(v["error"]["code"], "BadRequest", "{method} {body}: {v}");
        }
    }
    let (_, after) = get_json_with(app.clone(), path).await;
    assert_eq!(after, before);
    let (status, created) = send_json(&app, "POST", "/v1.0/me/calendar/events", Some(valid)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["id"], "mock-event-3");
}

#[tokio::test]
async fn graph_attendees_refuse_the_whole_write_on_a_bad_row() {
    let good = json!({"emailAddress":{"address":"bob@example.com"}});
    let mut cases = vec![Value::Null, good.clone()];
    for bad in [
        json!(null),
        json!({}),
        json!({"emailAddress":{"address":42}}),
        json!({"emailAddress":{"address":"not a mailbox"}}),
        json!({"emailAddress":{"address":"a@example.com", "name":5}}),
        json!({"emailAddress":{"address":"a@example.com"}, "type":"guest"}),
        json!({"emailAddress":{"address":"a@example.com"}, "status":{"response":"maybe"}}),
    ] {
        cases.push(json!([good, bad]));
    }
    assert_event_writes_refused("attendees", cases).await;

    let app = calendar_router();
    let (status, v) = send_json(
        &app,
        "PATCH",
        "/v1.0/me/events/ev-001",
        Some(json!({"attendees":[]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["attendees"], json!([]));
    assert_eq!(
        v["organizer"]["emailAddress"]["address"],
        "alice@example.com"
    );
}

#[tokio::test]
async fn graph_invalid_attendee_cannot_create_an_exception() {
    let app = recurrence_calendar_router();
    let path = "/v1.0/me/events/ev-weekly_20260119T090000Z";
    let (_, before) = get_json_with(app.clone(), path).await;
    assert_eq!(before["type"], "occurrence");
    let body = json!({
        "subject":"Changed",
        "attendees":[{"emailAddress":{"address":"bob@example.com"}}, {}]
    });
    let (status, v) = send_json(&app, "PATCH", path, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("attendees[1]")
    );
    let (_, after) = get_json_with(app, path).await;
    assert_eq!(after, before);
}

#[tokio::test]
async fn graph_recurrence_defaults_only_omitted_fields() {
    let mut cases = vec![json!({"pattern":{"type":"daily"}, "range":{"type":"numbered"}})];
    for n in [
        json!(null),
        json!(0),
        json!(-1),
        json!(1.5),
        json!("2"),
        json!(4294967296_u64),
    ] {
        cases.push(json!({
            "pattern":{"type":"daily"}, "range":{"type":"numbered", "numberOfOccurrences":n}
        }));
        cases.push(json!({"pattern":{"type":"daily", "interval":n}, "range":{}}));
    }
    for pattern in [
        json!({"type":"weekly","daysOfWeek":"thursday"}),
        json!({"type":"weekly","daysOfWeek":null}),
        json!({"type":"absoluteMonthly","dayOfMonth":"15"}),
        json!({"type":"absoluteMonthly","dayOfMonth":-1}),
        json!({"type":"absoluteMonthly","dayOfMonth":32}),
        json!({"type":"absoluteYearly","dayOfMonth":256}),
        json!({"type":"absoluteYearly","month":null}),
        json!({"type":"absoluteYearly","month":13}),
        json!({"type":"absoluteYearly","month":0}),
    ] {
        cases.push(json!({"pattern":pattern, "range":{}}));
    }
    for range in [
        json!({"type":null}),
        json!({"type":1}),
        json!({"startDate":"2026-02-30"}),
        json!({"recurrenceTimeZone":null}),
    ] {
        cases.push(json!({"pattern":{"type":"daily"}, "range":range}));
    }
    assert_event_writes_refused("recurrence", cases).await;
}

#[tokio::test]
async fn graph_absolute_yearly_defaults_to_the_local_month() {
    let app = calendar_router();
    let (status, event) = send_json(
        &app,
        "POST",
        "/v1.0/me/calendar/events",
        Some(json!({
            "start":{"dateTime":"2026-04-01T00:00:00","timeZone":"Europe/Oslo"},
            "end":{"dateTime":"2026-04-01T01:00:00","timeZone":"Europe/Oslo"},
            "recurrence":{"pattern":{"type":"absoluteYearly","dayOfMonth":1}, "range":{}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{event}");
    assert_eq!(
        event["recurrence"]["pattern"],
        json!({
            "type":"absoluteYearly","month":4,"dayOfMonth":1,"interval":1
        })
    );
    assert_eq!(event["recurrence"]["range"]["type"], "noEnd");
    let (_, view) = get_json_with(app,
        "/v1.0/me/calendars/cal-work/calendarView?startDateTime=2026-03-01T00:00:00Z&endDateTime=2027-05-01T00:00:00Z"
    ).await;
    assert_eq!(view["value"].as_array().unwrap().len(), 2, "{view}");
}

#[tokio::test]
async fn graph_create_event_with_weekly_recurrence_round_trips() {
    let app = recurrence_calendar_router();
    let body = json!({
        "subject": "Weekly graph sync",
        "start": { "dateTime": "2026-03-02T10:00:00Z", "timeZone": "UTC" },
        "end":   { "dateTime": "2026-03-02T10:30:00Z", "timeZone": "UTC" },
        "recurrence": {
            "pattern": {
                "type": "weekly",
                "interval": 1,
                "daysOfWeek": ["monday", "wednesday"]
            },
            "range": {
                "type": "numbered",
                "startDate": "2026-03-02",
                "numberOfOccurrences": 8
            }
        }
    });
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = v["id"].as_str().unwrap().to_string();
    // Follow-up GET: the server's read-side translator should
    // reconstruct an equivalent pattern/range.
    let (status, v) = get_json_with(app, &format!("/v1.0/me/events/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    let rec = &v["recurrence"];
    assert_eq!(rec["pattern"]["type"], "weekly");
    assert_eq!(rec["pattern"]["daysOfWeek"], json!(["monday", "wednesday"]));
    assert_eq!(rec["range"]["type"], "numbered");
    assert_eq!(rec["range"]["numberOfOccurrences"], 8);
}

#[tokio::test]
async fn graph_create_event_with_absolute_monthly_recurrence() {
    let app = recurrence_calendar_router();
    let body = json!({
        "subject": "Monthly review",
        "start": { "dateTime": "2026-03-15T17:00:00Z", "timeZone": "UTC" },
        "end":   { "dateTime": "2026-03-15T18:00:00Z", "timeZone": "UTC" },
        "recurrence": {
            "pattern": { "type": "absoluteMonthly", "interval": 1, "dayOfMonth": 15 },
            "range": { "type": "endDate", "startDate": "2026-03-15", "endDate": "2026-12-15" }
        }
    });
    let (status, v) = json_request(
        app.clone(),
        "POST",
        "/v1.0/me/calendars/cal-work/events",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = v["id"].as_str().unwrap().to_string();
    let (_, v) = get_json_with(app, &format!("/v1.0/me/events/{id}")).await;
    let rec = &v["recurrence"];
    assert_eq!(rec["pattern"]["type"], "absoluteMonthly");
    assert_eq!(rec["pattern"]["dayOfMonth"], 15);
    assert_eq!(rec["range"]["type"], "endDate");
    assert_eq!(rec["range"]["endDate"], "2026-12-15");
}

#[tokio::test]
async fn graph_patch_recurrence_clears_with_null() {
    let app = recurrence_calendar_router();
    // ev-weekly already has recurrence; PATCH null clears it.
    let body = json!({ "recurrence": null });
    let (status, _) = json_request(
        app.clone(),
        "PATCH",
        "/v1.0/me/events/ev-weekly",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = get_json_with(app, "/v1.0/me/events/ev-weekly").await;
    assert!(
        v.get("recurrence").is_none(),
        "expected recurrence cleared: {v}"
    );
}

/// Graph container CRUD over HTTP: a parent
/// and a child folder are created top-level, the child is MOVED under
/// the parent, and the reparent must surface in a follow-up read. The
/// gate enumerates folders the way a Graph
/// account does - the flat `/mailFolders` for top-level folders, then a
/// recursive walk into each folder's `/childFolders` - so the moved
/// (now-nested) child is read back through the parent's `childFolders`,
/// not the top-level list. The existing folder-CRUD test only checks the
/// move *response*, never the list readback the gate asserts on.
#[tokio::test]
async fn folder_move_reparent_round_trips_through_list() {
    let app = router_with_deleted_items();

    let (status, parent) = send_json(
        &app,
        "POST",
        "/v1.0/me/mailFolders",
        Some(json!({ "displayName": "HarnessParent" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let parent_id = parent["id"].as_str().unwrap().to_string();
    assert_eq!(parent["parentFolderId"], Value::Null);

    let (status, child) = send_json(
        &app,
        "POST",
        "/v1.0/me/mailFolders",
        Some(json!({ "displayName": "HarnessChild" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let child_id = child["id"].as_str().unwrap().to_string();

    // Before the move the child is a top-level folder.
    let top_level_ids = |v: &Value| -> Vec<String> {
        v["value"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["id"].as_str().map(str::to_string))
            .collect()
    };
    let (_, list) = get_json_with(app.clone(), "/v1.0/me/mailFolders").await;
    assert!(
        top_level_ids(&list).contains(&child_id),
        "child should start top-level"
    );

    // Move the child under the parent.
    let (status, _) = send_json(
        &app,
        "POST",
        &format!("/v1.0/me/mailFolders/{child_id}/move"),
        Some(json!({ "destinationId": parent_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The reparent surfaces through the parent's childFolders (a
    // recursive enumeration), and the child leaves the top-level list.
    let find_child = |v: &Value| -> Option<Value> {
        v["value"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == json!(child_id))
            .cloned()
    };
    let (_, list) = get_json_with(app.clone(), "/v1.0/me/mailFolders").await;
    assert!(
        !top_level_ids(&list).contains(&child_id),
        "moved child still listed at top level"
    );
    let (status, children) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/mailFolders/{parent_id}/childFolders"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed =
        find_child(&children).expect("child folder missing from parent's childFolders after move");
    assert_eq!(
        listed["parentFolderId"], parent_id,
        "child folder did not reparent on the server after move"
    );

    // Rename is reflected too (still nested under the parent).
    let (status, _) = send_json(
        &app,
        "PATCH",
        &format!("/v1.0/me/mailFolders/{child_id}"),
        Some(json!({ "displayName": "HarnessRenamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, children) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/mailFolders/{parent_id}/childFolders"),
    )
    .await;
    let listed = find_child(&children).expect("renamed child folder missing from childFolders");
    assert_eq!(listed["displayName"], "HarnessRenamed");
    assert_eq!(
        listed["parentFolderId"], parent_id,
        "rename dropped the parent"
    );

    // Delete both; neither appears in the top-level list. (A plain DELETE moves a
    // folder to Deleted Items.)
    let (status, _) = send_json(
        &app,
        "DELETE",
        &format!("/v1.0/me/mailFolders/{child_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send_json(
        &app,
        "DELETE",
        &format!("/v1.0/me/mailFolders/{parent_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let app_for_trash = app.clone();
    let (_, list) = get_json_with(app, "/v1.0/me/mailFolders").await;
    let ids: Vec<&str> = list["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&child_id.as_str()),
        "deleted child still listed"
    );
    assert!(
        !ids.contains(&parent_id.as_str()),
        "deleted parent still listed"
    );
    // A plain DELETE is recoverable: both now sit under Deleted Items,
    // where a recursive walk still finds them.
    let (_, trash) =
        get_json_with(app_for_trash, "/v1.0/me/mailFolders/mbx-trash/childFolders").await;
    let in_trash: Vec<&str> = trash["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(in_trash.contains(&child_id.as_str()), "{trash}");
    assert!(in_trash.contains(&parent_id.as_str()), "{trash}");
}

// ── Message reactions (singleValueExtendedProperties) ────────────────

fn reactions_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-reactions.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

/// The GUID-qualified property ids real Graph uses for Exchange
/// reactions. Spelled out literally here rather than pulled from a
/// crate constant: the point of the assertion is that a consumer
/// filtering on the *real* id matches what the mock serves, so the
/// test must not share a typo with the implementation.
const OWNER_REACTION_TYPE_ID: &str =
    "String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name OwnerReactionType";
const REACTIONS_COUNT_ID: &str =
    "Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name ReactionsCount";

/// The `$expand` clause the consumer sends, percent-encoded for the
/// request line. Mirrors a client's shape: `attachments(...)` first,
/// then `singleValueExtendedProperties($filter=id eq '..' or id eq
/// '..')` - both carrying commas / `=` inside their options.
fn reactions_expand_query() -> String {
    let clause = format!(
        "attachments($select=id,name,contentType),\
         singleValueExtendedProperties($filter=id eq '{OWNER_REACTION_TYPE_ID}' \
         or id eq '{REACTIONS_COUNT_ID}')"
    );
    format!("$expand={}", pct_encode(&clause))
}

/// Minimal percent-encoder for the characters a URI query cannot carry
/// literally (space / braces / quotes). Everything else passes through.
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '{' => out.push_str("%7B"),
            '}' => out.push_str("%7D"),
            '\'' => out.push_str("%27"),
            _ => out.push(c),
        }
    }
    out
}

/// Pull the `singleValueExtendedProperties` entry with the given id out
/// of a projected message. `None` when the property is absent.
fn svep<'a>(msg: &'a Value, id: &str) -> Option<&'a Value> {
    msg["singleValueExtendedProperties"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == id)
}

#[tokio::test]
async fn graph_reaction_patch_refuses_the_whole_message_update() {
    let app = reactions_router();
    let batch_path = "/me/messages/email-001";
    let path = format!("/v1.0{batch_path}");
    let expanded = format!("{path}?{}", reactions_expand_query());
    let (status, before) = get_json_with(app.clone(), &expanded).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["isRead"], true);
    let etag = before["@odata.etag"].as_str().unwrap();

    let patch = |id, value| {
        json!({
            "isRead": false,
            "singleValueExtendedProperties": [{ "id": id, "value": value }],
        })
    };
    let owner = patch(OWNER_REACTION_TYPE_ID, "heart");
    let count = patch(REACTIONS_COUNT_ID, "4");
    let (status, batch) = post_batch(
        app.clone(),
        &json!({ "requests": [
            { "id": "owner", "method": "PATCH", "url": batch_path,
              "headers": { "If-Match": etag }, "body": owner },
            { "id": "count", "method": "PATCH", "url": batch_path,
              "headers": { "If-Match": "*" }, "body": count },
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let responses = batch["responses"].as_array().unwrap();
    for (request_id, property_id) in [
        ("owner", OWNER_REACTION_TYPE_ID),
        ("count", REACTIONS_COUNT_ID),
    ] {
        let response = responses.iter().find(|r| r["id"] == request_id).unwrap();
        assert_eq!(response["status"], 400, "{batch}");
        let error = &response["body"]["error"];
        assert_eq!(error["code"], "ErrorInvalidRequest");
        assert!(error["message"].as_str().unwrap().contains(property_id));
    }
    assert_eq!(
        get_json_with(app.clone(), &expanded).await,
        (StatusCode::OK, before.clone())
    );

    let (status, direct) =
        send_json_with_headers(&app, "PATCH", &path, Some(owner), &[("If-Match", etag)]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{direct}");
    assert_eq!(direct["error"]["code"], "ErrorInvalidRequest");
    assert_eq!(
        get_json_with(app, &expanded).await,
        (StatusCode::OK, before)
    );
}

const LAST_VERB_ID: &str = "Integer 0x1081";

#[tokio::test]
async fn graph_last_verb_is_one_property_across_direct_and_batch_patches() {
    let app = reactions_router();
    let batch_path = "/me/messages/email-001";
    let path = format!("/v1.0{batch_path}");
    let nested = format!("{path}/singleValueExtendedProperties");
    let expanded = format!(
        "{path}?$expand={}",
        enc("singleValueExtendedProperties($filter=id eq 'Integer 0x1081')")
    );
    let (_, before) = get_json_with(app.clone(), &expanded).await;
    let etag = before["@odata.etag"].as_str().unwrap();
    assert!(svep(&before, LAST_VERB_ID).is_none());
    let patch = |value| {
        json!({
            "singleValueExtendedProperties": [{"id": LAST_VERB_ID, "value": value}]
        })
    };

    let (status, replied) = send_json_with_headers(
        &app,
        "PATCH",
        &path,
        Some(patch("102")),
        &[("If-Match", etag)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replied}");
    assert_ne!(replied["@odata.etag"], etag);
    let (_, expanded_reply) = get_json_with(app.clone(), &expanded).await;
    assert_eq!(svep(&expanded_reply, LAST_VERB_ID).unwrap()["value"], "102");

    let (status, batch) = post_batch(
        app.clone(),
        &json!({"requests": [
            {"id": "forward", "method": "PATCH", "url": batch_path,
             "headers": {"If-Match": replied["@odata.etag"]}, "body": patch("104")},
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(batch["responses"][0]["status"], 200, "{batch}");
    let (status, props) = get_json_with(app.clone(), &nested).await;
    assert_eq!(status, StatusCode::OK);
    let verbs: Vec<_> = props["value"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["id"] == LAST_VERB_ID)
        .collect();
    assert_eq!(verbs, [&json!({"id": LAST_VERB_ID, "value": "104"})]);

    let (_, forwarded) = get_json_with(app.clone(), &expanded).await;
    for (pairs, code) in [
        (
            json!([{"id": LAST_VERB_ID, "value": "2147483648"}]),
            "ErrorInvalidRequest",
        ),
        (
            json!([{"id": LAST_VERB_ID, "value": 102}]),
            "ErrorInvalidRequest",
        ),
        (
            json!([{"id": LAST_VERB_ID, "value": "102"}, {"id": "integer 0X1081", "value": "103"}]),
            "ErrorInvalidRequest",
        ),
    ] {
        let (status, error) = send_json(
            &app,
            "PATCH",
            &path,
            Some(json!({
                "isRead": false, "singleValueExtendedProperties": pairs,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"]["code"], code);
    }
    assert_eq!(
        get_json_with(app.clone(), &expanded).await,
        (StatusCode::OK, forwarded.clone())
    );

    let (status, batch) = post_batch(
        app.clone(),
        &json!({"requests": [{
            "id": "malformed", "method": "PATCH", "url": "/me/messages/email-001",
            "body": {"isRead": false, "singleValueExtendedProperties": {}}
        }]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(batch["responses"][0]["status"], 400);
    assert_eq!(
        batch["responses"][0]["body"]["error"]["code"],
        "ErrorInvalidRequest"
    );
    assert_eq!(
        get_json_with(app.clone(), &expanded).await,
        (StatusCode::OK, forwarded)
    );

    let clear = format!("{nested}/{}", enc(LAST_VERB_ID));
    let (status, _) = send_json(&app, "DELETE", &clear, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, cleared) = get_json_with(app, &expanded).await;
    assert!(svep(&cleared, LAST_VERB_ID).is_none());
}

#[tokio::test]
async fn graph_reaction_search_reads_canonical_values_and_draft_create_refuses_them() {
    let app = reactions_router();
    let collection = "/v1.0/me/messages";
    for (id, value) in [(OWNER_REACTION_TYPE_ID, "like"), (REACTIONS_COUNT_ID, "3")] {
        let filter = enc(&format!(
            "singleValueExtendedProperties/any(ep:ep/id eq '{id}' and ep/value eq '{value}')"
        ));
        let lookup = format!("{collection}?$filter={filter}");
        let (status, found) = get_json_with(app.clone(), &lookup).await;
        assert_eq!(status, StatusCode::OK);
        let [message] = found["value"].as_array().unwrap().as_slice() else {
            panic!("expected only the fixture reaction: {found}");
        };
        assert_eq!(message["id"], "email-001");

        let (status, error) = send_json(
            &app,
            "POST",
            collection,
            Some(json!({
                "subject": "refused reaction draft",
                "singleValueExtendedProperties": [{"id": id, "value": value}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"]["code"], "ErrorInvalidRequest");

        let path = format!(
            "{collection}/email-001/singleValueExtendedProperties/{}",
            enc(id)
        );
        let (status, _) = send_json(&app, "DELETE", &path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, found) = get_json_with(app.clone(), &lookup).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(found["value"], json!([]));
    }
}

#[tokio::test]
async fn graph_reactions_expand_serves_both_extended_properties() {
    let q = reactions_expand_query();

    // Owner reacted and others did: both properties present.
    let (status, v) = get_json_with(
        reactions_router(),
        &format!("/v1.0/me/messages/email-001?{q}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        svep(&v, OWNER_REACTION_TYPE_ID).unwrap()["value"],
        "like",
        "owner reaction type: {v}"
    );
    // Graph types `value` as a string even for an Integer-typed MAPI
    // property, so the count arrives quoted.
    assert_eq!(svep(&v, REACTIONS_COUNT_ID).unwrap()["value"], "3");

    // Others reacted but the owner did not: count only. The owner-type
    // property is absent, NOT present with an empty value.
    let (status, v) = get_json_with(
        reactions_router(),
        &format!("/v1.0/me/messages/email-002?{q}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        svep(&v, OWNER_REACTION_TYPE_ID).is_none(),
        "owner type must be absent, not empty: {v}"
    );
    assert_eq!(svep(&v, REACTIONS_COUNT_ID).unwrap()["value"], "2");

    // Nobody reacted: the array is empty even though the $expand
    // selected both properties.
    let (status, v) = get_json_with(
        reactions_router(),
        &format!("/v1.0/me/messages/email-003?{q}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["singleValueExtendedProperties"],
        json!([]),
        "no reaction staged: {v}"
    );

    // The sibling attachments expand in the same clause still parses:
    // the paren-aware split must not shred it.
    assert!(v["attachments"].is_array());
}

#[tokio::test]
async fn graph_reactions_absent_without_expand() {
    // No $expand: the key is still present (consumers read it
    // unconditionally) but empty, even for a message that has both
    // properties staged.
    let (status, v) = get_json_with(reactions_router(), "/v1.0/me/messages/email-001").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["singleValueExtendedProperties"], json!([]));

    // An $expand that names only attachments does not leak reactions.
    let (status, v) = get_json_with(
        reactions_router(),
        "/v1.0/me/messages/email-001?$expand=attachments($select=id,name)",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["singleValueExtendedProperties"], json!([]));
}

#[tokio::test]
async fn graph_reactions_filter_selects_one_property() {
    // A $filter naming only the count gets only the count back, even
    // though the message also carries an owner reaction type.
    let clause = format!("singleValueExtendedProperties($filter=id eq '{REACTIONS_COUNT_ID}')");
    let (status, v) = get_json_with(
        reactions_router(),
        &format!(
            "/v1.0/me/messages/email-001?$expand={}",
            pct_encode(&clause)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let props = v["singleValueExtendedProperties"].as_array().unwrap();
    assert_eq!(props.len(), 1, "only the count was selected: {v}");
    assert_eq!(props[0]["id"], REACTIONS_COUNT_ID);

    // An unfiltered expand means "every extended property on the item".
    let (status, v) = get_json_with(
        reactions_router(),
        "/v1.0/me/messages/email-001?$expand=singleValueExtendedProperties",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["singleValueExtendedProperties"].as_array().unwrap().len(),
        2
    );
}

#[tokio::test]
async fn graph_batch_reads_reactions_per_message() {
    // The shape the consumer actually drives: a chunked $batch of
    // per-message extended-property reads.
    let q = reactions_expand_query();
    let body = json!({
        "requests": [
            { "id": "1", "method": "GET", "url": format!("/me/messages/email-001?{q}") },
            { "id": "2", "method": "GET", "url": format!("/me/messages/email-002?{q}") },
            { "id": "3", "method": "GET", "url": format!("/me/messages/email-003?{q}") },
        ]
    });
    let resp = reactions_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/$batch")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();

    let r1 = &by_id("1")["body"];
    assert_eq!(svep(r1, OWNER_REACTION_TYPE_ID).unwrap()["value"], "like");
    assert_eq!(svep(r1, REACTIONS_COUNT_ID).unwrap()["value"], "3");

    let r2 = &by_id("2")["body"];
    assert!(svep(r2, OWNER_REACTION_TYPE_ID).is_none());
    assert_eq!(svep(r2, REACTIONS_COUNT_ID).unwrap()["value"], "2");

    // Cleared / never-set message: empty array, not a missing key and
    // not an entry with an empty value.
    let r3 = &by_id("3")["body"];
    assert_eq!(r3["singleValueExtendedProperties"], json!([]));
}

/// The `$filter` the consumer sends on the nested-collection read,
/// un-encoded (it rides a `$batch` sub-request URL, which is a JSON
/// string, not a request line).
fn reactions_collection_query() -> String {
    format!("$filter=id eq '{OWNER_REACTION_TYPE_ID}' or id eq '{REACTIONS_COUNT_ID}'")
}

/// Pull an entry out of a nested-collection extended-property read
/// (`{ "value": [ { id, value } ] }`), as opposed to the `$expand`
/// projection [`svep`] reads.
fn collection_prop<'a>(body: &'a Value, id: &str) -> Option<&'a Value> {
    body["value"].as_array()?.iter().find(|p| p["id"] == id)
}

/// The read the consumer's reaction refresh ACTUALLY issues: per-message
/// `$batch` GETs on the nested `singleValueExtendedProperties`
/// collection, not an `$expand` on the message. Every item must be 200,
/// including the message with no reaction staged - the consumer routes
/// any non-2xx into its failed lane, where a transient error is
/// indistinguishable from a real answer and the cached reaction is
/// stranded rather than updated.
#[tokio::test]
async fn graph_batch_reads_reactions_from_the_nested_property_collection() {
    let q = reactions_collection_query();
    let body = json!({
        "requests": [
            { "id": "0", "method": "GET",
              "url": format!("/me/messages/email-001/singleValueExtendedProperties?{q}") },
            { "id": "1", "method": "GET",
              "url": format!("/me/messages/email-002/singleValueExtendedProperties?{q}") },
            { "id": "2", "method": "GET",
              "url": format!("/me/messages/email-003/singleValueExtendedProperties?{q}") },
            { "id": "3", "method": "GET",
              "url": format!("/me/messages/no-such-message/singleValueExtendedProperties?{q}") },
        ]
    });
    let resp = reactions_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/$batch")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();

    // Owner reacted plus a count.
    let r0 = by_id("0");
    assert_eq!(r0["status"], 200, "{r0}");
    assert_eq!(
        collection_prop(&r0["body"], OWNER_REACTION_TYPE_ID).unwrap()["value"],
        "like"
    );
    assert_eq!(
        collection_prop(&r0["body"], REACTIONS_COUNT_ID).unwrap()["value"],
        "3"
    );

    // Count only: the owner property is absent, not empty.
    let r1 = by_id("1");
    assert_eq!(r1["status"], 200, "{r1}");
    assert!(collection_prop(&r1["body"], OWNER_REACTION_TYPE_ID).is_none());
    assert_eq!(
        collection_prop(&r1["body"], REACTIONS_COUNT_ID).unwrap()["value"],
        "2"
    );

    // No reaction at all: a clean 200 with an empty collection. This is
    // a real "no reaction" answer, not an error.
    let r2 = by_id("2");
    assert_eq!(r2["status"], 200, "{r2}");
    assert_eq!(r2["body"]["value"], json!([]), "{r2}");

    // An id that is not in the account is still a genuine per-item 404.
    let r3 = by_id("3");
    assert_eq!(r3["status"], 404, "{r3}");
}

/// The nested collection honours the `$filter` the same way the
/// `$expand` inner option does - both go through one selection rule.
#[tokio::test]
async fn graph_extended_property_collection_honours_filter_and_404s() {
    // Count only.
    let (status, v) = get_json_with(
        reactions_router(),
        &format!(
            "/v1.0/me/messages/email-001/singleValueExtendedProperties?{}",
            pct_encode(&format!("$filter=id eq '{REACTIONS_COUNT_ID}'"))
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let props = v["value"].as_array().unwrap();
    assert_eq!(props.len(), 1, "{v}");
    assert_eq!(props[0]["id"], REACTIONS_COUNT_ID);

    // No filter = every extended property on the item.
    let (status, v) = get_json_with(
        reactions_router(),
        "/v1.0/me/messages/email-001/singleValueExtendedProperties",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["value"].as_array().unwrap().len(), 2, "{v}");

    let (status, v) = get_json_with(
        reactions_router(),
        "/v1.0/me/messages/nope/singleValueExtendedProperties",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ErrorItemNotFound");
}

#[tokio::test]
async fn graph_reactions_surface_in_folder_listing_and_delta() {
    // The same projection backs the collection reads, so an initial
    // sync page carries reactions without a per-message follow-up.
    let q = reactions_expand_query();
    let (status, v) = get_json_with(
        reactions_router(),
        &format!("/v1.0/me/mailFolders/mb-inbox/messages?{q}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let msg = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "email-001")
        .unwrap();
    assert_eq!(svep(msg, OWNER_REACTION_TYPE_ID).unwrap()["value"], "like");

    let (status, v) = get_json_with(
        reactions_router(),
        &format!("/v1.0/me/mailFolders/mb-inbox/messages/delta?{q}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let msg = v["value"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "email-002")
        .unwrap();
    assert_eq!(svep(msg, REACTIONS_COUNT_ID).unwrap()["value"], "2");
    assert!(svep(msg, OWNER_REACTION_TYPE_ID).is_none());
}

// ── reaction clear (property-scoped DELETE) ─────────────────────────

/// A reaction CLEAR: a `$batch` of
/// `DELETE .../messages/{id}/singleValueExtendedProperties/{propertyId}`
/// per message (`graph pim.rs::delete_extended_property`), submitted
/// with tolerate-404 on.
///
/// The status distinction is the whole point. The consumer reads a 404
/// as "already absent, nothing to clear" and still resolves the item
/// Ok; a 501 - what the `$batch` default arm returned before this route
/// existed - is an unmodelled method, which puts the item in the failed
/// lane and strands the cached reaction. So every not-applicable case
/// must be a 404 and none of them may be a 501.
#[tokio::test]
async fn graph_batch_clears_an_extended_property_and_404s_the_rest() {
    let app = reactions_router();
    let owner_prop = pct_encode(OWNER_REACTION_TYPE_ID);
    let count_prop = pct_encode(REACTIONS_COUNT_ID);
    let body = json!({
        "requests": [
            // email-001 holds both properties: clearing the owner slot
            // succeeds and leaves the count alone.
            { "id": "1", "method": "DELETE",
              "url": format!("/me/messages/email-001/singleValueExtendedProperties/{owner_prop}") },
            // email-002 has a count but no owner reaction: clearing the
            // absent slot is a 404, not an error.
            { "id": "2", "method": "DELETE",
              "url": format!("/me/messages/email-002/singleValueExtendedProperties/{owner_prop}") },
            // email-003 has neither.
            { "id": "3", "method": "DELETE",
              "url": format!("/me/messages/email-003/singleValueExtendedProperties/{count_prop}") },
            // Unknown message.
            { "id": "4", "method": "DELETE",
              "url": format!("/me/messages/no-such-message/singleValueExtendedProperties/{owner_prop}") },
            // A property id the fixture models nothing for.
            { "id": "5", "method": "DELETE",
              "url": "/me/messages/email-001/singleValueExtendedProperties/String%20%7B00000000-0000-0000-0000-000000000000%7D%20Name%20Whatever" },
        ]
    });
    let (status, v) = post_batch(app.clone(), &body).await;
    assert_eq!(status, StatusCode::OK);
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();

    assert_eq!(by_id("1")["status"], 204, "{}", by_id("1"));
    for id in ["2", "3", "4", "5"] {
        let r = by_id(id);
        assert_eq!(
            r["status"], 404,
            "sub-request {id} must be a tolerated 404, never a 501: {r}"
        );
    }

    // The clear is real and surgical: the owner property is gone, the
    // count on the same message survives.
    let q = reactions_collection_query();
    let (status, read) = get_json_with(
        app,
        &format!(
            "/v1.0/me/messages/email-001/singleValueExtendedProperties?{}",
            pct_encode(&q)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        collection_prop(&read, OWNER_REACTION_TYPE_ID).is_none(),
        "cleared property must read back ABSENT, not empty: {read}"
    );
    assert_eq!(
        collection_prop(&read, REACTIONS_COUNT_ID).unwrap()["value"],
        "3",
        "the sibling property must survive a property-scoped clear: {read}"
    );
}

/// The routed twin of the same clear, so the two paths cannot drift.
#[tokio::test]
async fn graph_routed_extended_property_delete_matches_the_batch_arm() {
    let app = reactions_router();
    let uri = format!(
        "/v1.0/me/messages/email-001/singleValueExtendedProperties/{}",
        pct_encode(OWNER_REACTION_TYPE_ID)
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(&uri)
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Idempotent-by-404: a second clear finds nothing to remove.
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(&uri)
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── reserved characters in `$batch` sub-request URLs ────────────────

/// The message id staged by `fixtures/graph-reserved-ids.toml`, in its
/// DECODED form (what the fixture declares and what the mock must
/// resolve against).
const RESERVED_MESSAGE_ID: &str = "AAMkAGI2+9/xZ0=";

/// The shared-mailbox owner (`shared@contoso.com`) and that message id
/// as they go on the wire.
/// percent-encoding escapes `@` -> `%40`,
/// `+` -> `%2B`, `/` -> `%2F`, `=` -> `%3D`.
const SHARED_OWNER_ENC: &str = "shared%40contoso.com";
const RESERVED_MESSAGE_ID_ENC: &str = "AAMkAGI2%2B9%2FxZ0%3D";

fn reserved_ids_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-reserved-ids.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn post_batch(app: saehrimnir::web::Router, body: &Value) -> (StatusCode, Value) {
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/$batch")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// A `$batch` sub-request URL is a JSON string built with
/// percent-encoding, so the `/users/{owner}`
/// segment and the message id both arrive percent-encoded. The mock
/// parses those URLs by hand; without decoding, a shared-mailbox
/// hydration GET misses `Fixture::account` and 404s on an account the
/// fixture declares.
///
/// Every assertion here is on a per-item `status`, not on the envelope:
/// the envelope is 200 even when every sub-request inside it failed,
/// which is precisely how this class of bug hides.
#[tokio::test]
async fn graph_batch_decodes_percent_encoded_owner_and_message_id() {
    let q = reactions_collection_query();
    let body = json!({
        "requests": [
            // Hydration GET, both segments encoded.
            { "id": "1", "method": "GET",
              "url": format!("/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}?$select=id,subject") },
            // The reaction refresh's nested-collection GET. The encoded
            // `/` inside the id must NOT be read as a segment boundary
            // (decode-then-split would route this at `xZ0=` instead).
            { "id": "2", "method": "GET",
              "url": format!("/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}/singleValueExtendedProperties?{q}") },
            // Same id through `/me`: still a per-item miss. Decoding
            // must not leak the shared mailbox into the primary scope.
            { "id": "3", "method": "GET",
              "url": format!("/me/messages/{RESERVED_MESSAGE_ID_ENC}") },
            // An encoded owner that resolves to no declared account is
            // a ResourceNotFound, distinct from an unknown message.
            { "id": "4", "method": "GET",
              "url": format!("/users/nobody%40contoso.com/messages/{RESERVED_MESSAGE_ID_ENC}") },
            // The `/v1.0`-prefixed spelling decodes identically.
            { "id": "5", "method": "GET",
              "url": format!("/v1.0/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}") },
        ]
    });
    let (status, v) = post_batch(reserved_ids_router(), &body).await;
    assert_eq!(status, StatusCode::OK);
    let responses = v["responses"].as_array().unwrap();
    assert_eq!(responses.len(), 5);
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();

    let r1 = by_id("1");
    assert_eq!(r1["status"], 200, "{r1}");
    assert_eq!(r1["body"]["id"], RESERVED_MESSAGE_ID);
    assert_eq!(r1["body"]["subject"], "Hello shared");
    let direct = get_json_with(
        reserved_ids_router(),
        &format!("/v1.0/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}"),
    )
    .await
    .1;
    assert!(direct["@odata.etag"].is_string());
    assert_eq!(r1["body"]["@odata.etag"], direct["@odata.etag"]);

    let r2 = by_id("2");
    assert_eq!(r2["status"], 200, "{r2}");
    assert_eq!(
        collection_prop(&r2["body"], OWNER_REACTION_TYPE_ID).unwrap()["value"],
        "like"
    );
    assert_eq!(
        collection_prop(&r2["body"], REACTIONS_COUNT_ID).unwrap()["value"],
        "2"
    );

    let r3 = by_id("3");
    assert_eq!(r3["status"], 404, "{r3}");
    assert_eq!(r3["body"]["error"]["code"], "ErrorItemNotFound");

    let r4 = by_id("4");
    assert_eq!(r4["status"], 404, "{r4}");
    assert_eq!(r4["body"]["error"]["code"], "ResourceNotFound");

    let r5 = by_id("5");
    assert_eq!(r5["status"], 200, "{r5}");
    assert_eq!(r5["body"]["id"], RESERVED_MESSAGE_ID);
}

/// The write half. PATCH / POST `.../move` through the
/// same encoded URLs, gated on an `If-Match` it read from the encoded
/// id's projection - so a decode bug shows up as a 404 (or, worse for
/// `move`, as a 501 from the `{id}/move` split landing on the wrong
/// boundary) rather than a mutation.
#[tokio::test]
async fn graph_batch_writes_route_through_percent_encoded_ids() {
    let app = reserved_ids_router();
    let message = format!("/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}");
    let (_, observed) = get_json_with(app.clone(), &format!("/v1.0{message}")).await;
    let etag = &observed["@odata.etag"];
    let body = json!({
        "requests": [
            { "id": "1", "method": "PATCH",
              "url": format!("/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}"),
              "headers": { "If-Match": etag },
              "body": { "isRead": true } },
            { "id": "2", "method": "POST",
              "url": format!("/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}/move"),
              "headers": { "If-Match": etag },
              "body": { "destinationId": "mbx-shared-archive" } },
        ]
    });
    let (status, v) = post_batch(app.clone(), &body).await;
    assert_eq!(status, StatusCode::OK);
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(by_id("1")["status"], 200, "{}", by_id("1"));
    assert_eq!(by_id("1")["body"]["isRead"], true);
    let patched_tag = &by_id("1")["body"]["@odata.etag"];
    assert_ne!(patched_tag, etag);
    assert_eq!(by_id("2")["status"], 412, "{}", by_id("2"));
    assert_eq!(
        by_id("2")["body"]["error"]["code"],
        "ErrorPreconditionFailed"
    );

    let (_, moved) = post_batch(
        app.clone(),
        &json!({ "requests": [{
        "id": "move", "method": "POST", "url": format!("{message}/move"),
        "headers": { "If-Match": patched_tag },
        "body": { "destinationId": "mbx-shared-archive" }
    }] }),
    )
    .await;
    let moved = &moved["responses"][0];
    assert_eq!(moved["status"], 201, "{moved}");
    let moved_tag = &moved["body"]["@odata.etag"];
    assert_ne!(moved_tag, patched_tag);

    // Persisted, and visible on the direct (router-decoded) route too -
    // the hand-rolled `$batch` parser and the router's `Path` extractor must
    // agree on what the id is.
    let (status, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/users/{SHARED_OWNER_ENC}/messages/{RESERVED_MESSAGE_ID_ENC}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], RESERVED_MESSAGE_ID);
    assert_eq!(v["isRead"], true);
    assert_eq!(v["parentFolderId"], "mbx-shared-archive");

    assert_eq!(&v["@odata.etag"], moved_tag);

    let action = format!("{message}/permanentDelete");
    let (status, v) = post_batch(
        app.clone(),
        &json!({ "requests": [
            { "id": "stale", "method": "POST", "url": action,
              "headers": { "If-Match": patched_tag } },
            { "id": "delete", "method": "POST", "url": action,
              "headers": { "If-Match": moved_tag } },
            { "id": "absent", "method": "POST", "url": action,
              "headers": { "If-Match": moved_tag } },
        ] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let responses = v["responses"].as_array().unwrap();
    let by_id = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(by_id("stale")["status"], 412);
    assert_eq!(by_id("delete")["status"], 204);
    assert_eq!(by_id("absent")["status"], 404);
    assert_eq!(get_json_with(app, &message).await.0, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &reserved_ids_router(),
        "POST",
        &format!("/v1.0{action}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

// ---------------------------------------------------------------- search

fn search_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-search.toml")).unwrap();
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Percent-encode everything but RFC 3986 unreserved characters, the
/// way a query value is encoded.
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The ids a list request returns, in order. Panics on a non-200.
async fn ids(path: &str, query: &str) -> Vec<String> {
    let (status, v) = get_json_with(search_router(), &format!("{path}?{query}")).await;
    assert_eq!(status, StatusCode::OK, "{query}: {v}");
    v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

async fn search(kql: &str) -> Vec<String> {
    ids("/v1.0/me/messages", &format!("$search={}", enc(kql))).await
}

async fn filter(odata: &str) -> Vec<String> {
    ids("/v1.0/me/messages", &format!("$filter={}", enc(odata))).await
}

#[tokio::test]
async fn graph_search_quoted_values_match_whole_words_unquoted_match_prefixes() {
    // "plan" is a word of m1's subject; m2's "Planet" only starts with it.
    assert_eq!(search(r#""subject:"plan"""#).await, ["m1"]);
    assert_eq!(search(r#""subject:plan""#).await, ["m1", "m2"]);
    // Categories: "Red", "Dark Red", "Redo". The quoted form is the
    // shape a client sends; NOT must keep exactly the complement.
    assert_eq!(search(r#""category:"Red"""#).await, ["m1", "m2"]);
    assert_eq!(search(r#""NOT (category:"Red")""#).await, ["m3"]);
    assert_eq!(search(r#""category:red""#).await, ["m1", "m3", "m2"]);
    // An attachment phrase stays inside one filename's words.
    assert_eq!(search(r#""attachment:"report"""#).await, ["m1"]);
    assert!(search(r#""attachment:"port"""#).await.is_empty());
}

#[tokio::test]
async fn graph_search_recipient_properties_stay_distinct() {
    // An address is matched by its words, so the local part alone hits.
    assert_eq!(search(r#""to:"bob"""#).await, ["m1"]);
    assert_eq!(search(r#""to:"bob@example.com"""#).await, ["m1"]);
    assert_eq!(search(r#""cc:"bob@example.com"""#).await, ["m2"]);
    assert_eq!(search(r#""bcc:"bob@example.com"""#).await, ["m3"]);
    assert_eq!(
        search(r#""recipients:"bob@example.com"""#).await,
        ["m1", "m3", "m2"]
    );
    // A To leaf is `to OR cc`: the Bcc-only message is missed,
    // faithfully, so a test can see that omission.
    assert_eq!(
        search(r#""(to:"bob@example.com" OR cc:"bob@example.com")""#).await,
        ["m1", "m2"]
    );
    // Display names match too; a bare term searches from / subject / body.
    assert_eq!(search(r#""from:"Alice Smith"""#).await, ["m1"]);
    assert_eq!(search(r#""budget""#).await, ["m1", "m2"]);
    assert_eq!(search(r#""lunch""#).await, ["m3"]);
}

#[tokio::test]
async fn graph_search_orders_by_sent_time_and_bounds_by_utc_date() {
    // Sent order is m1 (01-12), m3 (01-05), m2 (01-01): the reverse of
    // the received order a $filter listing keeps.
    assert_eq!(
        search(r#""hasattachment:true OR hasattachment:false""#).await,
        ["m1", "m3", "m2"]
    );
    assert_eq!(
        filter("hasAttachments eq true or hasAttachments eq false").await,
        ["m3", "m2", "m1"]
    );
    // KQL takes whole UTC dates against sent time; m1 was sent late on
    // 01-12 (received 01-10), so `sent<2026-01-12` excludes it.
    assert_eq!(
        search(r#""(sent>=2026-01-05 AND sent<2026-01-12)""#).await,
        ["m3"]
    );
    assert_eq!(search(r#""sent>=2026-01-12""#).await, ["m1"]);
    // The raw provider leaf escaped before the outer quotes.
    assert_eq!(
        search(r#""(subject:\"plan\") AND hasattachment:true""#).await,
        ["m1"]
    );
}

#[tokio::test]
async fn graph_filter_evaluates_message_search_shapes() {
    assert_eq!(filter("contains(subject,'PLAN')").await, ["m2", "m1"]);
    assert_eq!(filter("categories/any(c:c eq 'Red')").await, ["m1"]);
    assert_eq!(
        filter("not (categories/any(c:c eq 'Red'))").await,
        ["m3", "m2"]
    );
    assert_eq!(
        filter("(sentDateTime ge 2026-01-05T00:00:00Z) and (sentDateTime lt 2026-01-12T00:00:00Z)")
            .await,
        ["m3"]
    );
    assert_eq!(filter("parentFolderId eq 'mbx-archive'").await, ["m3"]);
    assert_eq!(filter("isRead eq true").await, ["m3"]);
    assert_eq!(
        filter("contains(body/content,'budget')").await,
        ["m2", "m1"]
    );
    assert_eq!(filter("conversationId eq 'm2'").await, ["m2"]);
    // The folder route filters what it serves, with the same evaluator.
    assert_eq!(
        ids(
            "/v1.0/me/mailFolders/inbox/messages",
            &format!("$search={}", enc(r#""subject:plan""#))
        )
        .await,
        ["m1", "m2"]
    );
    assert_eq!(
        ids(
            "/v1.0/me/mailFolders/inbox/messages",
            &format!("$filter={}", enc("parentFolderId eq 'mbx-inbox'"))
        )
        .await,
        ["m2", "m1"]
    );
}

#[tokio::test]
async fn graph_recovers_a_json_draft_by_its_send_marker() {
    let app = router();
    let collection = "/v1.0/me/messages";
    let marker = SEND_MARKER_ID;
    let other = "String {d284110e-3aad-4110-a8c2-7d6bfe324147} Name Other";
    let token = "AAAAAAAAAAAAAAAAAAAAAA";
    let (status, _) = send_json(
        &app,
        "POST",
        collection,
        Some(json!({
            "subject": "Decoy",
            "singleValueExtendedProperties": [
                {"id": marker, "value": "BBBBBBBBBBBBBBBBBBBBBA"},
                {"id": other, "value": token},
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let filter = enc(&format!(
        "singleValueExtendedProperties/any(ep:ep/id eq '{marker}' and ep/value eq '{token}')"
    ));
    let lookup = format!("{collection}?$filter={filter}&$select=id,isDraft&$top=2");
    let (status, response) = get_json_with(app.clone(), &lookup).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["value"], json!([]));

    let (status, created) = send_json(
        &app,
        "POST",
        collection,
        Some(json!({
            "subject": "Original draft",
            "singleValueExtendedProperties": [{"id": marker, "value": token}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, response) = get_json_with(app, &lookup).await;
    assert_eq!(status, StatusCode::OK);
    let [draft] = response["value"].as_array().unwrap().as_slice() else {
        panic!("expected exactly one matching draft: {response}");
    };
    assert!(draft["id"].as_str().is_some());
    assert_eq!(draft["id"], created["id"]);
    assert_eq!(draft["isDraft"], true);
    assert!(response.get("@odata.nextLink").is_none());
}

// ── Reply threading as MAPI extended properties ─────────────────────
//
// Graph draft create, draft update and send carry In-Reply-To
// as `String 0x1042` (PidTagInReplyToId) and References as
// `String 0x1039` (PidTagInternetReferences), the properties Exchange
// converts to the header fields (MS-OXCMAIL). Literal ids here, not the
// implementation's, so a wrong tag cannot pass by agreeing with itself.

const IN_REPLY_TO_ID: &str = "String 0x1042";
const REFERENCES_ID: &str = "String 0x1039";
// The Graph client writes this exact property id on draft creation and
// uses it again in the OData filter when recovering the draft.
const SEND_MARKER_ID: &str = "String {d284110e-3aad-4110-a8c2-7d6bfe324147} Name BifrostSendDraft";

fn send_router() -> (saehrimnir::web::Router, saehrimnir::shared::FixtureHandle) {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = Arc::clone(&handles.fixture);
    (graph::router(graph::AppState::for_test(handles)), handle)
}

#[tokio::test]
async fn graph_system_flags_ignore_case_but_categories_stay_distinct() {
    let mut fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let i = fix.graph_email_index("account-1", "draft-001").unwrap();
    fix.emails[i].keywords = vec!["$DRAFT".into(), "$Seen".into(), "$Flagged".into()];
    let handles = SharedHandles::for_test(fix);
    let app = graph::router(graph::AppState::for_test(handles.clone()));
    let path = "/v1.0/me/messages/draft-001";
    let (_, drafts) = get_json_with(app.clone(), "/v1.0/me/mailFolders/drafts").await;
    assert_eq!(drafts["unreadItemCount"], 0);
    let filter = enc("isRead eq true and isDraft eq true");
    let (_, list) =
        get_json_with(app.clone(), &format!("/v1.0/me/messages?$filter={filter}")).await;
    let row = &list["value"][0];
    assert_eq!(row["id"], "draft-001");
    assert_eq!(row["isRead"], true);
    assert_eq!(row["isDraft"], true);
    assert_eq!(row["flag"]["flagStatus"], "flagged");

    let (status, edited) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({
            "subject":"Edited", "isRead":true, "flag":{"flagStatus":"flagged"},
            "categories":["Red","red","Red"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["subject"], "Edited");
    assert_eq!(edited["categories"], json!(["Red", "red"]));
    {
        let f = handles.fixture.read().unwrap();
        let draft = f.graph_email("account-1", "draft-001").unwrap();
        assert_eq!(
            draft.keywords,
            ["$DRAFT", "$Seen", "$Flagged", "Red", "red"]
        );
    }
    let (status, cleared) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({
            "isRead":false, "flag":{"flagStatus":"notFlagged"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert_eq!(cleared["isRead"], false);
    assert_eq!(cleared["flag"]["flagStatus"], "notFlagged");

    let (status, _) = send_json(&app, "POST", &format!("{path}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, sent) = get_json_with(app, path).await;
    assert_eq!(sent["isDraft"], false);
    assert_eq!(sent["categories"], json!(["Red", "red"]));
}

/// A reply draft as a send posts it: the two threading
/// properties plus the send's lookup marker in the same array.
fn threaded_draft() -> Value {
    json!({
        "subject": "Re: Hello",
        "toRecipients": [{ "emailAddress": { "address": "alice@example.com" } }],
        "body": { "contentType": "text", "content": "Reply body" },
        "singleValueExtendedProperties": [
            { "id": IN_REPLY_TO_ID, "value": "<parent@example.org>" },
            { "id": REFERENCES_ID, "value": "<root@example.org> <parent@example.org>" },
            { "id": SEND_MARKER_ID, "value": "TOKEN" },
        ],
    })
}

async fn message_bytes(app: &saehrimnir::web::Router, id: &str) -> String {
    let (status, raw, _) = get_raw(app.clone(), &format!("/v1.0/me/messages/{id}/$value")).await;
    assert_eq!(status, StatusCode::OK);
    String::from_utf8(raw).unwrap()
}

/// The threading properties a nested-collection read returns, as
/// `(id, value)` pairs.
async fn threading_props(app: &saehrimnir::web::Router, id: &str) -> Vec<(String, String)> {
    let filter = enc(&format!(
        "id eq '{IN_REPLY_TO_ID}' or id eq '{REFERENCES_ID}'"
    ));
    let (status, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/messages/{id}/singleValueExtendedProperties?$filter={filter}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["id"].as_str().unwrap().to_string(),
                p["value"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn graph_json_draft_threading_reaches_the_sent_headers() {
    let (app, _) = send_router();
    let mut reply = threaded_draft();
    reply["singleValueExtendedProperties"][0]["value"] = json!("<email-001@example.com>");
    reply["singleValueExtendedProperties"][1]["value"] =
        json!("<root@example.org> <email-001@example.com>");
    let (status, created) = send_json(&app, "POST", "/v1.0/me/messages", Some(reply)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["conversationId"], "email-001");
    let id = created["id"].as_str().unwrap().to_string();

    // The draft's own header block already carries both fields, verbatim.
    let draft = message_bytes(&app, &id).await;
    assert!(
        draft.contains("\r\nIn-Reply-To: <email-001@example.com>\r\n"),
        "{draft}"
    );
    assert!(
        draft.contains("\r\nReferences: <root@example.org> <email-001@example.com>\r\n"),
        "{draft}"
    );
    // And the properties read back exactly; the lookup marker is not a
    // threading property and is not served by this read.
    assert_eq!(
        threading_props(&app, &id).await,
        vec![
            (
                IN_REPLY_TO_ID.to_string(),
                "<email-001@example.com>".to_string()
            ),
            (
                REFERENCES_ID.to_string(),
                "<root@example.org> <email-001@example.com>".to_string()
            ),
        ]
    );

    // The send-marker recovery lookup still finds the draft beside the
    // threading pairs, and a threading pair is searchable by its value.
    for (prop, value) in [
        (SEND_MARKER_ID, "TOKEN"),
        (REFERENCES_ID, "<root@example.org> <email-001@example.com>"),
    ] {
        let filter = enc(&format!(
            "singleValueExtendedProperties/any(ep:ep/id eq '{prop}' and ep/value eq '{value}')"
        ));
        let (status, v) =
            get_json_with(app.clone(), &format!("/v1.0/me/messages?$filter={filter}")).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let ids: Vec<&str> = v["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [id.as_str()], "{prop}");
    }

    // Send: the Sent copy is delivered with the threading headers.
    let (status, _) = send_json(&app, "POST", &format!("/v1.0/me/messages/{id}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, sent) = get_json_with(app.clone(), &format!("/v1.0/me/messages/{id}")).await;
    assert_eq!(sent["parentFolderId"], "mbx-sent");
    assert_eq!(sent["isDraft"], false);
    assert_eq!(sent["conversationId"], "email-001");
    let header = |name: &str| {
        sent["internetMessageHeaders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["name"] == name)
            .map(|h| h["value"].clone())
    };
    assert_eq!(
        header("In-Reply-To"),
        Some(json!("<email-001@example.com>"))
    );
    assert_eq!(
        header("References"),
        Some(json!("<root@example.org> <email-001@example.com>"))
    );
    let delivered = message_bytes(&app, &id).await;
    assert!(
        delivered.contains("\r\nIn-Reply-To: <email-001@example.com>\r\n"),
        "{delivered}"
    );
}

#[tokio::test]
async fn graph_draft_threading_updates_and_clears_with_fresh_uids() {
    let (app, handle) = send_router();
    // The Graph id stays across an edit; the email under it is replaced.
    let email_id = |graph_id: &str| {
        let fix = handle.read().unwrap();
        fix.emails
            .iter()
            .find(|e| e.graph_id() == graph_id)
            .map(|e| e.id.clone())
            .unwrap()
    };
    let uid = |id: &str| {
        let email = email_id(id);
        handle.read().unwrap().live_uid("mbx-drafts", &email)
    };
    let (status, created) = send_json(
        &app,
        "POST",
        "/v1.0/me/messages",
        Some(json!({
            "subject": "Re: Hello",
            "singleValueExtendedProperties": [
                { "id": IN_REPLY_TO_ID, "value": "<old@example.org>" },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_string();
    let first_uid = uid(&id).unwrap();

    // draft_update's PATCH: a new In-Reply-To and a References.
    let threading = json!({
        "singleValueExtendedProperties": [
            { "id": IN_REPLY_TO_ID, "value": "<email-001@example.com>" },
            { "id": REFERENCES_ID, "value": "<root@example.org> <email-001@example.com>" },
        ],
    });
    let (status, patched) = send_json(
        &app,
        "PATCH",
        &format!("/v1.0/me/messages/{id}"),
        Some(threading.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["conversationId"], id);
    let bytes = message_bytes(&app, &id).await;
    assert!(
        bytes.contains("\r\nIn-Reply-To: <email-001@example.com>\r\n"),
        "{bytes}"
    );
    assert!(!bytes.contains("<old@example.org>"), "{bytes}");
    // New bytes never live under the UID that served the old ones, nor
    // under the JMAP / Gmail id: the email under the Graph item is new.
    let second_uid = uid(&id).unwrap();
    assert_ne!(second_uid, first_uid);
    assert_eq!(patched["id"], id);
    let second_email = email_id(&id);
    assert_ne!(second_email, id);

    // The same PATCH again, batched: no byte change, no new UID.
    let (status, v) = post_batch(
        app.clone(),
        &json!({ "requests": [
            { "id": "1", "method": "PATCH", "url": format!("/me/messages/{id}"), "body": threading },
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["responses"][0]["status"], 200, "{v}");
    assert_eq!(uid(&id), Some(second_uid));
    assert_eq!(email_id(&id), second_email, "a replay replaces nothing");

    // draft_update's clear: DELETE the property, which reads back absent.
    let property = format!(
        "/v1.0/me/messages/{id}/singleValueExtendedProperties/{}",
        enc(IN_REPLY_TO_ID)
    );
    let (status, _) = send_json(&app, "DELETE", &property, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send_json(&app, "DELETE", &property, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "already clear");
    assert_eq!(
        threading_props(&app, &id).await,
        vec![(
            REFERENCES_ID.to_string(),
            "<root@example.org> <email-001@example.com>".to_string()
        )]
    );
    let bytes = message_bytes(&app, &id).await;
    assert!(!bytes.contains("In-Reply-To:"), "{bytes}");
    assert_ne!(uid(&id), Some(second_uid));

    // The batched clear of the other property.
    let (_, v) = post_batch(
        app.clone(),
        &json!({ "requests": [
            { "id": "1", "method": "DELETE",
              "url": format!("/me/messages/{id}/singleValueExtendedProperties/{}", enc(REFERENCES_ID)) },
        ]}),
    )
    .await;
    assert_eq!(v["responses"][0]["status"], 204, "{v}");
    assert!(threading_props(&app, &id).await.is_empty());
}

#[tokio::test]
async fn graph_importance_patch_preserves_mime_and_uid() {
    let (app, handle) = send_router();
    let id = "draft-001";
    let path = "/v1.0/me/messages/draft-001";
    let uid = || handle.read().unwrap().live_uid("mbx-drafts", id).unwrap();
    let initial_uid = uid();
    let initial_bytes = message_bytes(&app, id).await;
    let (_, original) = get_json_with(app.clone(), path).await;
    assert_eq!(original["importance"], "normal");

    let (status, value) = send_json(&app, "PATCH", path, Some(json!({"importance": "high"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["importance"], "high");

    let (_, batch) = post_batch(
        app.clone(),
        &json!({ "requests": [{
            "id": "importance", "method": "PATCH", "url": "/me/messages/draft-001",
            "headers": { "If-Match": value["@odata.etag"] },
            "body": { "importance": "low" }
        }] }),
    )
    .await;
    assert_eq!(batch["responses"][0]["status"], 200, "{batch}");
    assert_eq!(batch["responses"][0]["body"]["importance"], "low");

    let (status, _) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({"importance": null, "subject": "Dropped"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, saved) = get_json_with(app.clone(), path).await;
    assert_eq!(saved["importance"], "low");
    assert_eq!(saved["subject"], original["subject"]);
    assert_eq!(uid(), initial_uid);
    assert_eq!(message_bytes(&app, id).await, initial_bytes);
}

#[tokio::test]
async fn graph_draft_content_patch_stores_or_refuses_atomically() {
    let (app, handle) = send_router();
    let path = "/v1.0/me/messages/draft-001";
    let uid = || {
        let fix = handle.read().unwrap();
        let email = fix
            .emails
            .iter()
            .find(|e| e.graph_id() == "draft-001")
            .unwrap();
        fix.live_uid("mbx-drafts", &email.id).unwrap()
    };
    let initial_uid = uid();
    let (_, original) = get_json_with(app.clone(), path).await;
    assert_eq!(original["isReadReceiptRequested"], false);
    let original_bytes = message_bytes(&app, "draft-001").await;
    let (status, _) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({ "isReadReceiptRequested": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, saved) = get_json_with(app.clone(), path).await;
    assert_eq!(saved["isReadReceiptRequested"], true);
    assert_eq!(message_bytes(&app, "draft-001").await, original_bytes);
    assert_eq!(uid(), initial_uid);
    let (status, _) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({ "isReadReceiptRequested": null, "subject": "Dropped" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, saved) = get_json_with(app.clone(), path).await;
    assert_eq!(saved["isReadReceiptRequested"], true);
    assert_eq!(saved["subject"], original["subject"]);
    assert_eq!(uid(), initial_uid);

    let recipient = json!({ "emailAddress": { "address": "new@example.com", "name": "New" } });
    let edit = json!({
        "subject": "Edited subject",
        "body": { "contentType": "HTML", "content": "<p>Edited body</p>" },
        "from": recipient,
        "toRecipients": [recipient],
        "ccRecipients": [recipient],
        "bccRecipients": [recipient],
        "replyTo": [recipient],
        "singleValueExtendedProperties": [{ "id": IN_REPLY_TO_ID, "value": "<email-001@example.com>" }],
    });
    let (status, _) = send_json(&app, "PATCH", path, Some(edit.clone())).await;
    assert_eq!(status, StatusCode::OK);
    let edited_uid = uid();
    assert_eq!(
        edited_uid,
        initial_uid + 1,
        "one UID for content and threading together"
    );
    let (_, saved) = get_json_with(app.clone(), path).await;
    assert_eq!(saved["subject"], edit["subject"]);
    assert_eq!(
        saved["body"],
        json!({ "contentType": "html", "content": "<p>Edited body</p>" })
    );
    assert_eq!(saved["from"], recipient);
    for field in ["toRecipients", "ccRecipients", "bccRecipients", "replyTo"] {
        assert_eq!(saved[field], edit[field], "{field}");
    }
    assert_eq!(saved["conversationId"], "draft-001");
    let bytes = message_bytes(&app, "draft-001").await;
    assert!(bytes.contains("\r\nSubject: Edited subject\r\n"), "{bytes}");
    assert!(
        bytes.contains("\r\nReply-To: New <new@example.com>\r\n"),
        "{bytes}"
    );

    let (_, batch) = post_batch(app.clone(), &json!({ "requests": [
        { "id": "replay", "method": "PATCH", "url": "/me/messages/draft-001", "body": edit },
        { "id": "unsupported", "method": "PATCH", "url": "/me/messages/draft-001",
          "body": { "subject": "Dropped", "isRead": true,
                    "singleValueExtendedProperties": [{ "id": SEND_MARKER_ID, "value": "x" }] } },
    ]})).await;
    assert_eq!(batch["responses"][0]["status"], 200, "{batch}");
    assert_eq!(batch["responses"][1]["status"], 400, "{batch}");
    assert_eq!(uid(), edited_uid);

    let (status, _) = send_json(
        &app,
        "PATCH",
        path,
        Some(json!({
            "subject": "Dropped", "toRecipients": [recipient, null],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, saved) = get_json_with(app.clone(), path).await;
    assert_eq!(saved["subject"], "Edited subject");
    assert_eq!(saved["isRead"], false);
    assert_eq!(uid(), edited_uid);

    let (status, sent) = send_json(
        &app,
        "PATCH",
        "/v1.0/me/messages/email-001",
        Some(json!({
            "categories": ["$draft"], "subject": "Dropped",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        sent["error"]["code"],
        "ErrorInvalidPropertyUpdateSentMessage"
    );

    let (status, cleared) = send_json(&app, "PATCH", path, Some(json!({
        "from": null, "toRecipients": [], "ccRecipients": [], "bccRecipients": [], "replyTo": [],
        "subject": "", "body": { "contentType": "Text", "content": "" },
    }))).await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert!(cleared["from"].is_null());
    assert_eq!(cleared["subject"], "");
    assert_eq!(
        cleared["body"],
        json!({ "contentType": "text", "content": "" })
    );
    for field in ["toRecipients", "ccRecipients", "bccRecipients", "replyTo"] {
        assert_eq!(cleared[field], json!([]), "{field}");
    }
}

#[tokio::test]
async fn graph_threading_writes_refuse_what_they_cannot_store() {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = Arc::clone(&handles.fixture);
    let request_log = handles.request_log.clone();
    let app = graph::router(graph::AppState::for_test(handles));
    let email_count = || handle.read().unwrap().emails.len();
    let before = email_count();

    // Values the renderer could not reproduce byte for byte, a value that
    // would end the header field, a doubled property and a malformed
    // array: each refused, and no draft minted.
    for properties in [
        json!([{ "id": REFERENCES_ID, "value": "<a@x>  <b@y>" }]),
        json!([{ "id": REFERENCES_ID, "value": " <a@x>" }]),
        json!([{ "id": IN_REPLY_TO_ID, "value": "<a@x>\r\nBcc: eve@example.org" }]),
        json!([{ "id": IN_REPLY_TO_ID, "value": "" }]),
        json!([
            { "id": IN_REPLY_TO_ID, "value": "<a@x>" },
            { "id": "string 0X1042", "value": "<b@x>" },
        ]),
        json!([{ "id": IN_REPLY_TO_ID, "value": 7 }]),
    ] {
        let (status, v) = send_json(
            &app,
            "POST",
            "/v1.0/me/messages",
            Some(json!({ "subject": "Re: x", "singleValueExtendedProperties": properties })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{properties}: {v}");
    }
    assert_eq!(email_count(), before, "a refused create mints nothing");

    // A delivered message is not a draft. A PATCH that would also make it
    // look like one (the `$draft` category) is judged on the stored
    // message and refused whole: the flag in the same body does not
    // apply either.
    let (status, v) = send_json(
        &app,
        "PATCH",
        "/v1.0/me/messages/email-001",
        Some(json!({
            "isRead": true,
            "categories": ["$draft"],
            "singleValueExtendedProperties": [{ "id": IN_REPLY_TO_ID, "value": "<a@x>" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "ErrorInvalidPropertyUpdateSentMessage");
    let (_, msg) = get_json_with(app.clone(), "/v1.0/me/messages/email-001").await;
    assert_eq!(msg["isRead"], false);
    assert_eq!(msg["isDraft"], false);

    // Arbitrary ids fail, including a tag of the wrong MAPI type.
    let (status, _) = send_json(
        &app,
        "PATCH",
        "/v1.0/me/messages/email-001",
        Some(json!({
            "singleValueExtendedProperties": [{ "id": "String 0x3FEF", "value": "x" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let stamp = json!({
        "singleValueExtendedProperties": [
            { "id": "SystemTime 0x3FEF", "value": "2026-03-01T12:00:00Z" },
        ],
    });
    let (status, _) = send_json(
        &app,
        "PATCH",
        "/v1.0/me/messages/draft-001",
        Some(stamp.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, batch) = post_batch(
        app.clone(),
        &json!({ "requests": [
            { "id": "stamp", "method": "PATCH", "url": "/me/messages/draft-001", "body": stamp },
        ]}),
    )
    .await;
    assert_eq!(batch["responses"][0]["status"], 400, "{batch}");
    let stamps: Vec<_> = request_log
        .snapshot()
        .into_iter()
        .filter(|entry| entry.command == "deferred-send")
        .collect();
    assert_eq!(stamps.len(), 1);
    assert_eq!(stamps[0].protocol, "graph");
    assert_eq!(
        stamps[0].detail,
        json!({
            "message_id": "draft-001",
            "hold_until": "2026-03-01T12:00:00Z",
        })
    );

    // Once sent, a present threading property cannot be cleared: a 400,
    // never the 404 the consumer reads as "already clear".
    let (_, created) = send_json(&app, "POST", "/v1.0/me/messages", Some(threaded_draft())).await;
    let id = created["id"].as_str().unwrap().to_string();
    let (status, _) = send_json(&app, "POST", &format!("/v1.0/me/messages/{id}/send"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, v) = send_json(
        &app,
        "DELETE",
        &format!(
            "/v1.0/me/messages/{id}/singleValueExtendedProperties/{}",
            enc(IN_REPLY_TO_ID)
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(threading_props(&app, &id).await.len(), 2);
}

#[tokio::test]
async fn graph_threading_properties_read_any_message_header() {
    let app = router();

    // A received message exposes its own In-Reply-To / References as the
    // properties (MIME-to-MAPI conversion), on an unfiltered expand too.
    let (status, v) = get_json_with(
        app.clone(),
        "/v1.0/me/messages/email-002?$expand=singleValueExtendedProperties",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["singleValueExtendedProperties"],
        json!([
            { "id": IN_REPLY_TO_ID, "value": "<email-001@example.com>" },
            { "id": REFERENCES_ID, "value": "<email-001@example.com>" },
        ])
    );
    // It is not a draft, so the present property cannot be cleared.
    let (status, _) = send_json(
        &app,
        "DELETE",
        &format!(
            "/v1.0/me/messages/email-002/singleValueExtendedProperties/{}",
            enc(REFERENCES_ID)
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A raw-MIME draft serves its own header block verbatim, so its
    // threading reads from the raw field and cannot be rewritten.
    let raw = "From: test@example.com\r\n\
               To: alice@example.com\r\n\
               Subject: Re: Hi\r\n\
               In-Reply-To:\r\n <raw-parent@example.org>\r\n\
               Content-Type: text/plain\r\n\r\n\
               Body.\r\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/me/messages")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(saehrimnir::b64::encode(raw.as_bytes())))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = resp.into_body().bytes().await.unwrap();
    let created: Value = serde_json::from_slice(&bytes).unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        threading_props(&app, &id).await,
        vec![(
            IN_REPLY_TO_ID.to_string(),
            "<raw-parent@example.org>".to_string()
        )],
        "the fold is unfolded: its line break dropped, the space after it \
         standing in for the one after the colon"
    );
    let (status, _) = send_json(
        &app,
        "PATCH",
        &format!("/v1.0/me/messages/{id}"),
        Some(json!({
            "singleValueExtendedProperties": [{ "id": IN_REPLY_TO_ID, "value": "<a@x>" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The filter grammar is `id eq '...'` joined by `or`: anything else is
    // a 400 rather than an empty or a full selection, per route and per
    // `$batch` item. A quoted parenthesis does not unbalance the clause.
    let ne = enc("singleValueExtendedProperties($filter=id ne 'String 0x1042')");
    let (status, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/messages/email-002?$expand={ne}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["code"], "BadRequest");
    let (_, v) = post_batch(
        app.clone(),
        &json!({ "requests": [
            { "id": "1", "method": "GET",
              "url": "/me/messages/email-002/singleValueExtendedProperties?$filter=id ne 'x'" },
        ]}),
    )
    .await;
    assert_eq!(v["responses"][0]["status"], 400, "{v}");
    let quoted = enc(&format!(
        "attachments($select=id),singleValueExtendedProperties($filter=id eq 'a(b' or id eq '{IN_REPLY_TO_ID}')"
    ));
    let (status, v) = get_json_with(
        app.clone(),
        &format!("/v1.0/me/messages/email-002?$expand={quoted}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["singleValueExtendedProperties"],
        json!([{ "id": IN_REPLY_TO_ID, "value": "<email-001@example.com>" }])
    );
}

#[tokio::test]
async fn graph_list_refuses_what_it_does_not_model() {
    // Each would otherwise have listed the whole mailbox.
    for query in [
        format!(
            "$search={}&$filter={}",
            enc("\"lunch\""),
            enc("isRead eq true")
        ),
        format!(
            "$search={}&$orderby={}",
            enc("\"lunch\""),
            enc("sentDateTime desc")
        ),
        format!("$orderby={}", enc("subject asc")),
        format!(
            "$filter={}",
            enc("contains(from/emailAddress/address,'alice')")
        ),
        format!(
            "$filter={}",
            enc("singleValueExtendedProperties/any(ep:ep/id eq 'x' or ep/value eq 'y')")
        ),
        format!("$filter={}", enc("importance eq 'high'")),
        format!("$search={}", enc("\"size>100\"")),
        format!("$search={}", enc("\"(subject:plan\"")),
    ] {
        let (status, v) =
            get_json_with(search_router(), &format!("/v1.0/me/messages?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {v}");
        assert_eq!(v["error"]["code"], "BadRequest");
    }
}

#[tokio::test]
async fn graph_search_stops_at_the_result_ceiling() {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-bulk.lua")).unwrap();
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    let uri = format!(
        "/v1.0/me/messages?$search={}&$count=true&$top=10",
        enc("\"hasattachment:false\"")
    );
    let (status, v) = get_json_with(app.clone(), &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["@odata.count"], 1000);
    // A $filter listing is not capped.
    let uri = format!(
        "/v1.0/me/messages?$filter={}&$count=true&$top=10",
        enc("hasAttachments eq false")
    );
    let (_, v) = get_json_with(app, &uri).await;
    assert!(v["@odata.count"].as_u64().unwrap() > 1000);
}

#[tokio::test]
async fn graph_raw_mime_projects_html_and_serves_decoded_attachment() {
    let fix = fixture::load(std::path::Path::new("fixtures/body-raw.toml")).unwrap();
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    let (status, message) = get_json_with(
        app.clone(),
        "/v1.0/me/messages/raw-message?$expand=attachments",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(message["hasAttachments"], true);
    assert_eq!(
        message["from"]["emailAddress"]["address"],
        "alice@example.com"
    );
    assert_eq!(
        message["toRecipients"][2]["emailAddress"]["address"],
        "third@example.com"
    );
    assert_eq!(message["body"]["contentType"], "html");
    assert_eq!(message["body"]["content"], "<p>HTML body</p>");
    let att = &message["attachments"][0];
    assert_eq!(att["name"], "file.bin");
    let id = att["id"].as_str().unwrap();
    let (status, bytes, _) = get_raw(
        app,
        &format!("/v1.0/me/messages/raw-message/attachments/{id}/$value"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, [0, 1, 255]);
}

// Server quirks. Load the same baseline for both sides of each wire comparison.
fn graph_quirks(path: &str, configure: impl FnOnce(&mut graph::Quirks)) -> saehrimnir::web::Router {
    let mut fix = fixture::load(std::path::Path::new(path)).unwrap();
    configure(&mut fix.quirks.graph);
    graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn graph_quirks_category_ids_and_renames_are_independent() {
    let primary = "/v1.0/me/outlook/masterCategories";
    let secondary = "/v1.0/users/account-secondary/outlook/masterCategories";
    for (ids, rename) in [(false, false), (true, false), (false, true), (true, true)] {
        let app = graph_quirks("fixtures/multi-account-small.toml", |q| {
            q.client_category_ids = ids;
            q.rename_categories = rename;
        });
        for id in [
            json!(null),
            json!(""),
            json!("cat-primary-work"),
            json!("cat-secondary-urgent"),
        ] {
            let (status, _) = send_json(
                &app,
                "POST",
                secondary,
                Some(json!({"id":id,"displayName":"Duplicate"})),
            )
            .await;
            assert!(status.is_client_error());
        }
        let supplied = json!({"id":"mock-category-8","displayName":"Import"});
        let (status, created) = send_json(&app, "POST", secondary, Some(supplied.clone())).await;
        if ids {
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(created, supplied);
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let path = format!("{primary}/cat-primary-work");
        let (_, before) = get_json_with(app.clone(), &path).await;
        let (status, _) = send_json(
            &app,
            "PATCH",
            &path,
            Some(json!({"displayName":null,"color":"preset2"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &app,
            "PATCH",
            &path,
            Some(json!({"displayName":"Renamed","color":"preset5"})),
        )
        .await;
        assert_eq!(
            status,
            if rename {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            }
        );
        let (_, list) = get_json_with(app.clone(), primary).await;
        assert_eq!(list["value"].as_array().unwrap().len(), 1);
        if rename {
            assert_eq!(
                list["value"][0],
                json!({"id":"cat-primary-work","displayName":"Renamed","color":"preset5"})
            );
        } else {
            assert_eq!(list["value"][0], before);
        }
        let (_, list) = get_json_with(app.clone(), secondary).await;
        assert_eq!(
            list["value"].as_array().unwrap().len(),
            if ids { 2 } else { 1 }
        );
        if ids {
            assert_eq!(list["value"][1], supplied);
        }
        let (_, next) = send_json(&app, "POST", primary, Some(json!({"displayName":"Next"}))).await;
        assert_eq!(
            next["id"],
            if ids {
                "mock-category-9"
            } else {
                "mock-category-3"
            }
        );
    }
}

#[tokio::test]
async fn graph_quirks_category_counter_cannot_wrap_after_deletion() {
    let fix = lua::load_source(
        r#"
        fixture({ name = "category-counter" })
        account({ id = "a", name = "a@example.test" })
        quirks({ graph = { client_category_ids = true } })
        "#,
        "category-counter",
    )
    .unwrap();
    let app = graph::router(graph::AppState::for_test(SharedHandles::for_test(fix)));
    let path = "/v1.0/me/outlook/masterCategories";
    let id = format!("mock-category-{}", u64::MAX);
    let body = json!({"id":id,"displayName":"Last"});
    let (status, _) = send_json(&app, "POST", path, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send_json(&app, "DELETE", &format!("{path}/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send_json(&app, "POST", path, Some(json!({"displayName":"Next"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, list) = get_json_with(app, path).await;
    assert_eq!(list["value"], json!([]));
}

#[tokio::test]
async fn graph_quirks_lossy_categories_keep_system_flags_separate() {
    for enabled in [false, true] {
        let app = graph_quirks("fixtures/multi-account-small.toml", |q| {
            q.lossy_message_categories = enabled;
        });
        for url in [
            "/me/messages/email-primary-001",
            "/users/account-secondary/messages/email-secondary-001",
        ] {
            let path = format!("/v1.0{url}");
            let patch =
                json!({"isRead":true,"categories":["Work",null,"$draft","$flagged","Work","work"]});
            let (status, _) = send_json(&app, "PATCH", &path, Some(patch)).await;
            assert_eq!(status.as_u16(), if enabled { 200 } else { 400 });
            let (_, stored) = get_json_with(app.clone(), &path).await;
            assert_eq!(
                stored["categories"],
                if enabled {
                    json!(["Work", "work"])
                } else {
                    json!([])
                }
            );
            assert_eq!(stored["isRead"], enabled);
            assert_eq!(stored["isDraft"], false);
            assert_eq!(stored["flag"]["flagStatus"], "notFlagged");

            let (_, batch) = post_batch(app.clone(), &json!({"requests":[
                {"id":"1","method":"PATCH","url":url,"body":{"categories":"Ignored","importance":"high"}},
                {"id":"2","method":"GET","url":url},
                {"id":"3","method":"PATCH","url":url,"body":{"categories":["New","$draft",42]}},
                {"id":"4","method":"GET","url":url}
            ]})).await;
            let rows = &batch["responses"];
            for i in [0, 2] {
                assert_eq!(
                    rows[i]["status"],
                    if enabled { 200 } else { 400 },
                    "{batch}"
                );
            }
            assert_eq!(rows[1]["body"]["categories"], stored["categories"]);
            assert_eq!(
                rows[1]["body"]["importance"],
                if enabled { "high" } else { "normal" }
            );
            assert_eq!(
                rows[3]["body"]["categories"],
                if enabled { json!(["New"]) } else { json!([]) }
            );
            assert_eq!(rows[3]["body"]["isDraft"], false);
            assert_eq!(rows[3]["body"]["isRead"], enabled);
        }
    }
}

#[tokio::test]
async fn graph_quirks_lossy_attendees_on_create_patch_and_occurrence() {
    let rows = json!([
        {"emailAddress":{"address":"guest@example.com","name":false},"type":"guest","status":{"response":"maybe"}},
        {"emailAddress":{"address":"invalid"}},
        {},
        {"emailAddress":{"address":"room@example.com","name":"Room"},"type":"resource","status":{"response":"accepted"}}
    ]);
    for enabled in [false, true] {
        let app = graph_quirks("fixtures/calendar-recurrence-small.toml", |q| {
            q.lossy_attendees = enabled;
        });
        for (method, path) in [
            ("POST", "/v1.0/users/account-1/calendar/events"),
            ("PATCH", "/v1.0/me/events/ev-single"),
            (
                "PATCH",
                "/v1.0/users/account-1/events/ev-weekly_20260119T090000Z",
            ),
        ] {
            let mut body = json!({"attendees":rows, "subject":"Roster"});
            if method == "POST" {
                body["start"] = json!({"dateTime":"2026-03-01T09:00:00Z"});
                body["end"] = json!({"dateTime":"2026-03-01T10:00:00Z"});
            }
            let (status, result) = send_json(&app, method, path, Some(body)).await;
            if !enabled {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
                continue;
            }
            assert!(status.is_success(), "{result}");
            let uri = format!("/v1.0/me/events/{}", result["id"].as_str().unwrap());
            let (_, saved) = get_json_with(app.clone(), &uri).await;
            assert_eq!(saved["subject"], "Roster");
            let attendees = &saved["attendees"];
            assert_eq!(attendees.as_array().unwrap().len(), 2);
            assert_eq!(
                attendees[0]["emailAddress"],
                json!({"address":"guest@example.com","name":""})
            );
            assert_eq!(attendees[0]["type"], "required");
            assert_eq!(attendees[0]["status"]["response"], "notResponded");
            assert_eq!(attendees[1]["type"], "resource");
            assert_eq!(attendees[1]["status"]["response"], "accepted");
            let (status, patched) = send_json(
                &app,
                "PATCH",
                &uri,
                Some(json!({"attendees":null,"subject":"Kept"})),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(patched["attendees"], *attendees);
        }
    }
}

const PERSONAL_EVENTS: &str = "/v1.0/users/account-1/calendars/cal-personal/events";
const PERSONAL_VIEW: &str = "/v1.0/me/calendars/cal-personal/calendarView?startDateTime=2026-04-01T00:00:00Z&endDateTime=2026-07-01T00:00:00Z";

fn april_event() -> Value {
    json!({
        "start":{"dateTime":"2026-04-01T09:00:00Z"},
        "end":{"dateTime":"2026-04-01T10:00:00Z"}
    })
}

#[tokio::test]
async fn graph_quirks_reversed_timed_events_keep_endpoints_and_all_day_validation() {
    for enabled in [false, true] {
        let app = graph_quirks("fixtures/graph-calendar-small.toml", |q| {
            q.reversed_timed_events = enabled;
        });
        let mut event = april_event();
        event["end"]["dateTime"] = json!("2026-03-22T09:00:00Z");
        let (status, created) = send_json(&app, "POST", PERSONAL_EVENTS, Some(event.clone())).await;
        assert_eq!(status.as_u16(), if enabled { 201 } else { 400 });
        let path = "/v1.0/me/events/ev-001";
        let (status, _) = send_json(&app, "PATCH", path, Some(event.clone())).await;
        assert_eq!(status.as_u16(), if enabled { 200 } else { 400 });
        let (_, stored) = get_json_with(app.clone(), path).await;
        assert_eq!(
            stored["end"]["dateTime"] == event["end"]["dateTime"],
            enabled
        );
        let all_day = json!({
            "isAllDay":true,
            "start":{"dateTime":"2026-04-01T00:00:00Z"},
            "end":{"dateTime":"2026-03-31T00:00:00Z"}
        });
        let (status, _) = send_json(&app, "POST", PERSONAL_EVENTS, Some(all_day)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        if enabled {
            assert_eq!(created["end"]["dateTime"], event["end"]["dateTime"]);
            let (_, view) = get_json_with(app.clone(), PERSONAL_VIEW).await;
            assert_eq!(view["value"], json!([]));
            // Generated occurrences have zero duration. Seeking to a window
            // must not skip them by subtracting the master's negative span.
            let daily = json!({"recurrence":{"pattern":{"type":"daily"},"range":{}}});
            let (status, _) = send_json(&app, "PATCH", path, Some(daily)).await;
            assert_eq!(status, StatusCode::OK);
            let (_, view) = get_json_with(app, "/v1.0/me/calendars/cal-work/calendarView?startDateTime=2026-05-01T00:00:00Z&endDateTime=2026-05-03T00:00:00Z").await;
            assert_eq!(view["value"].as_array().unwrap().len(), 2, "{view}");
            assert_eq!(view["value"][0]["start"], view["value"][0]["end"]);
        }
    }
}

#[tokio::test]
async fn graph_reversed_occurrence_keeps_its_slot_and_neighbour_checks() {
    let master = "/v1.0/me/events/ev-weekly";
    let slot = format!("{master}_20260119T090000Z");
    for enabled in [false, true] {
        let app = graph_quirks("fixtures/calendar-recurrence-small.toml", |q| {
            q.reversed_timed_events = enabled;
        });
        let (_, before) = get_json_with(app.clone(), &slot).await;
        let patch = json!({"start":{"dateTime":"2026-01-19T10:00:00Z"}});
        let (status, reply) = send_json(&app, "PATCH", &slot, Some(patch)).await;
        if !enabled {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
            assert_eq!(get_json_with(app, &slot).await.1, before);
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["type"], "exception");
        assert_eq!(reply["start"]["dateTime"], "2026-01-19T10:00:00Z");
        assert_eq!(reply["end"], before["end"]);
        let crossing = json!({"start":{"dateTime":"2026-01-21T08:00:00Z"}});
        let (status, err) = send_json(&app, "PATCH", &slot, Some(crossing)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["error"]["code"], "ErrorOccurrenceCrossingBoundary");

        let rename = json!({"subject":"Updated series"});
        assert_eq!(
            send_json(&app, "PATCH", master, Some(rename)).await.0,
            StatusCode::OK
        );
        let (_, saved) = get_json_with(app, &slot).await;
        assert_eq!(saved["subject"], "Updated series");
        assert_eq!(saved["start"], reply["start"]);
        assert_eq!(saved["end"], reply["end"]);
    }
}

#[tokio::test]
async fn graph_quirks_lenient_recurrence_defaults_optional_fields_only() {
    for enabled in [false, true] {
        let app = graph_quirks("fixtures/graph-calendar-small.toml", |q| {
            q.lenient_recurrence = enabled;
        });
        let mut event = april_event();
        event["recurrence"] = json!({
            "pattern":{"type":"weekly","interval":0,"daysOfWeek":"wednesday","firstDayOfWeek":false},
            "range":{"type":null,"startDate":"bad","recurrenceTimeZone":2}
        });
        let (status, created) = send_json(&app, "POST", PERSONAL_EVENTS, Some(event)).await;
        assert_eq!(status.as_u16(), if enabled { 201 } else { 400 });
        if !enabled {
            continue;
        }
        let rule = &created["recurrence"];
        assert_eq!(
            rule["pattern"],
            json!({"type":"weekly","interval":1,"daysOfWeek":["wednesday"],"firstDayOfWeek":"sunday"})
        );
        assert_eq!(rule["range"]["type"], "noEnd");
        assert_eq!(rule["range"]["startDate"], "2026-04-01");
        let path = format!("/v1.0/me/events/{}", created["id"].as_str().unwrap());
        for bad in [
            json!({"pattern":{"type":"relativeYearly","daysOfWeek":["wednesday"]},"range":{}}),
            json!({"pattern":{"type":"weekly","daysOfWeek":["bad"]},"range":{}}),
            json!({"pattern":{"type":"daily"},"range":{"type":"numbered"}}),
            json!({"pattern":{"type":"daily"},"range":{"type":"endDate"}}),
            json!({"pattern":{"type":"daily"},"range":{"recurrenceTimeZone":"Unknown/Zone"}}),
        ] {
            let (status, _) =
                send_json(&app, "PATCH", &path, Some(json!({"recurrence":bad}))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let yearly = json!({"recurrence":{"pattern":{"type":"absoluteYearly","month":13,"dayOfMonth":-1},"range":{}}});
        let (status, _) = send_json(&app, "PATCH", &path, Some(yearly)).await;
        assert_eq!(status, StatusCode::OK);
        let (_, saved) = get_json_with(app.clone(), &path).await;
        assert_eq!(
            saved["recurrence"]["pattern"],
            json!({"type":"absoluteYearly","month":4,"dayOfMonth":1,"interval":1})
        );
        let (_, view) = get_json_with(app, PERSONAL_VIEW).await;
        assert_eq!(view["value"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn graph_quirks_yearly_month_and_numbered_range_change_the_actual_slots() {
    for (monthly, unbounded) in [(false, false), (true, false), (false, true), (true, true)] {
        let app = graph_quirks("fixtures/graph-calendar-small.toml", |q| {
            q.yearly_day_in_every_month = monthly;
            q.unbounded_numbered_range = unbounded;
        });
        let mut event = april_event();
        let pattern = json!({"type":"absoluteYearly","dayOfMonth":1});
        event["recurrence"] =
            json!({"pattern":pattern, "range":{"type":"numbered","numberOfOccurrences":2}});
        let (status, created) = send_json(&app, "POST", PERSONAL_EVENTS, Some(event)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created.get("recurrence").is_none(), monthly);
        let (_, view) = get_json_with(app.clone(), PERSONAL_VIEW).await;
        assert_eq!(
            view["value"].as_array().unwrap().len(),
            if monthly { 2 } else { 1 }
        );
        let path = format!("/v1.0/me/events/{}", created["id"].as_str().unwrap());
        for range in [
            json!({"type":"numbered"}),
            json!({"type":"numbered","numberOfOccurrences":"2"}),
        ] {
            let patch = json!({"recurrence":{"pattern":pattern,"range":range}});
            let (status, _) = send_json(&app, "PATCH", &path, Some(patch)).await;
            assert_eq!(status.as_u16(), if unbounded { 200 } else { 400 });
        }
        let (_, saved) = get_json_with(app.clone(), &path).await;
        if !monthly {
            assert_eq!(
                saved["recurrence"]["range"]["type"],
                if unbounded { "noEnd" } else { "numbered" }
            );
        }
        let (_, view) = get_json_with(app, PERSONAL_VIEW).await;
        let dates: Vec<_> = view["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| &v["start"]["dateTime"].as_str().unwrap()[..10])
            .collect();
        let mut expected = vec!["2026-04-01"];
        if monthly {
            expected.push("2026-05-01");
            if unbounded {
                expected.push("2026-06-01");
            }
        }
        assert_eq!(dates, expected);
    }
}

#[tokio::test]
async fn graph_quirks_calendar_links_drop_only_top_and_delta_keeps_page_size() {
    let app = graph_quirks("fixtures/graph-calendar-small.toml", |q| {
        q.omit_calendar_top = true;
    });
    let (_, created) = send_json(
        &app,
        "POST",
        "/v1.0/me/calendar/events",
        Some(april_event()),
    )
    .await;
    for prefix in ["me", "users/test%40example.com"] {
        for collection in ["events", "calendarView"] {
            let path = format!("/v1.0/{prefix}/calendars/cal%2Dwork/{collection}");
            let mut query = "$select=id%2Csubject".to_owned();
            if collection == "calendarView" {
                query.push_str(&format!("&{CAL_WINDOW}"));
            }
            let uri = format!("{path}?%24skip=0&%24top=1&{query}");
            let (_, first) = get_json_with(app.clone(), &uri).await;
            assert_eq!(first["value"].as_array().unwrap().len(), 1);
            let next = link_path(&first, "@odata.nextLink");
            assert_eq!(next, format!("{path}?{query}&$skiptoken=s.1"));
            let (_, rest) = get_json_with(app.clone(), &next).await;
            assert_eq!(rest["value"][0]["id"], "ev-002");
            assert_eq!(rest["value"][1]["id"], created["id"]);
            assert!(rest.get("@odata.nextLink").is_none());
        }
    }
    let delta = format!("/v1.0/me/calendars/cal-work/calendarView/delta?$top=1&{CAL_WINDOW}");
    let (_, first) = get_json_with(app.clone(), &delta).await;
    let (_, second) = get_json_with(app, &link_path(&first, "@odata.nextLink")).await;
    assert_eq!(second["value"].as_array().unwrap().len(), 1);
    assert!(second.get("@odata.nextLink").is_some());
}
