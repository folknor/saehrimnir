#![allow(clippy::unwrap_used)]

//! End-to-end Gmail mail-sync tests against the canonical fixture,
//! driven via `Router::oneshot` (no socket bind).

use std::sync::Arc;

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::Value;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, gmail, lua};

fn router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn get_json(uri: &str) -> (StatusCode, Value) {
    get_json_with(router(), uri).await
}

async fn get_json_with(router: saehrimnir::web::Router, uri: &str) -> (StatusCode, Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    (status, v)
}

fn attach_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-attach.toml")).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

fn send_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn post_json(router: saehrimnir::web::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    write_json(router, "POST", uri, body).await
}

async fn write_json(
    router: saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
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

/// base64url-no-pad encode for building a `messages.send` `raw` body.
fn b64url(input: &[u8]) -> String {
    gmail::mail::base64url_no_pad(input)
}

#[tokio::test]
async fn gmail_send_and_drafts_refuse_explicit_empty_thread_ids() {
    use serde_json::json;

    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let app = gmail::router(gmail::AppState::for_test(shared.clone()));
    let raw = b64url(b"From: test@example.com\r\nSubject: Thread test\r\n\r\nBody");
    let send = "/gmail/v1/users/me/messages/send";
    for invalid_id in [json!(""), Value::Null, json!(42)] {
        let message = json!({"raw": raw, "threadId": invalid_id});
        for (path, body) in [
            (send, message.clone()),
            ("/gmail/v1/users/me/drafts", json!({"message": message})),
        ] {
            let (status, body) = post_json(app.clone(), path, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"]["errors"][0]["reason"], "invalidArgument");
        }
    }
    assert_eq!(
        shared.fixture.read().unwrap().primary_state(),
        shared.baseline.primary_state()
    );

    let (status, message) = post_json(
        app,
        send,
        json!({"raw": raw, "threadId": "explicit-thread"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{message}");
    assert_eq!(message["threadId"], "explicit-thread");
}

#[tokio::test]
async fn gmail_messages_send_delivers_to_sent_and_history_reflects_it() {
    let app = send_router();

    // History baseline before the send (startHistoryId = 1).
    let raw =
        b"From: test@example.com\r\nTo: bob@example.com\r\nSubject: Sent via API\r\n\r\nHello body.\r\n";
    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/send",
        serde_json::json!({ "raw": b64url(raw) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sent_id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["threadId"], sent_id);
    // The delivered copy carries the SENT label and the parsed subject.
    let labels: Vec<&str> = v["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(labels.contains(&"SENT"), "labelIds: {labels:?}");

    // A follow-up message GET finds the delivered message with subject.
    let (status, msg) = get_json_with(
        app.clone(),
        &format!("/gmail/v1/users/me/messages/{sent_id}?format=metadata"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let subject = msg["payload"]["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "Subject")
        .and_then(|h| h["value"].as_str());
    assert_eq!(subject, Some("Sent via API"));

    // history.list from the pre-send historyId surfaces the add.
    let (status, hist) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(status, StatusCode::OK);
    let added = hist["history"]
        .as_array()
        .map(|records| {
            records.iter().any(|r| {
                r["messagesAdded"]
                    .as_array()
                    .map(|m| m.iter().any(|x| x["message"]["id"] == sent_id))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    assert!(added, "history did not reflect the sent message: {hist:?}");
}

#[tokio::test]
async fn gmail_get_thread_emits_multipart_payload_with_attachment_ref() {
    let (status, v) = get_json_with(
        attach_router(),
        "/gmail/v1/users/me/threads/email-001?format=full",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload = &v["messages"][0]["payload"];
    assert_eq!(payload["mimeType"], "multipart/mixed");
    let parts = payload["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["mimeType"], "text/plain");
    assert!(parts[0]["body"]["data"].is_string());
    let att = &parts[1];
    assert_eq!(att["mimeType"], "text/plain");
    assert_eq!(att["filename"], "sample.txt");
    assert_eq!(att["body"]["attachmentId"], "blob-att-001");
    assert!(att["body"]["data"].is_null() || att["body"].get("data").is_none());
}

#[tokio::test]
async fn gmail_get_attachment_returns_base64url_data() {
    let (status, v) = get_json_with(
        attach_router(),
        "/gmail/v1/users/me/messages/email-001/attachments/blob-att-001",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["size"].is_i64());
    let data = v["data"].as_str().unwrap();
    // base64url-no-pad of "attachment payload..."
    assert!(!data.contains('='));
    assert!(!data.contains('+'));
    assert!(!data.contains('/'));
    assert!(!data.is_empty());
}

#[tokio::test]
async fn gmail_get_attachment_unknown_blob_404() {
    let (status, _) = get_json_with(
        attach_router(),
        "/gmail/v1/users/me/messages/email-001/attachments/blob-nope",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn profile_returns_history_id_and_counts() {
    let (status, v) = get_json("/gmail/v1/users/me/profile").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["emailAddress"], "test@example.com");
    assert_eq!(v["messagesTotal"], 2);
    assert_eq!(v["threadsTotal"], 2);
    assert_eq!(v["historyId"], "1");
}

#[tokio::test]
async fn labels_include_system_and_fixture_user_labels() {
    let (status, v) = get_json("/gmail/v1/users/me/labels").await;
    assert_eq!(status, StatusCode::OK);
    let labels = v["labels"].as_array().unwrap();
    let system: Vec<&str> = labels
        .iter()
        .filter(|l| l["type"] == "system")
        .map(|l| l["id"].as_str().unwrap())
        .collect();
    // All system labels should be advertised, even if the
    // fixture has no Sent/Trash/etc. mailbox.
    for must in [
        "INBOX",
        "SENT",
        "DRAFT",
        "TRASH",
        "SPAM",
        "IMPORTANT",
        "STARRED",
        "UNREAD",
        "CATEGORY_PERSONAL",
        "CATEGORY_SOCIAL",
        "CATEGORY_PROMOTIONS",
        "CATEGORY_UPDATES",
        "CATEGORY_FORUMS",
    ] {
        assert!(system.contains(&must), "missing {must}: {system:?}");
    }
    // INBOX has 2 messages, both unread.
    let inbox = labels.iter().find(|l| l["id"] == "INBOX").unwrap();
    assert_eq!(inbox["messagesTotal"], 2);
    assert_eq!(inbox["messagesUnread"], 2);
    assert_eq!(inbox["threadsTotal"], 2);
}

#[tokio::test]
async fn list_threads_returns_stubs_in_recent_order() {
    let (status, v) = get_json("/gmail/v1/users/me/threads").await;
    assert_eq!(status, StatusCode::OK);
    let threads = v["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    // email-002 is newer (11:00) so its thread comes first.
    assert_eq!(threads[0]["id"], "email-002");
    assert_eq!(threads[1]["id"], "email-001");
    assert_eq!(threads[0]["historyId"], "1");
    assert!(v.get("nextPageToken").is_none());
    assert_eq!(v["resultSizeEstimate"], 2);
}

#[tokio::test]
async fn list_threads_paginates_via_next_page_token() {
    let (_status, v) = get_json("/gmail/v1/users/me/threads?maxResults=1").await;
    let threads = v["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0]["id"], "email-002");
    let token = v["nextPageToken"].as_str().unwrap();
    let (_status, v2) = get_json(&format!(
        "/gmail/v1/users/me/threads?maxResults=1&pageToken={token}"
    ))
    .await;
    let threads = v2["threads"].as_array().unwrap();
    assert_eq!(threads[0]["id"], "email-001");
    assert!(v2.get("nextPageToken").is_none());
}

#[tokio::test]
async fn list_threads_filter_after_drops_older() {
    let (_status, v) = get_json("/gmail/v1/users/me/threads?q=after%3A2026%2F1%2F16").await;
    assert_eq!(v["threads"].as_array().unwrap().len(), 0);

    let (_status, v) = get_json("/gmail/v1/users/me/threads?q=after%3A2026%2F1%2F1").await;
    assert_eq!(v["threads"].as_array().unwrap().len(), 2);
}

// ── q search (fixtures/gmail-search.toml) ───────────────────────────

fn search_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/gmail-search.toml")).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Percent-encode a `q` value: everything but
/// unreserved characters.
fn enc(q: &str) -> String {
    q.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Ids a search (`includeSpamTrash=true`, then `q`)
/// returns on `kind` (`messages` / `threads`), sorted.
async fn search(kind: &str, q: &str) -> Vec<String> {
    let uri = format!(
        "/gmail/v1/users/me/{kind}?includeSpamTrash=true&q={}&maxResults=500",
        enc(q)
    );
    let (status, v) = get_json_with(search_router(), &uri).await;
    assert_eq!(status, StatusCode::OK, "{q}: {v}");
    let mut ids: Vec<String> = v[kind]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(v["resultSizeEstimate"], ids.len(), "{q}");
    ids.sort();
    ids
}

#[tokio::test]
async fn search_resolves_quoted_and_nested_label_display_names() {
    let app = search_router();
    for (name, operand) in [
        ("Team A/B", "tEaM-a-b"),
        ("{OR}:e", r#""{OR}:e""#),
        ("Caf\u{e9}", "\"CAF\u{c9}\""),
        ("Label_mb-work", r#""Label_mb-work""#),
    ] {
        let (status, label) = write_json(
            app.clone(),
            "PATCH",
            "/gmail/v1/users/me/labels/Label_mb-work",
            serde_json::json!({"name": name}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label}");
        for (kind, expected) in [("messages", "m3"), ("threads", "m3")] {
            let uri = format!(
                "/gmail/v1/users/me/{kind}?q={}",
                enc(&format!("label:{operand}"))
            );
            assert_eq!(listed(app.clone(), &uri, kind).await, [expected]);
        }
    }
}

#[tokio::test]
async fn list_label_ids_require_ids_and_compose_with_search() {
    let app = search_router();
    for kind in ["messages", "threads"] {
        let base = format!("/gmail/v1/users/me/{kind}");
        for (query, expected) in [
            ("labelIds=Label_mb-work&labelIds=Label_urgent", &["m3"][..]),
            ("labelIds=Label_mb-work&labelIds=INBOX", &[][..]),
            ("labelIds=Work-Projects", &[][..]),
            ("labelIds=Label_mb-work&q=label%3Ainbox", &[][..]),
        ] {
            assert_eq!(
                listed(app.clone(), &format!("{base}?{query}"), kind).await,
                expected
            );
        }
    }
}

#[tokio::test]
async fn label_search_and_list_quirks_are_independent() {
    for by_id in [false, true] {
        for ignore in [false, true] {
            let shared = label_scenario_with(&format!(
                "quirks({{gmail = {{ search_by_label_id = {by_id}, ignore_label_ids = {ignore} }} }})"
            ));
            let app = gmail::router(gmail::AppState::for_test(shared));
            // The keyword on a has a name identical to the id on b and c.
            let (status, _) = write_json(
                app.clone(),
                "PATCH",
                "/gmail/v1/users/me/labels/Label_project",
                serde_json::json!({"name": "Label_dup"}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            for (kind, a, b, c) in [("messages", "a", "b", "c"), ("threads", "ta", "tb", "tc")] {
                let base = format!("/gmail/v1/users/me/{kind}");
                let exact = format!("{base}?q=label%3A%22Label_dup%22");
                let folded = format!("{base}?q=label%3Alabel_dup");
                let filtered = format!("{base}?labelIds=Label_dup&labelIds=INBOX&q=subject%3AA");
                assert_eq!(
                    listed(app.clone(), &exact, kind).await,
                    if by_id { vec![c, b] } else { vec![a] }
                );
                assert_eq!(listed(app.clone(), &folded, kind).await, [a]);
                assert_eq!(
                    listed(app.clone(), &filtered, kind).await,
                    if ignore { vec![a] } else { vec![] }
                );
            }
        }
    }
}

#[tokio::test]
async fn search_evaluates_the_gmail_operator_grammar() {
    let cases: &[(&str, &[&str])] = &[
        // Address equality: the plus address is a different mailbox.
        ("from:ada@example.com", &["m1"]),
        ("from:ada+work@example.com", &["m3"]),
        ("from:\"Ada Example\"", &["m1"]),
        // to: covers Cc.
        ("to:carol@example.com", &["m1"]),
        // Whole words: `plan` is not a prefix of `planet`.
        ("subject:plan", &["m1", "m2"]),
        ("planet", &["m1"]),
        ("plane", &[]),
        // HTML text: inline tags join, block tags separate.
        ("hello", &["m2"]),
        ("helloworld", &[]),
        ("has:attachment", &["m3"]),
        ("filename:pdf", &["m3"]),
        ("filename:\"q3 report\"", &["m3"]),
        ("in:trash", &["m4"]),
        // The archive container query.
        (
            "-in:inbox -in:sent -in:drafts -in:trash -in:spam",
            &["m3", "m5"],
        ),
        // Display names, keyword labels and system labels.
        ("label:Label_mb-work", &[]),
        (r#"label:"Label_mb-work""#, &[]),
        ("label:WoRK-pROJECTS", &["m3"]),
        ("label:inbox", &["m1", "m2"]),
        ("label:urgent", &["m3"]),
        ("label:nothing-here", &[]),
        // Unix-second bounds: after inclusive, before exclusive.
        ("after:1768089600 before:1768262400", &["m2"]),
        ("after:1768176000", &["m2", "m3"]),
        ("after:2026/1/12", &["m2", "m3"]),
        ("-(from:ada@example.com)", &["m2", "m3", "m4", "m5"]),
        ("from:\"Ada Example\" larger:5M", &[]),
        ("smaller:1M", &["m1", "m2", "m3", "m4", "m5"]),
        // Folded constants.
        (
            "(has:attachment OR -has:attachment)",
            &["m1", "m2", "m3", "m4", "m5"],
        ),
        ("has:attachment -has:attachment", &[]),
        ("in:anywhere", &["m1", "m2", "m3", "m4", "m5"]),
        // A quoted body term is text, not syntax.
        ("\"in:trash\"", &["m4"]),
    ];
    for (q, want) in cases {
        assert_eq!(search("messages", q).await, *want, "{q}");
    }
}

#[tokio::test]
async fn search_or_binds_tighter_than_juxtaposition() {
    // Gmail reads `a b OR c` as `a AND (b OR c)`: only m2 has both
    // `budget` and `re`; reading `(a b) OR c` would add m3.
    assert_eq!(
        search("messages", "subject:budget subject:re OR subject:q3").await,
        ["m2"]
    );
}

#[tokio::test]
async fn thread_search_needs_one_message_to_match_the_whole_query() {
    assert_eq!(search("threads", "from:bob@example.com").await, ["t1"]);
    // m1 is from Ada and m2 says Re, but no single message does both.
    assert!(
        search("threads", "from:ada@example.com subject:re")
            .await
            .is_empty()
    );
    // A negation admits t1 through m2 even though m1 fails it.
    assert!(
        search("threads", "-(from:ada@example.com)")
            .await
            .iter()
            .any(|t| t == "t1")
    );
}

#[tokio::test]
async fn search_totals_and_pages_count_matches_only() {
    let uri = format!(
        "/gmail/v1/users/me/messages?includeSpamTrash=true&q={}&maxResults=2",
        enc("-has:attachment")
    );
    let (_, v) = get_json_with(search_router(), &uri).await;
    assert_eq!(v["resultSizeEstimate"], 4);
    assert_eq!(v["messages"].as_array().unwrap().len(), 2);
    let next = v["nextPageToken"].as_str().unwrap().to_string();
    let (_, v) = get_json_with(search_router(), &format!("{uri}&pageToken={next}")).await;
    assert_eq!(v["messages"].as_array().unwrap().len(), 2);
    assert!(v.get("nextPageToken").is_none());
}

#[tokio::test]
async fn search_refuses_unmodelled_pieces_naming_them() {
    for (q, piece) in [
        ("is:unread", "is:unread"),
        ("a AND b", "AND"),
        ("subject:(a b)", "subject:(...)"),
        ("in:chats", "in:chats"),
        ("{a b}", "{...}"),
    ] {
        for kind in ["messages", "threads"] {
            let uri = format!("/gmail/v1/users/me/{kind}?q={}", enc(q));
            let (status, v) = get_json_with(search_router(), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
            assert_eq!(v["error"]["errors"][0]["reason"], "invalidQuery");
            // The reason, ahead of the echoed query, names the piece.
            let msg = v["error"]["message"].as_str().unwrap();
            let reason = msg.split(" (q = ").next().unwrap();
            assert!(reason.contains(piece), "{q}: {msg}");
        }
    }
    let (status, v) = get_json_with(
        search_router(),
        "/gmail/v1/users/me/messages?includeSpamTrash=maybe",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "invalidArgument");
}

#[tokio::test]
async fn list_threads_unparseable_q_returns_400_not_unfiltered_dump() {
    // Regression: the buggy code silently ignored unparseable `q=`
    // Reject unsupported search syntax with an error.
    let (status, v) = get_json("/gmail/v1/users/me/threads?q=is%3Aunread").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "invalidQuery");
}

#[tokio::test]
async fn get_thread_full_format_returns_message_payload() {
    let (status, v) = get_json("/gmail/v1/users/me/threads/email-001?format=full").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "email-001");
    assert_eq!(v["historyId"], "1");
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    let m = &messages[0];
    assert_eq!(m["id"], "email-001");
    assert_eq!(m["threadId"], "email-001");
    let label_ids: Vec<&str> = m["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(label_ids.contains(&"INBOX"));
    assert!(label_ids.contains(&"UNREAD"));
    // internalDate is Unix milliseconds quoted as string.
    let id = m["internalDate"].as_str().unwrap();
    assert!(id.parse::<i64>().is_ok(), "got: {id:?}");

    // Payload tree.
    let payload = &m["payload"];
    assert_eq!(payload["mimeType"], "text/plain");
    let headers: Vec<(String, String)> = payload["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["name"].as_str().unwrap().to_string(),
                h["value"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let lookup = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(lookup("From"), Some("<alice@example.com>".to_string()));
    assert_eq!(lookup("Subject"), Some("Hello".to_string()));
    assert_eq!(
        lookup("Content-Type"),
        Some("text/plain; charset=utf-8".to_string())
    );
    assert_eq!(
        lookup("Message-ID"),
        Some("<email-001@example.com>".to_string())
    );

    // body.data is base64url of "First message body."
    let data = payload["body"]["data"].as_str().unwrap();
    assert_eq!(data, "Rmlyc3QgbWVzc2FnZSBib2R5Lg");
    assert_eq!(payload["body"]["size"], 19);
}

#[tokio::test]
async fn get_thread_unknown_returns_404_with_gmail_envelope() {
    let (status, v) = get_json("/gmail/v1/users/me/threads/ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], 404);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn history_endpoint_is_stable_no_op() {
    let (status, v) = get_json("/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["history"].as_array().unwrap().len(), 0);
    assert_eq!(v["historyId"], "1");
}

// ── Messages (message-centric backfill) ──────────────────
//
// A backfill lists `messages` (not `threads`) and hydrates each via
// `messages.get`.

#[tokio::test]
async fn list_messages_returns_messages_in_recent_order() {
    let (status, v) = get_json("/gmail/v1/users/me/messages").await;
    assert_eq!(status, StatusCode::OK);
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    // email-002 is newer (11:00), so it sorts first.
    assert_eq!(messages[0]["id"], "email-002");
    assert_eq!(messages[0]["threadId"], "email-002");
    assert_eq!(messages[1]["id"], "email-001");
    assert!(v.get("nextPageToken").is_none());
    assert_eq!(v["resultSizeEstimate"], 2);
}

#[tokio::test]
async fn list_messages_paginates_via_next_page_token() {
    let (_status, v) = get_json("/gmail/v1/users/me/messages?maxResults=1").await;
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], "email-002");
    let token = v["nextPageToken"].as_str().unwrap();
    let (_status, v2) = get_json(&format!(
        "/gmail/v1/users/me/messages?maxResults=1&pageToken={token}"
    ))
    .await;
    let messages = v2["messages"].as_array().unwrap();
    assert_eq!(messages[0]["id"], "email-001");
    assert!(v2.get("nextPageToken").is_none());
}

#[tokio::test]
async fn list_messages_filter_after_drops_older() {
    let (_status, v) = get_json("/gmail/v1/users/me/messages?q=after%3A2026%2F1%2F16").await;
    assert_eq!(v["messages"].as_array().unwrap().len(), 0);

    let (_status, v) = get_json("/gmail/v1/users/me/messages?q=after%3A2026%2F1%2F1").await;
    assert_eq!(v["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn list_messages_unparseable_q_returns_400() {
    // Same strict contract as `list_threads`: an unsupported query
    // operator is a hard 400, never a silent full-list dump.
    let (status, v) = get_json("/gmail/v1/users/me/messages?q=is%3Aunread").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "invalidQuery");
}

#[tokio::test]
async fn get_message_full_returns_payload_and_labels() {
    let (status, v) = get_json("/gmail/v1/users/me/messages/email-001?format=full").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "email-001");
    assert_eq!(v["threadId"], "email-001");
    let label_ids: Vec<&str> = v["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(label_ids.contains(&"INBOX"));
    assert!(label_ids.contains(&"UNREAD"));
    let id = v["internalDate"].as_str().unwrap();
    assert!(id.parse::<i64>().is_ok(), "got: {id:?}");
    // Same payload projection as the thread surface emits per message.
    assert_eq!(v["payload"]["mimeType"], "text/plain");
    assert_eq!(v["payload"]["body"]["data"], "Rmlyc3QgbWVzc2FnZSBib2R5Lg");
}

#[tokio::test]
async fn get_message_default_format_emits_payload() {
    // No `format=` defaults to `full`, so the structured payload is
    // present.
    let (status, v) = get_json("/gmail/v1/users/me/messages/email-001").await;
    assert_eq!(status, StatusCode::OK);
    assert!(v["payload"].is_object());
}

#[tokio::test]
async fn get_message_raw_emits_top_level_raw_and_drops_payload() {
    // A top-level base64url `raw` field is required for raw reads;
    // `format=raw` swaps the structured payload for the assembled RFC 822 bytes.
    let (status, v) = get_json("/gmail/v1/users/me/messages/email-001?format=raw").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["id"], "email-001");
    assert!(v.get("payload").is_none(), "raw format must drop payload");
    let raw = v["raw"].as_str().unwrap();
    assert!(!raw.is_empty());
    // base64url, no padding.
    assert!(!raw.contains('='));
    assert!(!raw.contains('+'));
    assert!(!raw.contains('/'));
}

#[tokio::test]
async fn get_message_unknown_returns_404_with_gmail_envelope() {
    let (status, v) = get_json("/gmail/v1/users/me/messages/ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], 404);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn attachment_fetch_returns_404_for_missing_blobs() {
    // v0 fixtures have no attachments; any call gets the canonical
    // Gmail error envelope.
    let (status, v) = get_json("/gmail/v1/users/me/messages/email-001/attachments/aaa").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn send_as_without_rows_lists_the_implicit_primary() {
    // `fixtures/jmap-small.toml` declares no `[[send_as]]` rows. Real
    // Gmail always lists the account's own address, and the loader
    // materialises that primary row, so the list is never empty.
    let (status, v) = get_json("/gmail/v1/users/me/settings/sendAs").await;
    assert_eq!(status, StatusCode::OK);
    let list = v["sendAs"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{v:?}");
    assert_eq!(list[0]["sendAsEmail"], "test@example.com");
    assert_eq!(list[0]["isPrimary"], true);
    assert_eq!(list[0]["isDefault"], true);
}

fn multi_account_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn get_json_with_bearer(
    router: saehrimnir::web::Router,
    uri: &str,
    bearer: &str,
) -> (StatusCode, Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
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
async fn send_as_lists_fixture_authored_identities() {
    // The multi-account fixture declares one `[[send_as]]` per
    // account. Without a bearer token, sæhrimnir falls back to the
    // primary account, so we see only the primary's identity.
    let (status, v) =
        get_json_with(multi_account_router(), "/gmail/v1/users/me/settings/sendAs").await;
    assert_eq!(status, StatusCode::OK);
    let list = v["sendAs"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["sendAsEmail"], "primary@example.com");
    assert_eq!(list[0]["displayName"], "Primary User");
    assert_eq!(list[0]["isPrimary"], true);
    assert_eq!(list[0]["isDefault"], true);
    assert!(list[0]["signature"].as_str().unwrap().contains("primary"));
}

#[tokio::test]
async fn send_as_get_by_email_returns_the_entry() {
    let (status, v) = get_json_with(
        multi_account_router(),
        "/gmail/v1/users/me/settings/sendAs/primary@example.com",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["sendAsEmail"], "primary@example.com");
    assert_eq!(v["displayName"], "Primary User");
}

#[tokio::test]
async fn send_as_get_unknown_email_returns_404() {
    let (status, v) = get_json_with(
        multi_account_router(),
        "/gmail/v1/users/me/settings/sendAs/nobody@example.com",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn send_as_patch_replaces_listed_fields_only() {
    let app = multi_account_router();
    let patch = serde_json::json!({
        "signature": "<p>new sig</p>",
        "displayName": "Renamed User"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/gmail/v1/users/me/settings/sendAs/primary@example.com")
                .header(header::AUTHORIZATION, "Bearer x")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&patch).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["signature"], "<p>new sig</p>");
    assert_eq!(v["displayName"], "Renamed User");
    // isDefault/isPrimary were not in the body; their original
    // values must survive.
    assert_eq!(v["isPrimary"], true);
    assert_eq!(v["isDefault"], true);

    // GET after PATCH surfaces the updated signature - the write
    // persisted on the shared fixture handle.
    let (status, v) = get_json_with(
        app,
        "/gmail/v1/users/me/settings/sendAs/primary@example.com",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["signature"], "<p>new sig</p>");
    assert_eq!(v["displayName"], "Renamed User");
}

#[tokio::test]
async fn send_as_patch_ignores_is_primary_per_real_gmail() {
    // Real Gmail rejects writes to `isPrimary`; v0 silently ignores
    // it so a misbehaving client doesn't corrupt the fixture.
    let app = multi_account_router();
    let patch = serde_json::json!({ "isPrimary": false });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/gmail/v1/users/me/settings/sendAs/primary@example.com")
                .header(header::AUTHORIZATION, "Bearer x")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&patch).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value = serde_json::from_slice(&resp.into_body().bytes().await.unwrap()).unwrap();
    assert_eq!(v["isPrimary"], true, "isPrimary should be read-only");
}

#[tokio::test]
async fn send_as_with_bearer_scoping_returns_each_accounts_identity() {
    // Mint a token bound to the secondary account; the resulting
    // sendAs list contains only secondary's identity.
    use saehrimnir::oauth::TokenStore;
    let store = TokenStore::default();
    let token_secondary = store.mint("authorization_code", "account-secondary");

    let mut fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    fix.oauth = saehrimnir::fixture::OAuthConfig {
        enforce: false,
        issuer: "https://saehrimnir.test/oauth".to_string(),
    };
    let shared = SharedHandles::for_test(fix).with_token_store(store);
    let app = gmail::router(gmail::AppState { shared });

    let (status, v) =
        get_json_with_bearer(app, "/gmail/v1/users/me/settings/sendAs", &token_secondary).await;
    assert_eq!(status, StatusCode::OK);
    let list = v["sendAs"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["sendAsEmail"], "secondary@example.com");
}

#[tokio::test]
async fn send_as_patch_records_account_and_body_in_request_log() {
    // The signature-writeback round-trip: a token minted for the
    // secondary account PATCHes its own sendAs signature. The mock
    // must record the resolved account, the sendAs target, and the
    // request body so a multi-account harness can assert the write
    // hit the right account with the right signature.
    use saehrimnir::oauth::TokenStore;
    use saehrimnir::request_log::RequestLog;

    let store = TokenStore::default();
    let token_secondary = store.mint("authorization_code", "account-secondary");

    let request_log = RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix).with_token_store(store);
    let app = gmail::router(gmail::AppState { shared }.with_request_log(request_log.clone()));

    let path = "/gmail/v1/users/me/settings/sendAs/secondary%40example.com";
    let patch = serde_json::json!({ "signature": "<p>secondary sig</p>" });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("{path}?fields=signature"))
                .header(header::AUTHORIZATION, format!("Bearer {token_secondary}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&patch).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value = serde_json::from_slice(&resp.into_body().bytes().await.unwrap()).unwrap();
    assert_eq!(v["signature"], "<p>secondary sig</p>");

    // The enriched handler entry carries account + sendAs target +
    // body, alongside the middleware's bare `METHOD path` entry.
    let snap = request_log.snapshot();
    let [normal, enriched] = snap.as_slice() else {
        panic!("expected a normal request row and an enriched sendAs PATCH row");
    };
    assert_eq!(normal.command, format!("PATCH {path}"));
    assert_eq!(normal.detail["query"], "fields=signature");
    assert_eq!(enriched.command, normal.command);
    assert_eq!(enriched.protocol, "gmail");
    assert_eq!(enriched.detail["account"], "account-secondary");
    assert_eq!(enriched.detail["sendAsEmail"], "secondary@example.com");
    assert_eq!(enriched.detail["body"]["signature"], "<p>secondary sig</p>");
}

#[tokio::test]
async fn unimplemented_paths_return_gmail_shaped_404() {
    let (status, v) = get_json("/gmail/v1/users/me/unsupported").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

// ── Reactive-callback tests ────────────────────────────────────────

fn router_with_lua_scenario(scenario: &str) -> saehrimnir::web::Router {
    let (fixture, dispatcher) = lua::load_source_with_dispatcher(scenario, "@cb").unwrap();
    gmail::router(
        gmail::AppState::for_test(SharedHandles::for_test(fixture))
            .with_dispatcher(Arc::new(dispatcher)),
    )
}

async fn get_json_via(router: saehrimnir::web::Router, uri: &str) -> (StatusCode, Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer x")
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
async fn list_threads_callback_overrides() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("gmail", "list_threads", function(req)
            return { status = "rateLimitExceeded", message = "synthetic" }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let (status, v) = get_json_via(router, "/gmail/v1/users/me/threads").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "rateLimitExceeded");
}

#[tokio::test]
async fn get_thread_callback_passes_thread_id_to_script() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("gmail", "get_thread", function(req)
            return { status = "notFound", message = "asked for " .. req.thread_id }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let (status, v) = get_json_via(router, "/gmail/v1/users/me/threads/abc-123?format=full").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
    assert_eq!(v["error"]["message"], "asked for abc-123");
}

#[tokio::test]
async fn get_message_callback_passes_message_id_to_script() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("gmail", "get_message", function(req)
            return { status = "notFound", message = "asked for " .. req.message_id }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let (status, v) = get_json_via(router, "/gmail/v1/users/me/messages/msg-xyz?format=full").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
    assert_eq!(v["error"]["message"], "asked for msg-xyz");
}

#[tokio::test]
async fn get_attachment_callback_passes_both_path_segments_to_script() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("gmail", "get_attachment", function(req)
            return {
                status = "notFound",
                message = "asked for " .. req.message_id .. "/" .. req.attachment_id,
            }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let (status, v) = get_json_via(
        router,
        "/gmail/v1/users/me/messages/msg-xyz/attachments/blob-abc",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
    assert_eq!(v["error"]["message"], "asked for msg-xyz/blob-abc");
}

/// HTTP middleware records `(protocol="gmail", command="GET <path>",
/// detail.query)` per request. Mirrors the Graph version.
#[tokio::test]
async fn gmail_middleware_records_request_log_entries() {
    use saehrimnir::request_log::RequestLog;

    let request_log = RequestLog::default();
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    let app = gmail::router(
        gmail::AppState::for_test(SharedHandles::for_test(fix))
            .with_request_log(request_log.clone()),
    );

    let _ = get_json_via(app.clone(), "/gmail/v1/users/me/profile").await;
    let _ = get_json_via(app, "/gmail/v1/users/me/threads?q=after:2026/1/1").await;

    let snap = request_log.snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].protocol, "gmail");
    assert_eq!(snap[0].command, "GET /gmail/v1/users/me/profile");
    assert_eq!(snap[1].command, "GET /gmail/v1/users/me/threads");
    assert_eq!(snap[1].detail["query"], "q=after:2026/1/1");
}

// ── Multi-account (Stage 4: OAuth-scoped tokens) ────────────────────
//
// Gmail's `users/me` placeholder means "the account this OAuth
// token was minted for". Stage 4 of the multi-account refactor
// makes the mock honour that: tokens carry an account_id, and the
// Gmail handlers scope reads by the bearer-token-resolved account
// (falling back to primary when the bearer is unknown).

fn multi_account_gmail_router(store: saehrimnir::oauth::TokenStore) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix).with_token_store(store);
    gmail::router(gmail::AppState { shared })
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
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    (status, v)
}

#[tokio::test]
async fn gmail_profile_uses_bearer_token_account() {
    let store = saehrimnir::oauth::TokenStore::default();
    let primary_token = store.mint("authorization_code", "account-primary");
    let secondary_token = store.mint("authorization_code", "account-secondary");

    let (_, v) = get_with_bearer(
        multi_account_gmail_router(store.clone()),
        "/gmail/v1/users/me/profile",
        &primary_token,
    )
    .await;
    assert_eq!(v["emailAddress"], "primary@example.com");

    let (_, v) = get_with_bearer(
        multi_account_gmail_router(store),
        "/gmail/v1/users/me/profile",
        &secondary_token,
    )
    .await;
    assert_eq!(v["emailAddress"], "secondary@example.com");
}

#[tokio::test]
async fn gmail_threads_scope_by_bearer_token_account() {
    let store = saehrimnir::oauth::TokenStore::default();
    let secondary_token = store.mint("authorization_code", "account-secondary");

    let (_, v) = get_with_bearer(
        multi_account_gmail_router(store),
        "/gmail/v1/users/me/threads",
        &secondary_token,
    )
    .await;
    let threads = v["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0]["id"], "email-secondary-001");
}

#[tokio::test]
async fn gmail_unknown_bearer_falls_back_to_primary() {
    // Tokens that aren't in the store (or no token at all) keep
    // returning the primary account's resources - matches the v0
    // no-auth baseline for single-account fixtures.
    let store = saehrimnir::oauth::TokenStore::default();
    let (_, v) = get_with_bearer(
        multi_account_gmail_router(store),
        "/gmail/v1/users/me/profile",
        "doesnt-matter",
    )
    .await;
    assert_eq!(v["emailAddress"], "primary@example.com");
}

/// Drive an arbitrary-method JSON request (PATCH / DELETE) against a
/// reusable Gmail router so a stateful CRUD sequence shares one fixture.
async fn send_method(
    router: saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer doesnt-matter");
    let req = match body {
        Some(b) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            builder
                .body(Body::from(serde_json::to_vec(&b).unwrap()))
                .unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    let v: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

fn label_by_name<'a>(list: &'a Value, name: &str) -> Option<&'a Value> {
    list["labels"]
        .as_array()?
        .iter()
        .find(|l| l["name"] == serde_json::json!(name))
}

#[tokio::test]
async fn invalid_label_color_rejects_the_whole_write() {
    use serde_json::json;

    let app = router();
    let labels = "/gmail/v1/users/me/labels";
    let color = json!({"textColor": "#ffffff", "backgroundColor": "#fb4c2f"});
    let (status, created) = post_json(
        app.clone(),
        labels,
        json!({"name": "Original", "color": color}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let path = format!("{labels}/{}", created["id"].as_str().unwrap());
    let (_, before) = get_json_with(app.clone(), labels).await;
    for invalid in [
        json!({"textColor": "#ffffff"}),
        json!({"backgroundColor": "#fb4c2f"}),
        json!({"textColor": null, "backgroundColor": "#fb4c2f"}),
        json!({"textColor": "#ffffff", "backgroundColor": 42}),
        json!("red"),
    ] {
        for (method, uri) in [("POST", labels), ("PATCH", path.as_str())] {
            let body = json!({"name": "Rejected", "color": invalid});
            let (status, reply) = write_json(app.clone(), method, uri, body).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{method} {invalid}: {reply}"
            );
            assert_eq!(reply["error"]["errors"][0]["reason"], "invalidArgument");
        }
    }
    assert_eq!(get_json_with(app.clone(), labels).await.1, before);

    let (_, renamed) = write_json(app.clone(), "PATCH", &path, json!({"name": "New"})).await;
    assert_eq!(renamed["color"], color);
    let (status, cleared) = write_json(app.clone(), "PATCH", &path, json!({"color": null})).await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert!(cleared.get("color").is_none());
    let (_, list) = get_json_with(app, labels).await;
    assert!(label_by_name(&list, "New").unwrap().get("color").is_none());
}

#[tokio::test]
async fn invalid_color_quirk_loses_only_a_supplied_color() {
    use serde_json::json;

    let shared = label_scenario_with("quirks({ gmail = { drop_invalid_colors = true } })");
    let app = gmail::router(gmail::AppState::for_test(shared));
    let labels = "/gmail/v1/users/me/labels";
    let (status, created) = post_json(
        app.clone(),
        labels,
        json!({"name": "New", "color": {"textColor": "#ffffff"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert!(created.get("color").is_none());
    let (_, list) = get_json_with(app.clone(), labels).await;
    assert!(label_by_name(&list, "New").unwrap().get("color").is_none());

    let path = format!("{labels}/{}", created["id"].as_str().unwrap());
    let color = json!({"textColor": "#ffffff", "backgroundColor": "#fb4c2f"});
    for patch in [json!({"color": color}), json!({"name": "Keep"})] {
        let (status, reply) = write_json(app.clone(), "PATCH", &path, patch).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["color"], color);
    }
    let (status, changed) = write_json(
        app.clone(),
        "PATCH",
        &path,
        json!({"name": "Changed", "color": "red"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert!(changed.get("color").is_none());
    let (_, list) = get_json_with(app, labels).await;
    let stored = label_by_name(&list, "Changed").unwrap();
    assert_eq!(stored["id"], created["id"]);
    assert!(stored.get("color").is_none());
}

/// Gmail label CRUD over HTTP: a user
/// label is created, renamed, recolored, and deleted, and every
/// `labels.list` readback (the gate's `containers_list`) must reflect
/// the mutation - including the recolor's `backgroundColor`, which the
/// gate asserts as `server_color_bg`.
#[tokio::test]
async fn label_create_rename_recolor_delete_round_trips_through_list() {
    let app = router();

    // Create a user label (no color, matching the gate's first step).
    let (status, created) = post_json(
        app.clone(),
        "/gmail/v1/users/me/labels",
        serde_json::json!({ "name": "HarnessTag" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let label_id = created["id"].as_str().unwrap().to_string();

    let (_, list) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
    assert!(
        label_by_name(&list, "HarnessTag").is_some(),
        "label missing after create"
    );

    // Rename.
    let (status, _) = send_method(
        app.clone(),
        "PATCH",
        &format!("/gmail/v1/users/me/labels/{label_id}"),
        Some(serde_json::json!({ "name": "HarnessTagRenamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
    assert!(
        label_by_name(&list, "HarnessTagRenamed").is_some(),
        "renamed label missing"
    );
    assert!(
        label_by_name(&list, "HarnessTag").is_none(),
        "old label name still present"
    );

    // Recolor: the color must round-trip into labels.list.
    let (status, _) = send_method(
        app.clone(),
        "PATCH",
        &format!("/gmail/v1/users/me/labels/{label_id}"),
        Some(serde_json::json!({
            "name": "HarnessTagRenamed",
            "color": { "textColor": "#ffffff", "backgroundColor": "#fb4c2f" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
    let recolored = label_by_name(&list, "HarnessTagRenamed").expect("label missing after recolor");
    assert_eq!(
        recolored["color"]["backgroundColor"], "#fb4c2f",
        "label recolor did not round-trip in labels.list"
    );
    assert_eq!(recolored["color"]["textColor"], "#ffffff");

    // Delete.
    let (status, _) = send_method(
        app.clone(),
        "DELETE",
        &format!("/gmail/v1/users/me/labels/{label_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
    assert!(
        label_by_name(&list, "HarnessTagRenamed").is_none(),
        "label still present after delete"
    );
}

fn repro_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/gmail-initial-repro.toml")).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Replays the Gmail initial-sync endpoint sequence against
/// a fixture that carries a roleless "user label" mailbox (the shape the
/// Gmail label-CRUD work models user labels with). Mirrors
/// ratatoskr's `gmail-initial` gate at the mock's own request layer:
///
///   profile -> labels.list -> messages.list (no `q`) -> per-message
///   `messages.get` (metadata / raw / full).
///
/// The load-bearing invariant is membership-scope resolution:
/// `discover_memberships` learns the valid label scopes from
/// `labels.list`, and every `labelId` a message carries must be one of
/// those scopes. A message whose `labelIds` reference a label absent
/// from `labels.list` cannot resolve its membership, so initial sync
/// drops it (or terminates) - the "returns 0 messages" symptom.
#[tokio::test]
async fn gmail_initial_sync_replay_message_labels_are_known_scopes() {
    let app = repro_router();

    // 1. profile: emailAddress + numeric historyId, real message count.
    let (status, profile) = get_json_with(app.clone(), "/gmail/v1/users/me/profile").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(profile["emailAddress"], "test@example.com");
    assert!(
        profile["historyId"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .is_ok(),
        "historyId must parse as u64: {:?}",
        profile["historyId"]
    );
    assert_eq!(profile["messagesTotal"], 2, "profile message count");

    // 2. labels.list: collect the known label-scope ids (what
    //    is treated as the valid membership universe).
    let (status, labels) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
    assert_eq!(status, StatusCode::OK);
    let known_labels: std::collections::BTreeSet<String> = labels["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_str().unwrap().to_string())
        .collect();
    // System folders (INBOX + IMPORTANT) must be present.
    assert!(known_labels.contains("INBOX"), "labels: {known_labels:?}");
    assert!(
        known_labels.contains("IMPORTANT"),
        "labels: {known_labels:?}"
    );

    // 3. messages.list with no `q` (the inventory backfill).
    let (status, list) =
        get_json_with(app.clone(), "/gmail/v1/users/me/messages?maxResults=500").await;
    assert_eq!(status, StatusCode::OK);
    let stubs = list["messages"].as_array().unwrap();
    assert_eq!(
        stubs.len(),
        2,
        "messages.list must return the fixture's mail"
    );

    // 4. per-message metadata hydration: every labelId the message
    //    carries must be a known label scope from labels.list.
    let mut hydrated = 0;
    for stub in stubs {
        let id = stub["id"].as_str().unwrap();
        let (status, msg) = get_json_with(
            app.clone(),
            &format!("/gmail/v1/users/me/messages/{id}?format=metadata"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "metadata get for {id}");
        for label in msg["labelIds"].as_array().unwrap() {
            let label = label.as_str().unwrap();
            assert!(
                known_labels.contains(label),
                "message {id} carries label {label:?} not advertised by labels.list \
                 (membership scope cannot be resolved, so the message is dropped); \
                 known labels: {known_labels:?}"
            );
        }

        // 5. raw + full hydration must both succeed (body fetch path).
        let (status, raw) = get_json_with(
            app.clone(),
            &format!("/gmail/v1/users/me/messages/{id}?format=raw"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "raw get for {id}");
        assert!(raw["raw"].is_string(), "raw projection missing for {id}");

        let (status, full) = get_json_with(
            app.clone(),
            &format!("/gmail/v1/users/me/messages/{id}?format=full"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "full get for {id}");
        assert!(full["payload"].is_object(), "full payload missing for {id}");
        hydrated += 1;
    }
    assert_eq!(hydrated, 2, "both fixture messages hydrate end to end");
}

// ── Multi-message threads: message-target vs thread-target ──────────
//
// Gmail mutation splits on the mutation target: a message target becomes
// `POST /messages/{id}/modify`, a thread target becomes
// `POST /threads/{id}/modify`, and an already-trashed thread destroy
// becomes `DELETE /threads/{id}`. A consumer gating "a label change on
// ONE message of a multi-message thread leaves the other messages'
// membership alone" needs all three served, and needs `history.list` to
// stay MESSAGE-scoped so the two shapes are distinguishable in a delta.

fn threads_router() -> saehrimnir::web::Router {
    let path = std::path::Path::new("fixtures/gmail-threads.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)))
}

/// The Gmail label set of `message_id` inside a `threads.get` body.
fn thread_labels(thread: &Value, message_id: &str) -> Vec<String> {
    let message = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == message_id)
        .unwrap_or_else(|| panic!("thread carries no message {message_id}: {thread}"));
    message["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

/// Every `(message id, labelIds)` pair a `history.list` body reports
/// under `key` (`labelsAdded` / `labelsRemoved`), across all records.
fn history_label_entries(history: &Value, key: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for record in history["history"].as_array().unwrap() {
        let Some(entries) = record.get(key).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let labels = entry["labelIds"]
                .as_array()
                .unwrap_or_else(|| panic!("{key} entry has no labelIds array (required): {entry}"))
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            out.push((entry["message"]["id"].as_str().unwrap().to_string(), labels));
        }
    }
    out
}

#[tokio::test]
async fn gmail_system_keywords_ignore_ascii_case_on_read_and_modify() {
    use serde_json::json;

    let scenario = r#"
        fixture { name = "mixed-flags" }
        account { id = "a", name = "a@example.com" }
        mailbox { id = "inbox", name = "Inbox", role = "inbox" }
        email { id = "e", mailbox_ids = { "inbox" }, from = "a@example.com",
            received_at = "2026-04-01T09:00:00Z", body_text = "Test",
            keywords = { "$Seen", "$FLAGGED", "$Draft", "Project" } }
    "#;
    let shared = SharedHandles::for_test(lua::load_source(scenario, "@mixed-flags").unwrap());
    let app = gmail::router(gmail::AppState::for_test(shared.clone()));
    assert_eq!(
        message_labels(app.clone(), "e").await,
        ["DRAFT", "INBOX", "Label_Project", "STARRED"]
    );
    let (_, labels) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
    let inbox = label_by_name(&labels, "INBOX").unwrap();
    assert_eq!(inbox["messagesUnread"], 0);
    assert_eq!(inbox["threadsUnread"], 0);

    let modify = "/gmail/v1/users/me/messages/e/modify";
    let (status, _) = post_json(
        app.clone(),
        modify,
        json!({"addLabelIds": ["STARRED"], "removeLabelIds": ["UNREAD"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        shared.fixture.read().unwrap().emails[0].keywords,
        ["$Seen", "$FLAGGED", "$Draft", "Project"]
    );
    let (status, _) = post_json(
        app.clone(),
        modify,
        json!({"addLabelIds": ["UNREAD"], "removeLabelIds": ["STARRED"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        message_labels(app.clone(), "e").await,
        ["DRAFT", "INBOX", "Label_Project", "UNREAD"]
    );
    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(
        history_label_entries(&history, "labelsAdded"),
        [("e".into(), vec!["UNREAD".into()])]
    );
    assert_eq!(
        history_label_entries(&history, "labelsRemoved"),
        [("e".into(), vec!["STARRED".into()])]
    );
}

#[tokio::test]
async fn gmail_message_target_modify_leaves_thread_siblings_intact() {
    let app = threads_router();

    let (status, before) =
        get_json_with(app.clone(), "/gmail/v1/users/me/threads/thread-multi").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["messages"].as_array().unwrap().len(), 3);
    let a_before = thread_labels(&before, "msg-a");
    let c_before = thread_labels(&before, "msg-c");
    // The siblings must differ from each other, or "unchanged" could
    // hold by accident on a uniform thread.
    assert!(c_before.iter().any(|l| l == "UNREAD"), "{c_before:?}");
    assert!(!a_before.iter().any(|l| l == "UNREAD"), "{a_before:?}");

    // Star exactly one message of the thread.
    let (status, modified) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-b/modify",
        serde_json::json!({ "addLabelIds": ["STARRED"], "removeLabelIds": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(modified["id"], "msg-b");
    assert_eq!(modified["threadId"], "thread-multi");
    let modified_labels: Vec<&str> = modified["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(modified_labels.contains(&"STARRED"), "{modified_labels:?}");

    // The siblings' membership survives, byte for byte.
    let (status, after) =
        get_json_with(app.clone(), "/gmail/v1/users/me/threads/thread-multi").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["messages"].as_array().unwrap().len(), 3);
    assert_eq!(thread_labels(&after, "msg-a"), a_before);
    assert_eq!(thread_labels(&after, "msg-c"), c_before);
    assert!(
        thread_labels(&after, "msg-b")
            .iter()
            .any(|l| l == "STARRED")
    );

    // And the delta names that one message alone. This is the half a
    // consumer cannot fake: a thread-scoped record would let a
    // whole-thread change masquerade as a single-message one.
    let (status, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(status, StatusCode::OK);
    let added = history_label_entries(&history, "labelsAdded");
    assert_eq!(
        added,
        vec![("msg-b".to_string(), vec!["STARRED".to_string()])],
        "history: {history}"
    );
    assert!(history_label_entries(&history, "labelsRemoved").is_empty());
}

#[tokio::test]
async fn gmail_thread_target_modify_touches_every_message_in_the_thread() {
    let app = threads_router();

    // The same patch as for a message target, aimed at the
    // thread instead: every message in it must move.
    let (status, thread) = post_json(
        app.clone(),
        "/gmail/v1/users/me/threads/thread-multi/modify",
        serde_json::json!({ "addLabelIds": ["STARRED"], "removeLabelIds": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The response is a `GmailThread`.
    assert_eq!(thread["id"], "thread-multi");
    let messages = thread["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    for message in messages {
        let labels: Vec<&str> = message["labelIds"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            labels.contains(&"STARRED"),
            "message {} missed the thread-wide label: {labels:?}",
            message["id"]
        );
    }

    // One history record PER MESSAGE, not one for the thread - which is
    // what makes this distinguishable from the single-message case.
    let (_, history) =
        get_json_with(app.clone(), "/gmail/v1/users/me/history?startHistoryId=1").await;
    let mut added = history_label_entries(&history, "labelsAdded");
    added.sort();
    assert_eq!(
        added,
        vec![
            ("msg-a".to_string(), vec!["STARRED".to_string()]),
            ("msg-b".to_string(), vec!["STARRED".to_string()]),
            ("msg-c".to_string(), vec!["STARRED".to_string()]),
        ],
        "history: {history}"
    );

    // A thread the account does not have is a per-request notFound,
    // not a silent success.
    let (status, v) = post_json(
        app,
        "/gmail/v1/users/me/threads/no-such-thread/modify",
        serde_json::json!({ "addLabelIds": ["STARRED"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn gmail_thread_delete_destroys_every_message_and_reports_tombstones() {
    let app = threads_router();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/gmail/v1/users/me/threads/thread-trashed")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let (status, _) = get_json_with(app.clone(), "/gmail/v1/users/me/threads/thread-trashed").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Both messages surface as tombstones, and the untouched threads
    // are not swept up with them.
    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    let mut deleted: Vec<String> = history["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("messagesDeleted").and_then(Value::as_array))
        .flatten()
        .map(|e| e["message"]["id"].as_str().unwrap().to_string())
        .collect();
    deleted.sort();
    assert_eq!(deleted, vec!["msg-t1".to_string(), "msg-t2".to_string()]);
}

// ── Bulk mutation: combined add-and-remove, and archive ─────────────
//
// A bulk move applies both label lists in one `messages.batchModify`:
// add the destination, then remove the other exclusive containers
// and the source label when it still needs removal.

fn bulk_fixture() -> SharedHandles {
    let path = std::path::Path::new("fixtures/gmail-bulk-move.lua");
    SharedHandles::for_test(fixture::load(path).unwrap())
}

fn bulk_router(handle: &SharedHandles) -> saehrimnir::web::Router {
    gmail::router(gmail::AppState::for_test(handle.clone()))
}

/// Gmail `labelIds` of one message, sorted, read straight off
/// `messages.get`.
async fn message_labels(router: saehrimnir::web::Router, id: &str) -> Vec<String> {
    let (status, v) = get_json_with(router, &format!("/gmail/v1/users/me/messages/{id}")).await;
    assert_eq!(status, StatusCode::OK, "messages.get {id}: {v}");
    let mut labels: Vec<String> = v["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect();
    labels.sort();
    labels
}

/// The fixture-level mailbox membership of one message. The Gmail wire
/// projection deliberately cannot show this for an archived message
/// (All Mail has no label), so proving "the archive fallback landed it
/// somewhere real" needs the canonical state.
fn mailbox_ids(handle: &saehrimnir::shared::FixtureHandle, id: &str) -> Vec<String> {
    let fix = handle.read().unwrap();
    let mut ids = fix
        .emails
        .iter()
        .find(|e| e.id == id)
        .unwrap_or_else(|| panic!("no email {id}"))
        .mailbox_ids
        .clone();
    ids.sort();
    ids
}

#[tokio::test]
async fn gmail_batch_modify_applies_add_and_remove_in_one_request() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let body = serde_json::json!({
        "ids": ["msg-1", "msg-2"],
        "addLabelIds": ["Label_mb-work"],
        "removeLabelIds": ["INBOX", "SPAM", "TRASH"],
    });
    let response = app
        .clone()
        .oneshot(
            Request::post("/gmail/v1/users/me/messages/batchModify")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    // Gmail documents an empty success body. The mock uses HTTP 204.
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let bytes = response.into_body().bytes().await.unwrap();
    assert!(bytes.is_empty());

    for id in ["msg-1", "msg-2"] {
        let labels = message_labels(app.clone(), id).await;
        assert!(
            labels.iter().any(|l| l == "Label_mb-work"),
            "{id} missed the destination: {labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l == "INBOX"),
            "{id} kept the source it was moved out of: {labels:?}"
        );
        // Both halves landed on the same message in the same request -
        // an add-only mock would keep INBOX, a remove-only mock would
        // drop the message into All Mail.
        assert_eq!(
            mailbox_ids(&handle.fixture, id),
            vec!["mb-work".to_string()]
        );
    }

    // Untouched ids stay untouched: a bulk patch is not a broadcast.
    assert_eq!(
        mailbox_ids(&handle.fixture, "msg-spam"),
        vec!["mb-spam".to_string()]
    );

    // One history record PER MESSAGE, each carrying both sides of the
    // patch. A consumer resyncing after a bulk move reads exactly this.
    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    let mut added = history_label_entries(&history, "labelsAdded");
    added.sort();
    assert_eq!(
        added,
        vec![
            ("msg-1".to_string(), vec!["Label_mb-work".to_string()]),
            ("msg-2".to_string(), vec!["Label_mb-work".to_string()]),
        ],
        "history: {history}"
    );
    let mut removed = history_label_entries(&history, "labelsRemoved");
    removed.sort();
    assert_eq!(
        removed,
        vec![
            ("msg-1".to_string(), vec!["INBOX".to_string()]),
            ("msg-2".to_string(), vec!["INBOX".to_string()]),
        ],
        "history: {history}"
    );
}

/// The exclusive-container case. Gmail displays a message carrying
/// SPAM or TRASH in that container whatever else it also carries, so a
/// bulk move INTO the inbox is only correct if the same request strips
/// them. Both must come off in one patch alongside the INBOX add.
#[tokio::test]
async fn gmail_batch_modify_move_to_inbox_strips_spam_and_trash() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        serde_json::json!({
            "ids": ["msg-spam", "msg-trash"],
            "addLabelIds": ["INBOX"],
            "removeLabelIds": ["SPAM", "TRASH"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    for id in ["msg-spam", "msg-trash"] {
        let labels = message_labels(app.clone(), id).await;
        assert!(labels.iter().any(|l| l == "INBOX"), "{id}: {labels:?}");
        assert!(!labels.iter().any(|l| l == "SPAM"), "{id}: {labels:?}");
        assert!(!labels.iter().any(|l| l == "TRASH"), "{id}: {labels:?}");
        // Exactly the inbox, not the inbox alongside the container it
        // was supposed to leave.
        assert_eq!(
            mailbox_ids(&handle.fixture, id),
            vec!["mb-inbox".to_string()]
        );
    }
}

/// The message-scoped modify is the same patch semantics as the bulk
/// one, and returns the updated Message. The single-target path
/// drives this; a divergence between the two would let a gate pass on
/// one shape and ship the other.
#[tokio::test]
async fn gmail_message_modify_honours_combined_add_and_remove() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-spam/modify",
        serde_json::json!({
            "addLabelIds": ["INBOX"],
            "removeLabelIds": ["SPAM", "TRASH"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let labels: Vec<&str> = v["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // The RESPONSE already reflects the whole patch - a consumer that
    // trusts the returned Message must not need a follow-up read.
    assert!(labels.contains(&"INBOX"), "{labels:?}");
    assert!(!labels.contains(&"SPAM"), "{labels:?}");
    assert_eq!(
        mailbox_ids(&handle.fixture, "msg-spam"),
        vec!["mb-inbox".to_string()]
    );
}

/// Adds are applied before removes. Observable here because the add is
/// a no-op (the message already carries the destination) while the
/// remove is not: the message must end up detached from the inbox and
/// still carrying the label, not stripped of both.
#[tokio::test]
async fn gmail_modify_add_then_remove_ordering_leaves_the_destination_on() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        serde_json::json!({
            "ids": ["msg-3"],
            "addLabelIds": ["Label_mb-work"],
            "removeLabelIds": ["INBOX"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        mailbox_ids(&handle.fixture, "msg-3"),
        vec!["mb-work".to_string()]
    );
    let labels = message_labels(app, "msg-3").await;
    assert!(labels.iter().any(|l| l == "Label_mb-work"), "{labels:?}");
    assert!(!labels.iter().any(|l| l == "INBOX"), "{labels:?}");
}

// ── Archive: a message with zero containers ─────────────────────────
//
// `removeLabelIds: ["INBOX"]` with nothing added is an ARCHIVE. Real
// Gmail answers 200 and the message keeps existing with no container
// label at all - it lives in All Mail. The fixture LOADER rejects an
// email with empty `mailbox_ids`, and that rule stays: a mailbox-less
// email is not a representable fixture state on any of the other
// protocols this same fixture feeds. The mutation is the side that
// adapts, landing the message in the `role = "archive"` mailbox, which
// `Fixture::gmail_label_ids` already projects to no Gmail label. Both
// sides then agree, and the wire shape matches real Gmail exactly.

#[tokio::test]
async fn gmail_archive_lands_the_message_in_all_mail() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-1/modify",
        serde_json::json!({ "addLabelIds": [], "removeLabelIds": ["INBOX"] }),
    )
    .await;
    // Not a 4xx: archiving is an ordinary Gmail operation.
    assert_eq!(status, StatusCode::OK, "{v}");
    let labels: Vec<&str> = v["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!labels.contains(&"INBOX"), "{labels:?}");
    // No container label appears in its place. All Mail is not a
    // label, and inventing one (say "ARCHIVE") would be a shape real
    // Gmail never serves.
    for container in ["SPAM", "TRASH", "SENT", "ARCHIVE", "ALL_MAIL"] {
        assert!(!labels.contains(&container), "{container} in {labels:?}");
    }

    // The canonical state is the archive mailbox, never empty - which
    // is what keeps the served fixture loadable by its own loader.
    assert_eq!(
        mailbox_ids(&handle.fixture, "msg-1"),
        vec!["mb-archive".to_string()]
    );

    // Still readable, still listed: archive is not a delete.
    let (status, _) = get_json_with(app.clone(), "/gmail/v1/users/me/messages/msg-1").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn gmail_batch_modify_archive_lands_every_message_in_all_mail() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        serde_json::json!({
            "ids": ["msg-1", "msg-2"],
            "addLabelIds": [],
            "removeLabelIds": ["INBOX"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for id in ["msg-1", "msg-2"] {
        assert_eq!(
            mailbox_ids(&handle.fixture, id),
            vec!["mb-archive".to_string()]
        );
        assert!(
            !message_labels(app.clone(), id)
                .await
                .iter()
                .any(|l| l == "INBOX")
        );
    }
}

/// A fixture with no `role = "archive"` mailbox cannot express All
/// Mail, so an archive there is refused rather than silently producing
/// a message the fixture loader would reject. Loud beats a 2xx that
/// leaves the fixture in a state it could not have been authored in.
#[tokio::test]
async fn gmail_archive_without_an_archive_mailbox_is_refused_and_changes_nothing() {
    let scenario = r#"
        fixture({ name = "no-archive", state = "na-0" })
        account({ id = "account-1", name = "test@example.com", primary = true })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
        email({
            id = "only",
            thread_id = "t",
            mailbox_ids = { "mb-inbox" },
            keywords = { "$seen" },
            received_at = "2026-04-01T09:00:00Z",
            from = "a@example.com",
            to = { "test@example.com" },
            subject = "Only",
            body_text = "Body.",
            message_id = { "<only@example.com>" },
        })
    "#;
    let handle = SharedHandles::for_test(lua::load_source(scenario, "@no-archive").unwrap());
    let app = bulk_router(&handle);

    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/only/modify",
        serde_json::json!({ "removeLabelIds": ["INBOX"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["errors"][0]["reason"], "invalidArgument");
    // The error names the fixture-side fix.
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("archive"), "{message}");

    // Rolled back whole: membership intact, and no state advance (an
    // empty MutationDiff records no transition), so a consumer polling
    // history does not see a phantom change.
    assert_eq!(
        mailbox_ids(&handle.fixture, "only"),
        vec!["mb-inbox".to_string()]
    );
    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert!(
        history["history"]
            .as_array()
            .is_none_or(std::vec::Vec::is_empty),
        "refused patch left a history record: {history}"
    );
}

/// The mirror-image gap: an `addLabelIds` naming a system container
/// the fixture declares no mailbox for. Swallowing it silently would
/// turn a consumer's move-to-trash into an archive - a 2xx, a passing
/// gate, and the wrong state on the server.
#[tokio::test]
async fn gmail_add_of_an_undeclared_system_container_is_refused() {
    let scenario = r#"
        fixture({ name = "no-trash", state = "nt-0" })
        account({ id = "account-1", name = "test@example.com", primary = true })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
        mailbox({ id = "mb-archive", name = "Archive", role = "archive", sort_order = 1 })
        email({
            id = "only",
            thread_id = "t",
            mailbox_ids = { "mb-inbox" },
            keywords = { "$seen" },
            received_at = "2026-04-01T09:00:00Z",
            from = "a@example.com",
            to = { "test@example.com" },
            subject = "Only",
            body_text = "Body.",
            message_id = { "<only@example.com>" },
        })
    "#;
    let handle = SharedHandles::for_test(lua::load_source(scenario, "@no-trash").unwrap());
    let app = bulk_router(&handle);

    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        serde_json::json!({
            "ids": ["only"],
            "addLabelIds": ["TRASH"],
            "removeLabelIds": ["INBOX"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["errors"][0]["reason"], "invalidArgument");
    assert!(v["error"]["message"].as_str().unwrap().contains("TRASH"));
    // Refused before anything moved: no archive fallback, no detach.
    assert_eq!(
        mailbox_ids(&handle.fixture, "only"),
        vec!["mb-inbox".to_string()]
    );
}

/// A missing target aborts the entire label patch.
#[tokio::test]
async fn gmail_batch_modify_missing_id_refuses_the_batch_until_split() {
    use serde_json::json;

    let handle = bulk_fixture();
    let app = bulk_router(&handle);
    let path = "/gmail/v1/users/me/messages/batchModify";
    let ids = ["msg-1", "missing"];

    let (status, body) = post_json(
        app.clone(),
        path,
        json!({ "ids": ids, "addLabelIds": ["UNKNOWN_LABEL"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["errors"][0]["reason"], "invalidArgument");

    let (status, body) = post_json(
        app.clone(),
        path,
        json!({ "ids": ids, "addLabelIds": ["STARRED"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["errors"][0]["reason"], "notFound");
    assert_eq!(message_labels(app.clone(), "msg-1").await, vec!["INBOX"]);
    assert_eq!(
        handle.fixture.read().unwrap().gmail_history_id("account-1"),
        1
    );

    let (status, body) = post_json(
        app.clone(),
        path,
        json!({ "ids": ["msg-1"], "addLabelIds": ["STARRED"] }),
    )
    .await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
    let (status, body) = post_json(
        app.clone(),
        path,
        json!({ "ids": ["missing"], "addLabelIds": ["STARRED"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["errors"][0]["reason"], "notFound");
    assert_eq!(message_labels(app, "msg-1").await, vec!["INBOX", "STARRED"]);
    assert_eq!(
        handle.fixture.read().unwrap().gmail_history_id("account-1"),
        2
    );
}

#[tokio::test]
async fn gmail_batch_modify_counts_wire_ids_before_resolving_targets() {
    use serde_json::json;

    let handle = bulk_fixture();
    let app = bulk_router(&handle);
    let path = "/gmail/v1/users/me/messages/batchModify";
    let mut ids = vec!["msg-1"; 1001];
    for last in ["msg-1", "missing"] {
        ids[1000] = last;
        let (status, body) = post_json(
            app.clone(),
            path,
            json!({ "ids": ids, "addLabelIds": ["STARRED"] }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["errors"][0]["reason"], "invalidArgument");
        assert_eq!(body["error"]["message"], "ids allows at most 1000 entries");
    }
    assert_eq!(message_labels(app.clone(), "msg-1").await, ["INBOX"]);
    assert_eq!(
        handle.fixture.read().unwrap().gmail_history_id("account-1"),
        1
    );

    ids.truncate(1000);
    let (status, body) = post_json(
        app.clone(),
        path,
        json!({ "ids": ids, "addLabelIds": ["STARRED"] }),
    )
    .await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
    assert_eq!(message_labels(app, "msg-1").await, ["INBOX", "STARRED"]);
    assert_eq!(
        handle.fixture.read().unwrap().gmail_history_id("account-1"),
        2
    );
}

#[tokio::test]
async fn gmail_message_and_thread_modify_cap_each_wire_label_list() {
    use serde_json::json;

    for target in ["messages/msg-1", "threads/thread-1"] {
        let handle = bulk_fixture();
        let app = bulk_router(&handle);
        let path = format!("/gmail/v1/users/me/{target}/modify");
        for (key, patch) in [
            (
                "addLabelIds",
                json!({ "addLabelIds": vec!["STARRED"; 101] }),
            ),
            (
                "removeLabelIds",
                json!({ "addLabelIds": ["STARRED"], "removeLabelIds": vec!["INBOX"; 101] }),
            ),
        ] {
            let (status, body) = post_json(app.clone(), &path, patch).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{target}: {body}");
            assert_eq!(body["error"]["errors"][0]["reason"], "invalidArgument");
            assert_eq!(
                body["error"]["message"],
                format!("{key} allows at most 100 entries")
            );
        }
        assert_eq!(message_labels(app.clone(), "msg-1").await, ["INBOX"]);
        assert_eq!(
            handle.fixture.read().unwrap().gmail_history_id("account-1"),
            1
        );

        let (status, body) = post_json(
            app.clone(),
            &path,
            json!({ "addLabelIds": vec!["STARRED"; 100], "removeLabelIds": vec!["UNREAD"; 100] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        assert_eq!(message_labels(app, "msg-1").await, ["INBOX", "STARRED"]);
    }
}

#[tokio::test]
async fn gmail_batch_modify_treats_another_accounts_id_as_missing() {
    let app = multi_account_router();
    let (status, body) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        serde_json::json!({
            "ids": ["email-primary-001", "email-secondary-001"],
            "addLabelIds": ["STARRED"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["errors"][0]["reason"], "notFound");
    assert!(
        !message_labels(app, "email-primary-001")
            .await
            .iter()
            .any(|label| label == "STARRED")
    );
}

#[tokio::test]
async fn gmail_batch_delete_forbidden_leaves_messages_available_for_trash_patch() {
    use serde_json::json;

    let scenario = format!(
        "{}{}",
        std::fs::read_to_string("fixtures/gmail-bulk-move.lua").unwrap(),
        r#"
        on("gmail", "batch_delete", function()
            return { status = "403", message = "Permanent deletion is forbidden" }
        end)
        "#
    );
    let app = router_with_lua_scenario(&scenario);
    let me = "/gmail/v1/users/me";
    let ids = ["msg-1", "msg-spam"];
    let (status, body) = post_json(
        app.clone(),
        &format!("{me}/messages/batchDelete"),
        json!({ "ids": ids }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["errors"][0]["reason"], "forbidden");
    assert_eq!(message_labels(app.clone(), "msg-1").await, vec!["INBOX"]);
    assert_eq!(
        message_labels(app.clone(), "msg-spam").await,
        vec!["SPAM", "UNREAD"]
    );
    let (_, profile) = get_json_with(app.clone(), &format!("{me}/profile")).await;
    assert_eq!(profile["historyId"], "1");

    let (status, body) = post_json(
        app.clone(),
        &format!("{me}/messages/batchModify"),
        json!({ "ids": ids, "addLabelIds": ["TRASH"], "removeLabelIds": ["INBOX", "SPAM"] }),
    )
    .await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
    assert_eq!(message_labels(app.clone(), "msg-1").await, vec!["TRASH"]);
    assert_eq!(
        message_labels(app, "msg-spam").await,
        vec!["TRASH", "UNREAD"]
    );
}

#[tokio::test]
async fn gmail_batch_delete_hook_selects_reason_and_rejects_malformed_values() {
    let scenario = format!(
        "{}{}",
        std::fs::read_to_string("fixtures/gmail-bulk-move.lua").unwrap(),
        r#"
        local reasons = { "domainPolicy", 403, false, {}, "", "  ", "\255",
                          "insufficientPermissions", "rateLimitExceeded" }
        on("gmail", "batch_delete", function(req)
            if req.call_index == 9 then
                return { status = "notFound", reason = reasons[9] }
            end
            return { status = "403", reason = reasons[req.call_index] }
        end)
        "#
    );
    let app = router_with_lua_scenario(&scenario);
    let me = "/gmail/v1/users/me";
    for (expected_status, expected_reason) in [
        (StatusCode::FORBIDDEN, "domainPolicy"),
        (StatusCode::INTERNAL_SERVER_ERROR, "internalError"),
        (StatusCode::INTERNAL_SERVER_ERROR, "internalError"),
        (StatusCode::INTERNAL_SERVER_ERROR, "internalError"),
        (StatusCode::INTERNAL_SERVER_ERROR, "internalError"),
        (StatusCode::INTERNAL_SERVER_ERROR, "internalError"),
        (StatusCode::INTERNAL_SERVER_ERROR, "internalError"),
        (StatusCode::FORBIDDEN, "insufficientPermissions"),
        (StatusCode::BAD_REQUEST, "rateLimitExceeded"),
        (StatusCode::FORBIDDEN, "forbidden"),
    ] {
        let (status, body) = post_json(
            app.clone(),
            &format!("{me}/messages/batchDelete"),
            serde_json::json!({ "ids": ["msg-1"] }),
        )
        .await;
        assert_eq!(status, expected_status, "{body}");
        assert_eq!(body["error"]["code"], expected_status.as_u16());
        assert_eq!(body["error"]["errors"][0]["reason"], expected_reason);
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            assert_eq!(
                body["error"]["message"],
                "Lua override for gmail batch_delete: reason must be a non-blank UTF-8 string"
            );
        }
        assert_eq!(message_labels(app.clone(), "msg-1").await, vec!["INBOX"]);
    }
    let (_, profile) = get_json_with(app, &format!("{me}/profile")).await;
    assert_eq!(profile["historyId"], "1");
}

#[tokio::test]
async fn gmail_batch_delete_callback_failure_preserves_message_until_retry() {
    let scenario = format!(
        "{}{}",
        std::fs::read_to_string("fixtures/gmail-bulk-move.lua").unwrap(),
        r#"
        on("gmail", "batch_delete", function(req)
            if req.call_index == 1 then
                error("script diagnostic")
            elseif req.call_index == 2 then
                return "NO"
            elseif req.call_index == 3 then
                return { action = "unknown" }
            elseif req.call_index == 4 then
                return { action = "drop", record = true }
            elseif req.call_index == 5 then
                return { action = false }
            end
        end)
        "#
    );
    let app = router_with_lua_scenario(&scenario);
    let path = "/gmail/v1/users/me/messages/batchDelete";
    let ids = serde_json::json!({ "ids": ["msg-1"] });
    for _ in 0..5 {
        let (status, body) = post_json(app.clone(), path, ids.clone()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"]["errors"][0]["reason"], "internalError");
        assert_eq!(body["error"]["message"], "Lua callback dispatch failed");
        assert_eq!(message_labels(app.clone(), "msg-1").await, vec!["INBOX"]);
        let (_, profile) = get_json_with(app.clone(), "/gmail/v1/users/me/profile").await;
        assert_eq!(profile["historyId"], "1");
    }

    assert_eq!(
        post_json(app.clone(), path, ids).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_json_with(app, "/gmail/v1/users/me/messages/msg-1")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn gmail_batch_delete_destroys_the_listed_ids_only() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);

    let (status, body) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchDelete",
        serde_json::json!({ "ids": ["msg-1", "missing", "msg-trash"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);

    for id in ["msg-1", "msg-trash"] {
        let (status, _) =
            get_json_with(app.clone(), &format!("/gmail/v1/users/me/messages/{id}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id} survived batchDelete");
    }
    let (status, _) = get_json_with(app.clone(), "/gmail/v1/users/me/messages/msg-2").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "batchDelete swept up an unlisted id"
    );

    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    let mut deleted: Vec<String> = history["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("messagesDeleted").and_then(Value::as_array))
        .flatten()
        .map(|e| e["message"]["id"].as_str().unwrap().to_string())
        .collect();
    deleted.sort();
    assert_eq!(deleted, vec!["msg-1".to_string(), "msg-trash".to_string()]);
}

/// A sending-identity change shares the account change log with mail,
/// so it moves `historyId`, but real Gmail history covers mailbox
/// changes only: no record may appear for it. The watermark still
/// reports the head, so a consumer checkpoints past the advance.
#[tokio::test]
async fn non_mail_transition_advances_history_id_without_a_record() {
    let app = threads_router();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/gmail/v1/users/me/settings/sendAs/test@example.com")
                .header(header::AUTHORIZATION, "Bearer x")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"displayName":"Renamed"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let (status, history) =
        get_json_with(app.clone(), "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["historyId"], "2", "{history}");
    assert_eq!(history["history"], serde_json::json!([]), "{history}");

    // A real mail change after it still reports, under its own id.
    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-a/modify",
        serde_json::json!({ "addLabelIds": ["STARRED"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    let records = history["history"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{history}");
    assert_eq!(records[0]["id"], "3");
    assert_eq!(history["historyId"], "3");
}

/// `historyTypes` filters per change type and drops a record left
/// empty; a misspelt type and a non-numeric cursor are refused rather
/// than read as "everything", and a cursor past the head is a 404
/// (never issued) rather than an empty delta with a lower watermark.
#[tokio::test]
async fn history_types_filter_and_cursor_validation() {
    let app = threads_router();
    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-a/modify",
        serde_json::json!({ "addLabelIds": ["STARRED"], "removeLabelIds": ["INBOX"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let base = "/gmail/v1/users/me/history?startHistoryId=1";
    let (_, only_removed) =
        get_json_with(app.clone(), &format!("{base}&historyTypes=labelRemoved")).await;
    let records = only_removed["history"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{only_removed}");
    assert!(records[0].get("labelsAdded").is_none(), "{only_removed}");
    assert!(records[0].get("labelsRemoved").is_some(), "{only_removed}");

    let (_, only_added_msgs) =
        get_json_with(app.clone(), &format!("{base}&historyTypes=messageAdded")).await;
    assert_eq!(only_added_msgs["history"], serde_json::json!([]));
    assert_eq!(only_added_msgs["historyId"], "2");

    let (status, both) = get_json_with(
        app.clone(),
        &format!("{base}&historyTypes=labelAdded&historyTypes=labelRemoved"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(both["history"][0].get("labelsAdded").is_some(), "{both}");

    for uri in [
        format!("{base}&historyTypes=labelAded"),
        "/gmail/v1/users/me/history?startHistoryId=abc".to_string(),
    ] {
        let (status, v) = get_json_with(app.clone(), &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {v}");
    }
    let (status, _) =
        get_json_with(app.clone(), "/gmail/v1/users/me/history?startHistoryId=3").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get_json_with(
        threads_router(),
        "/gmail/v1/users/me/history?startHistoryId=2",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn gmail_categories_replace_and_remove_per_message() {
    let app = threads_router();
    let (status, msg) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-a/modify",
        serde_json::json!({ "addLabelIds": ["CATEGORY_SOCIAL", "CATEGORY_PROMOTIONS"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        msg["labelIds"],
        serde_json::json!(["CATEGORY_PROMOTIONS", "INBOX"])
    );
    assert!(!has_label(app.clone(), "msg-b", "CATEGORY_PROMOTIONS").await);

    let (status, thread) = post_json(
        app.clone(),
        "/gmail/v1/users/me/threads/thread-multi/modify",
        serde_json::json!({ "addLabelIds": ["CATEGORY_UPDATES"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for id in ["msg-a", "msg-b", "msg-c"] {
        assert!(thread_labels(&thread, id).contains(&"CATEGORY_UPDATES".into()));
    }

    let (status, history) = get_json_with(
        app.clone(),
        "/gmail/v1/users/me/history?startHistoryId=2&historyTypes=labelRemoved",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        history_label_entries(&history, "labelsRemoved"),
        vec![("msg-a".into(), vec!["CATEGORY_PROMOTIONS".into()])],
    );
    assert!(history_label_entries(&history, "labelsAdded").is_empty());

    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        serde_json::json!({ "ids": ["msg-a", "msg-b"], "removeLabelIds": ["CATEGORY_UPDATES"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!has_label(app.clone(), "msg-a", "CATEGORY_UPDATES").await);
    assert!(!has_label(app.clone(), "msg-b", "CATEGORY_UPDATES").await);
    assert!(has_label(app, "msg-c", "CATEGORY_UPDATES").await);
}

#[tokio::test]
async fn gmail_category_can_be_authored_in_toml_and_lua() {
    let fixture = fixture::load(std::path::Path::new("fixtures/gmail-categories.toml")).unwrap();
    let handles = SharedHandles::for_test(fixture);
    let app = bulk_router(&handles);
    let lua_app = router_with_lua_scenario(
        r#"
        fixture({ name = "categories", state = "gc-0" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "inbox", name = "Inbox", role = "inbox" })
        email({ id = "a", mailbox_ids = { "inbox" }, gmail_category = "CATEGORY_FORUMS",
            received_at = "2026-04-01T09:00:00Z", from = "a@example.com", body_text = "A." })
    "#,
    );
    for app in [app.clone(), lua_app] {
        assert!(has_label(app.clone(), "a", "CATEGORY_FORUMS").await);
        let (status, list) = get_json_with(app.clone(), "/gmail/v1/users/me/labels").await;
        assert_eq!(status, StatusCode::OK);
        let label = label_by_name(&list, "CATEGORY_FORUMS").unwrap();
        assert_eq!(label["type"], "system");
        assert_eq!(label["messagesTotal"], 1);

        for filter in ["labelIds=CATEGORY_FORUMS", "q=label%3ACATEGORY_FORUMS"] {
            let (status, list) = get_json_with(
                app.clone(),
                &format!("/gmail/v1/users/me/messages?{filter}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(list["messages"][0]["id"], "a");
        }
    }

    let (status, _) = post_json(
        app,
        "/gmail/v1/users/me/messages/a/modify",
        serde_json::json!({ "addLabelIds": ["CATEGORY_PERSONAL"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fix = handles.fixture.read().unwrap();
    assert_eq!(fix.email_modseq("account-1", "a"), 1);
    let changes = fix
        .jmap_changes(fixture::JmapChangesKind::Email, "gc-0", "account-1", None)
        .unwrap();
    assert_eq!(changes.delta, fixture::DeltaSet::default());
}

/// Label ids a client may not write are refused 400 before any message
/// is touched, on the single, thread and batch forms alike: a misspelt
/// prefix, an unknown category, the read-only `SENT` / `DRAFT`, an
/// internal flag keyword smuggled through `Label_`, and a non-string
/// entry. The valid half of each patch must not have been applied.
#[tokio::test]
async fn invalid_label_ids_refuse_the_whole_patch() {
    let app = threads_router();
    let bad: [Value; 6] = [
        serde_json::json!(["STARRED", "Labl_work"]),
        serde_json::json!(["STARRED", "CATEGORY_UNKNOWN"]),
        serde_json::json!(["STARRED", "SENT"]),
        serde_json::json!(["STARRED", "DRAFT"]),
        serde_json::json!(["STARRED", "Label_$draft"]),
        serde_json::json!(["STARRED", 42]),
    ];
    for add in bad {
        for (uri, body) in [
            (
                "/gmail/v1/users/me/messages/msg-a/modify",
                serde_json::json!({ "addLabelIds": add }),
            ),
            (
                "/gmail/v1/users/me/threads/thread-multi/modify",
                serde_json::json!({ "addLabelIds": add }),
            ),
            (
                "/gmail/v1/users/me/messages/batchModify",
                serde_json::json!({ "ids": ["msg-a"], "addLabelIds": add }),
            ),
            (
                "/gmail/v1/users/me/messages/msg-a/modify",
                serde_json::json!({ "removeLabelIds": add }),
            ),
        ] {
            let (status, v) = post_json(app.clone(), uri, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {add}: {v}");
            assert_eq!(v["error"]["errors"][0]["reason"], "invalidArgument");
        }
    }
    let (_, thread) = get_json_with(app.clone(), "/gmail/v1/users/me/threads/thread-multi").await;
    assert!(
        !thread_labels(&thread, "msg-a")
            .iter()
            .any(|l| l == "STARRED"),
        "a refused patch was partly applied: {thread}"
    );
    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(
        history["historyId"], "1",
        "a refused patch advanced the log"
    );
}

/// A roleless fixture mailbox whose id starts with `$` is a real user
/// label (`labels.list` advertises it), so the write rule that refuses
/// `Label_$...` keyword smuggling must still let it be written, and
/// the `labels.delete` cascade that strips it through the same path
/// must still land its only member in the archive. A request body that
/// is not an object is refused rather than read as an empty patch.
#[tokio::test]
async fn dollar_mailbox_label_stays_writable_and_bodies_must_be_objects() {
    let scenario = r#"
        fixture({ name = "dollar" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox" })
        mailbox({ id = "mb-archive", name = "Archive", role = "archive" })
        mailbox({ id = "$tag", name = "Tag" })
        email({
            id = "m1",
            thread_id = "t1",
            mailbox_ids = { "$tag" },
            received_at = "2026-03-01T08:00:00Z",
            from = "a@example.com",
            to = { "test@example.com" },
            subject = "s",
            body_text = "b",
        })
    "#;
    let app = router_with_lua_scenario(scenario);
    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/m1/modify",
        serde_json::json!({ "addLabelIds": ["Label_$tag"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");

    for body in [serde_json::json!([]), serde_json::json!(42)] {
        let (status, _) = post_json(
            app.clone(),
            "/gmail/v1/users/me/messages/m1/modify",
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, _) = post_json(
            app.clone(),
            "/gmail/v1/users/me/messages/batchDelete",
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/gmail/v1/users/me/labels/Label_$tag")
                .header(header::AUTHORIZATION, "Bearer x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let (status, msg) = get_json_with(app, "/gmail/v1/users/me/messages/m1").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the cascade destroyed the message: {msg}"
    );
}

/// `gmail-threads.lua` declares a junk mailbox and stages a message in
/// it, so the un-spam path is observable: `SPAM` is present before and
/// absent after `add INBOX` + `remove SPAM`, with the delta naming the
/// removal.
#[tokio::test]
async fn un_spam_moves_a_message_out_of_junk() {
    let app = threads_router();
    let (_, before) = get_json_with(app.clone(), "/gmail/v1/users/me/threads/thread-spam").await;
    assert!(
        thread_labels(&before, "msg-spam")
            .iter()
            .any(|l| l == "SPAM"),
        "{before}"
    );

    let (status, after) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-spam/modify",
        serde_json::json!({ "addLabelIds": ["INBOX"], "removeLabelIds": ["SPAM"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let labels: Vec<&str> = after["labelIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        labels.contains(&"INBOX") && !labels.contains(&"SPAM"),
        "{labels:?}"
    );

    let (_, history) = get_json_with(app, "/gmail/v1/users/me/history?startHistoryId=1").await;
    assert_eq!(
        history_label_entries(&history, "labelsRemoved"),
        vec![("msg-spam".to_string(), vec!["SPAM".to_string()])]
    );
}

/// The Gmail payload walks the same MIME tree IMAP serves: plain + HTML
/// is a `multipart/alternative` with both decoded leaves, HTML-only a
/// root `text/html` leaf, and with an attachment the alternative nests
/// under `multipart/mixed` (part ids "0", "0.0", "0.1", "1").
#[tokio::test]
async fn gmail_payload_projects_html_bodies_through_the_mime_tree() {
    let fix = fixture::load(std::path::Path::new("fixtures/body-html.toml")).unwrap();
    let app = gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)));
    let get = |id: &str| {
        let app = app.clone();
        let uri = format!("/gmail/v1/users/me/messages/{id}?format=full");
        async move { get_json_with(app, &uri).await.1 }
    };

    let alt = get("email-alt").await;
    let p = &alt["payload"];
    assert_eq!(p["mimeType"], "multipart/alternative");
    assert_eq!(p["parts"][0]["partId"], "0");
    assert_eq!(p["parts"][0]["mimeType"], "text/plain");
    assert_eq!(p["parts"][0]["body"]["data"], b64url(b"Plain version."));
    assert_eq!(p["parts"][1]["mimeType"], "text/html");
    assert_eq!(
        p["parts"][1]["body"]["data"],
        b64url(b"<p>HTML version.</p>")
    );
    let root_ct = p["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "Content-Type")
        .unwrap()["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        root_ct.starts_with("multipart/alternative; boundary="),
        "{root_ct}"
    );
    assert_eq!(alt["snippet"], "Plain version.");

    let html = get("email-html").await;
    assert_eq!(html["payload"]["mimeType"], "text/html");
    assert_eq!(
        html["payload"]["body"]["data"],
        b64url(b"<p>Only HTML.</p>")
    );
    assert_eq!(html["snippet"], "<p>Only HTML.</p>");

    let mixed = get("email-mixed").await;
    let p = &mixed["payload"];
    assert_eq!(p["mimeType"], "multipart/mixed");
    assert_eq!(p["parts"][0]["partId"], "0");
    assert_eq!(p["parts"][0]["mimeType"], "multipart/alternative");
    assert_eq!(p["parts"][0]["parts"][1]["partId"], "0.1");
    assert_eq!(p["parts"][0]["parts"][1]["mimeType"], "text/html");
    assert_eq!(p["parts"][1]["partId"], "1");
    assert_eq!(p["parts"][1]["body"]["attachmentId"], "blob-att-mixed");
}

#[tokio::test]
async fn gmail_raw_mime_projects_decoded_body_and_attachment() {
    let fix = fixture::load(std::path::Path::new("fixtures/body-raw.toml")).unwrap();
    let app = gmail::router(gmail::AppState::for_test(SharedHandles::for_test(fix)));
    let (status, message) =
        get_json_with(app.clone(), "/gmail/v1/users/me/messages/raw-message").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(message["snippet"], "plain body");
    let payload = &message["payload"];
    assert_eq!(payload["mimeType"], "multipart/mixed");
    let alternative = &payload["parts"][0];
    assert_eq!(alternative["mimeType"], "multipart/alternative");
    assert_eq!(
        alternative["parts"][0]["body"]["data"],
        b64url(b"plain body")
    );
    assert_eq!(alternative["parts"][1]["partId"], "0.1");
    assert_eq!(alternative["parts"][1]["mimeType"], "text/html");
    let attachment = &payload["parts"][1];
    assert_eq!(attachment["filename"], "file.bin");
    let aid = attachment["body"]["attachmentId"].as_str().unwrap();
    let (status, bytes) = get_json_with(
        app,
        &format!("/gmail/v1/users/me/messages/raw-message/attachments/{aid}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes["data"], b64url(&[0, 1, 255]));
}

#[tokio::test]
async fn gmail_draft_replacement_and_send_use_one_stable_draft_handle() {
    use serde_json::json;

    let app = send_router();
    let drafts = "/gmail/v1/users/me/drafts";
    let raw = |subject| {
        b64url(format!("From: test@example.com\r\nTo: bob@example.com\r\nSubject: {subject}\r\n\r\nBody.\r\n").as_bytes())
    };
    let (status, draft) = post_json(
        app.clone(),
        drafts,
        json!({"message": {"raw": raw("Original"), "threadId": "thread-1"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let id = draft["id"].as_str().unwrap();
    let original = draft["message"]["id"].as_str().unwrap();
    assert_ne!(id, original);
    assert!(
        draft["message"]["labelIds"]
            .as_array()
            .unwrap()
            .contains(&json!("DRAFT"))
    );

    let url = format!("{drafts}/{id}");
    let (status, edited) = write_json(
        app.clone(),
        "PUT",
        &url,
        json!({"message": {"raw": raw("Edited")}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(edited["id"], id);
    let edited_id = edited["message"]["id"].as_str().unwrap();
    assert_ne!(edited_id, original);
    assert_eq!(
        get_json_with(
            app.clone(),
            &format!("/gmail/v1/users/me/messages/{original}")
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, full) = get_json_with(app.clone(), &format!("{url}?format=full")).await;
    assert!(
        full["message"]["payload"]["headers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["name"] == "Subject" && h["value"] == "Edited")
    );
    let (_, stored) = get_json_with(app.clone(), &format!("{url}?format=raw")).await;
    assert_eq!(stored["message"]["raw"], raw("Edited"));
    assert!(stored["message"].get("payload").is_none());

    let send = format!("{drafts}/send");
    let (status, _) = post_json(
        app.clone(),
        &send,
        json!({"id": id, "message": {"raw": "a="}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        get_json_with(app.clone(), &url).await.1["message"]["id"],
        edited_id
    );

    let (status, sent) = post_json(
        app.clone(),
        &send,
        json!({"id": id, "message": {"raw": raw("Sent")}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(sent["id"], edited_id);
    assert_eq!(sent["threadId"], "thread-1");
    assert_eq!(sent["labelIds"], json!(["SENT"]));
    assert_eq!(
        get_json_with(app.clone(), &url).await.0,
        StatusCode::NOT_FOUND
    );

    let sent_id = sent["id"].as_str().unwrap();
    let (_, stored_sent) = get_json_with(
        app.clone(),
        &format!("/gmail/v1/users/me/messages/{sent_id}?format=raw"),
    )
    .await;
    assert_eq!(stored_sent["raw"], raw("Sent"));
    let (_, history) =
        get_json_with(app.clone(), "/gmail/v1/users/me/history?startHistoryId=1").await;
    let last = history["history"].as_array().unwrap().last().unwrap();
    assert_eq!(last["messagesDeleted"][0]["message"]["id"], edited_id);
    assert_eq!(last["messagesAdded"][0]["message"]["id"], sent_id);

    let (_, draft) = post_json(
        app.clone(),
        drafts,
        json!({"message": {"raw": raw("Discard")}}),
    )
    .await;
    let url = format!("{drafts}/{}", draft["id"].as_str().unwrap());
    assert_eq!(
        write_json(app.clone(), "DELETE", &url, Value::Null).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(get_json_with(app, &url).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn gmail_settings_round_trip_refuse_invalid_writes_and_reset() {
    use serde_json::json;

    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let app = gmail::router(gmail::AppState {
        shared: shared.clone(),
    });
    let filters = "/gmail/v1/users/me/settings/filters";
    let vacation = "/gmail/v1/users/me/settings/vacation";
    assert_eq!(
        get_json_with(app.clone(), filters).await.1,
        json!({"filter": []})
    );
    assert_eq!(
        get_json_with(app.clone(), vacation).await.1,
        json!({"enableAutoReply": false})
    );
    // A label the account does not have is refused, like Gmail's
    // invalid label id; a created one is accepted.
    let unknown =
        json!({"criteria": {"subject": "reports"}, "action": {"addLabelIds": ["Label_reports"]}});
    let (status, _) = post_json(app.clone(), filters, unknown).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, label) = post_json(
        app.clone(),
        "/gmail/v1/users/me/labels",
        json!({"name": "Reports"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let filter = json!({"criteria": {"subject": "reports", "hasAttachment": true, "query": "label:Label_reports"}, "action": {"removeLabelIds": ["INBOX"], "addLabelIds": [label["id"]]}});
    let (status, created) = post_json(app.clone(), filters, filter).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["criteria"]["query"], "label:Label_reports");
    assert_eq!(
        get_json_with(app.clone(), filters).await.1,
        json!({"filter": [created]})
    );
    let (status, _) = post_json(
        app.clone(),
        filters,
        json!({"criteria": {}, "action": {"addLabelIds": ["DRAFT"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let id = created["id"].as_str().unwrap();
    assert_eq!(
        write_json(
            app.clone(),
            "DELETE",
            &format!("{filters}/{id}"),
            Value::Null
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_json_with(app.clone(), filters).await.1,
        json!({"filter": []})
    );

    let setting =
        json!({"enableAutoReply": true, "responseSubject": "Away", "startTime": "1700000000000"});
    assert_eq!(
        write_json(app.clone(), "PUT", vacation, setting.clone()).await,
        (StatusCode::OK, setting.clone())
    );
    assert_eq!(
        write_json(
            app.clone(),
            "PUT",
            vacation,
            json!({"enableAutoReply": "yes"})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(get_json_with(app.clone(), vacation).await.1, setting);
    let (_, draft) = post_json(
        app.clone(),
        "/gmail/v1/users/me/drafts",
        json!({
            "message": {"raw": b64url(b"To: bob@example.com\r\n\r\nBody.")}
        }),
    )
    .await;
    let draft_url = format!(
        "/gmail/v1/users/me/drafts/{}",
        draft["id"].as_str().unwrap()
    );
    assert_eq!(
        post_json(app.clone(), filters, json!({"criteria": {}, "action": {}}))
            .await
            .0,
        StatusCode::OK
    );
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState {
        shared,
        submission_log: Default::default(),
        base_url: "http://localhost".into(),
    });
    assert_eq!(
        post_json(admin, "/test/fixture/reset", Value::Null).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get_json_with(app.clone(), &draft_url).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_json_with(app.clone(), filters).await.1,
        json!({"filter": []})
    );
    assert_eq!(
        get_json_with(app, vacation).await.1,
        json!({"enableAutoReply": false})
    );
}

#[tokio::test]
async fn gmail_draft_send_override_preserves_draft_and_uses_quoted_http_status() {
    use serde_json::json;

    let app = router_with_lua_scenario(
        r#"
        fixture({ name = "draft-override" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "drafts", name = "Drafts", role = "drafts" })
        mailbox({ id = "sent", name = "Sent", role = "sent" })
        on("gmail", "send_draft", function(req)
            if req.call_index == 1 then
                return {status = 429, message = req.draft_id}
            end
            if req.call_index == 2 then
                return {status = "429", message = req.draft_id}
            end
        end)
    "#,
    );
    let (_, draft) = post_json(
        app.clone(),
        "/gmail/v1/users/me/drafts",
        json!({
            "message": {"raw": b64url(b"To: bob@example.com\r\n\r\nBody.")}
        }),
    )
    .await;
    let id = draft["id"].as_str().unwrap();
    let send = "/gmail/v1/users/me/drafts/send";
    for expected in [StatusCode::BAD_REQUEST, StatusCode::TOO_MANY_REQUESTS] {
        let (status, body) = post_json(app.clone(), send, json!({"id": id})).await;
        assert_eq!(status, expected);
        assert_eq!(body["error"]["message"], id);
        assert_eq!(
            get_json_with(app.clone(), &format!("/gmail/v1/users/me/drafts/{id}"))
                .await
                .1,
            draft
        );
    }
    let (status, sent) = post_json(app, send, json!({"id": id})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent["threadId"], draft["message"]["threadId"]);
}

/// Ids of one list page (`messages` or `threads`), in wire order.
async fn listed(app: saehrimnir::web::Router, uri: &str, key: &str) -> Vec<String> {
    let (status, v) = get_json_with(app, uri).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {v}");
    let ids: Vec<String> = v[key]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| x["id"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(v["resultSizeEstimate"], ids.len(), "{uri}: {v}");
    ids
}

#[tokio::test]
async fn include_spam_trash_off_lists_spam_and_trash_only_when_the_query_opens_them() {
    let handle = bulk_fixture();
    let app = bulk_router(&handle);
    let m = "/gmail/v1/users/me/messages";
    let everyday = ["msg-3", "msg-2", "msg-1"];
    let all = ["msg-trash", "msg-spam", "msg-3", "msg-2", "msg-1"];
    assert_eq!(listed(app.clone(), m, "messages").await, everyday);
    let off = format!("{m}?includeSpamTrash=false");
    assert_eq!(listed(app.clone(), &off, "messages").await, everyday);
    let on = format!("{m}?includeSpamTrash=true");
    assert_eq!(listed(app.clone(), &on, "messages").await, all);
    for (q, want) in [
        ("in:spam", vec!["msg-spam"]),
        ("in:trash", vec!["msg-trash"]),
        ("in:anywhere", all.to_vec()),
        ("-in:spam", everyday.to_vec()),
        ("-(-in:spam)", vec!["msg-spam"]),
        // Opening Spam does not open Trash, whatever branch matches.
        ("in:spam OR subject:old", vec!["msg-spam"]),
        ("label:spam", vec!["msg-spam"]),
    ] {
        let uri = format!("{m}?q={}", enc(q));
        assert_eq!(listed(app.clone(), &uri, "messages").await, want, "{q}");
    }
    // Threads follow the same base.
    let t = "/gmail/v1/users/me/threads";
    assert_eq!(
        listed(app.clone(), t, "threads").await,
        ["thread-3", "thread-2", "thread-1"]
    );
    let uri = format!("{t}?q={}", enc("in:trash"));
    assert_eq!(listed(app.clone(), &uri, "threads").await, ["thread-trash"]);

    // A message in both Spam and Trash needs both opened.
    let (status, v) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/msg-spam/modify",
        serde_json::json!({ "addLabelIds": ["TRASH"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let uri = format!("{m}?q={}", enc("in:spam"));
    assert!(listed(app.clone(), &uri, "messages").await.is_empty());
    let uri = format!("{m}?q={}", enc("in:spam in:trash"));
    assert_eq!(listed(app.clone(), &uri, "messages").await, ["msg-spam"]);
}

#[tokio::test]
async fn include_spam_trash_off_takes_the_thread_summary_from_listed_messages_only() {
    let scenario = r#"
        fixture({ name = "summary", state = "s-0" })
        account({ id = "account-1", name = "test@example.com", primary = true })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
        mailbox({ id = "mb-trash", name = "Trash", role = "trash", sort_order = 1 })
        email({ id = "old", thread_id = "t", mailbox_ids = { "mb-inbox" },
            keywords = { "$seen" }, received_at = "2026-04-01T09:00:00Z",
            from = "a@example.com", to = { "test@example.com" },
            subject = "Hello", body_text = "Visible body.",
            message_id = { "<old@example.com>" } })
        email({ id = "new", thread_id = "t", mailbox_ids = { "mb-trash" },
            keywords = { "$seen" }, received_at = "2026-04-02T09:00:00Z",
            from = "a@example.com", to = { "test@example.com" },
            subject = "Re: Hello", body_text = "Trashed body.",
            message_id = { "<new@example.com>" } })
    "#;
    let handle = SharedHandles::for_test(lua::load_source(scenario, "@summary").unwrap());
    let app = bulk_router(&handle);
    let (_, v) = get_json_with(app.clone(), "/gmail/v1/users/me/threads").await;
    assert_eq!(v["threads"][0]["snippet"], "Visible body.");
    let (_, v) = get_json_with(app, "/gmail/v1/users/me/threads?includeSpamTrash=true").await;
    assert_eq!(v["threads"][0]["snippet"], "Trashed body.");
}

fn label_scenario() -> SharedHandles {
    label_scenario_with("")
}

fn label_scenario_with(settings: &str) -> SharedHandles {
    let scenario = r#"
        fixture({ name = "labels", state = "l-0" })
        account({ id = "account-1", name = "test@example.com", primary = true })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
        mailbox({ id = "mb-archive", name = "Archive", role = "archive", sort_order = 1 })
        mailbox({ id = "dup", name = "Duplicate", sort_order = 2 })
        email({ id = "a", thread_id = "ta", mailbox_ids = { "mb-inbox" },
            keywords = { "$seen", "project" }, received_at = "2026-04-01T09:00:00Z",
            from = "a@example.com", to = { "test@example.com" },
            subject = "A", body_text = "A.", message_id = { "<a@example.com>" } })
        email({ id = "b", thread_id = "tb", mailbox_ids = { "mb-inbox" },
            keywords = { "$seen", "dup" }, received_at = "2026-04-01T10:00:00Z",
            from = "b@example.com", to = { "test@example.com" },
            subject = "B", body_text = "B.", message_id = { "<b@example.com>" } })
        email({ id = "c", thread_id = "tc", mailbox_ids = { "mb-inbox", "dup" },
            keywords = { "$seen", "dup" }, received_at = "2026-04-01T11:00:00Z",
            from = "c@example.com", to = { "test@example.com" },
            subject = "C", body_text = "C.", message_id = { "<c@example.com>" } })
    "#;
    SharedHandles::for_test(
        lua::load_source(&format!("{scenario}\n{settings}"), "@labels").unwrap(),
    )
}

async fn has_label(app: saehrimnir::web::Router, id: &str, label: &str) -> bool {
    message_labels(app, id).await.iter().any(|l| l == label)
}

fn user_labels(list: &Value) -> Vec<(String, String)> {
    list["labels"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["type"] == "user")
        .map(|l| {
            (
                l["id"].as_str().unwrap().to_string(),
                l["name"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn user_labels_are_one_durable_identity_per_id() {
    use serde_json::json;
    let handle = label_scenario();
    let app = bulk_router(&handle);
    let labels = "/gmail/v1/users/me/labels";
    let modify = |id: &str| format!("/gmail/v1/users/me/messages/{id}/modify");

    // A roleless mailbox and a keyword with the same suffix list once,
    // under the mailbox name.
    let (_, list) = get_json_with(app.clone(), labels).await;
    assert_eq!(
        user_labels(&list),
        [
            ("Label_dup".to_string(), "Duplicate".to_string()),
            ("Label_project".to_string(), "project".to_string()),
        ]
    );

    // A misspelt suffix is an invalid label, not a new one.
    let (status, _) = post_json(
        app.clone(),
        &modify("a"),
        json!({ "addLabelIds": ["Label_projcet"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A keyword label outlives its last carrier and stays writable.
    let (status, _) = post_json(
        app.clone(),
        &modify("a"),
        json!({ "removeLabelIds": ["Label_project"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = get_json_with(app.clone(), labels).await;
    assert!(
        user_labels(&list)
            .iter()
            .any(|(id, _)| id == "Label_project")
    );
    let (status, _) = post_json(
        app.clone(),
        &modify("b"),
        json!({ "addLabelIds": ["Label_project"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(has_label(app.clone(), "b", "Label_project").await);

    // Adding a label the message already projects (through the keyword)
    // is a no-op: it is not also filed into the mailbox.
    let before = handle.fixture.read().unwrap().gmail_history_id("account-1");
    let (status, _) = post_json(
        app.clone(),
        &modify("b"),
        json!({ "addLabelIds": ["Label_dup"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mailbox_ids(&handle.fixture, "b"), ["mb-inbox"]);
    assert_eq!(
        handle.fixture.read().unwrap().gmail_history_id("account-1"),
        before
    );

    // Removing it clears both backings, so the label really leaves.
    let (status, _) = post_json(
        app.clone(),
        &modify("c"),
        json!({ "removeLabelIds": ["Label_dup"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!has_label(app.clone(), "c", "Label_dup").await);
    assert_eq!(mailbox_ids(&handle.fixture, "c"), ["mb-inbox"]);

    // A keyword-only label renames and recolors through labels.patch,
    // and label: search answers to the new name.
    let (status, patched) = write_json(
        app.clone(),
        "PATCH",
        &format!("{labels}/Label_project"),
        json!({ "name": "Projects", "color": { "textColor": "#000000", "backgroundColor": "#ffffff" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "Projects");
    assert_eq!(patched["color"]["backgroundColor"], "#ffffff");
    let uri = format!("/gmail/v1/users/me/messages?q={}", enc("label:projects"));
    assert_eq!(listed(app.clone(), &uri, "messages").await, ["b"]);

    // Deleting it strips every carrier and retires the label.
    let (status, _) = write_json(
        app.clone(),
        "DELETE",
        &format!("{labels}/Label_project"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!has_label(app.clone(), "b", "Label_project").await);
    let (_, list) = get_json_with(app.clone(), labels).await;
    assert!(
        !user_labels(&list)
            .iter()
            .any(|(id, _)| id == "Label_project")
    );
    let (status, _) = post_json(
        app.clone(),
        &modify("b"),
        json!({ "addLabelIds": ["Label_project"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_keyword_written_by_another_protocol_registers_a_durable_label() {
    let handle = label_scenario();
    let app = bulk_router(&handle);
    {
        let mut fix = handle.fixture.write().unwrap();
        let _ = fix.mutate(|f| {
            let e = f.emails.iter_mut().find(|e| e.id == "a").unwrap();
            e.keywords.push("travel".into());
            saehrimnir::fixture::MutationDiff {
                email_updated: vec!["a".into()],
                ..Default::default()
            }
        });
        let _ = fix.mutate(|f| {
            let e = f.emails.iter_mut().find(|e| e.id == "a").unwrap();
            e.keywords.retain(|k| k != "travel");
            saehrimnir::fixture::MutationDiff {
                email_updated: vec!["a".into()],
                ..Default::default()
            }
        });
    }
    let (_, list) = get_json_with(app, "/gmail/v1/users/me/labels").await;
    assert!(
        user_labels(&list)
            .iter()
            .any(|(id, _)| id == "Label_travel")
    );
}

#[tokio::test]
async fn thread_and_batch_modify_refuse_the_whole_request_before_any_change() {
    let scenario = r#"
        fixture({ name = "partial", state = "p-0" })
        account({ id = "account-1", name = "test@example.com", primary = true })
        mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
        mailbox({ id = "keep", name = "Keep", sort_order = 1 })
        email({ id = "first", thread_id = "t", mailbox_ids = { "mb-inbox", "keep" },
            keywords = { "$seen" }, received_at = "2026-04-01T09:00:00Z",
            from = "a@example.com", to = { "test@example.com" },
            subject = "T", body_text = "1.", message_id = { "<1@example.com>" } })
        email({ id = "second", thread_id = "t", mailbox_ids = { "mb-inbox" },
            keywords = { "$seen" }, received_at = "2026-04-01T10:00:00Z",
            from = "a@example.com", to = { "test@example.com" },
            subject = "Re: T", body_text = "2.", message_id = { "<2@example.com>" } })
    "#;
    let handle = SharedHandles::for_test(lua::load_source(scenario, "@partial").unwrap());
    let app = bulk_router(&handle);
    let patch = serde_json::json!({ "removeLabelIds": ["INBOX"] });
    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/threads/t/modify",
        patch.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let mut batch = patch;
    batch["ids"] = serde_json::json!(["first", "second"]);
    let (status, _) = post_json(
        app.clone(),
        "/gmail/v1/users/me/messages/batchModify",
        batch,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // `first` could have been applied alone; it was not.
    assert_eq!(mailbox_ids(&handle.fixture, "first"), ["keep", "mb-inbox"]);
    assert_eq!(mailbox_ids(&handle.fixture, "second"), ["mb-inbox"]);
    assert_eq!(
        handle.fixture.read().unwrap().gmail_history_id("account-1"),
        1
    );
}

#[tokio::test]
async fn gmail_write_verbs_consult_lua_hooks_before_any_change() {
    use serde_json::json;
    let scenario = format!(
        "{}{}",
        std::fs::read_to_string("fixtures/gmail-bulk-move.lua").unwrap(),
        r#"
        local fail = function(req)
            local seen = req.account_id
            local single = { "message_id", "thread_id", "label_id" }
            for i = 1, #single do
                local v = req[single[i]]
                if v ~= nil and v ~= "" then seen = seen .. " " .. v end
            end
            local lists = { "ids", "add_label_ids", "remove_label_ids" }
            for i = 1, #lists do
                local list = req[lists[i]]
                if list ~= nil then
                    for j = 1, #list do seen = seen .. " " .. list[j] end
                end
            end
            return { status = "503", message = seen }
        end
        local verbs = { "modify_message", "modify_thread", "delete_thread",
            "batch_modify", "batch_delete", "send_message", "create_label",
            "patch_label", "delete_label", "watch", "stop" }
        for i = 1, #verbs do
            on("gmail", verbs[i], fail)
        end
        "#
    );
    let (fixture, dispatcher) = lua::load_source_with_dispatcher(&scenario, "@hooks").unwrap();
    let handle = SharedHandles::for_test(fixture);
    let app = gmail::router(
        gmail::AppState::for_test(handle.clone()).with_dispatcher(Arc::new(dispatcher)),
    );
    let me = "/gmail/v1/users/me";
    for (method, path, body, expected) in [
        (
            "POST",
            format!("{me}/messages/msg-1/modify"),
            json!({ "addLabelIds": ["TRASH"] }),
            "account-1 msg-1 TRASH",
        ),
        (
            "POST",
            format!("{me}/threads/thread-1/modify"),
            json!({ "removeLabelIds": ["INBOX"] }),
            "account-1 thread-1 INBOX",
        ),
        (
            "DELETE",
            format!("{me}/threads/thread-1"),
            Value::Null,
            "account-1 thread-1",
        ),
        (
            "POST",
            format!("{me}/messages/batchModify"),
            json!({ "ids": ["msg-1", "msg-2"], "addLabelIds": ["STARRED"] }),
            "account-1 msg-1 msg-2 STARRED",
        ),
        (
            "POST",
            format!("{me}/messages/batchDelete"),
            json!({ "ids": ["msg-2"] }),
            "account-1 msg-2",
        ),
        (
            "POST",
            format!("{me}/messages/send"),
            json!({ "raw": b64url(b"To: x@example.com\r\n\r\nHi.") }),
            "account-1",
        ),
        (
            "POST",
            format!("{me}/labels"),
            json!({ "name": "New" }),
            "account-1",
        ),
        (
            "PATCH",
            format!("{me}/labels/Label_mb-work"),
            json!({ "name": "Renamed" }),
            "account-1 Label_mb-work",
        ),
        (
            "DELETE",
            format!("{me}/labels/Label_mb-work"),
            Value::Null,
            "account-1 Label_mb-work",
        ),
        (
            "POST",
            format!("{me}/watch"),
            json!({ "topicName": "projects/p/topics/t" }),
            "account-1",
        ),
        ("POST", format!("{me}/stop"), Value::Null, "account-1"),
    ] {
        let (status, v) = write_json(app.clone(), method, &path, body).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}: {v}"
        );
        assert_eq!(v["error"]["message"], expected, "{method} {path}");
    }
    for (target, body, expected) in [
        (
            "messages/msg-1/modify",
            json!({ "addLabelIds": vec!["TRASH"; 101] }),
            format!("account-1 msg-1{}", " TRASH".repeat(101)),
        ),
        (
            "threads/thread-1/modify",
            json!({ "removeLabelIds": vec!["INBOX"; 101] }),
            format!("account-1 thread-1{}", " INBOX".repeat(101)),
        ),
        (
            "messages/batchModify",
            json!({ "ids": vec!["msg-1"; 1001] }),
            format!("account-1{}", " msg-1".repeat(1001)),
        ),
    ] {
        let (status, body) = post_json(app.clone(), &format!("{me}/{target}"), body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{target}: {body}");
        assert_eq!(body["error"]["message"], expected);
    }
    let fix = handle.fixture.read().unwrap();
    assert_eq!(
        fix.gmail_history_id("account-1"),
        1,
        "no hooked write landed"
    );
    assert!(
        fix.mailboxes
            .iter()
            .any(|m| m.id == "mb-work" && m.name == "Work")
    );
    assert_eq!(fix.emails.len(), 5);
}

#[tokio::test]
async fn nested_labels_round_trip_and_refuse_conflicting_renames() {
    let handle = label_scenario();
    let app = bulk_router(&handle);
    let labels = "/gmail/v1/users/me/labels";
    for name in ["A", "B", "A/X", "B/X", "Missing/a~b"] {
        let (status, label) =
            post_json(app.clone(), labels, serde_json::json!({ "name": name })).await;
        assert_eq!(status, StatusCode::OK, "{label}");
        assert_eq!(label["name"], name);
    }
    let (_, list) = get_json_with(app.clone(), labels).await;
    let listed = user_labels(&list);
    let (child_id, _) = listed.iter().find(|(_, name)| name == "A/X").unwrap();
    let uri = format!("{labels}/{child_id}");
    let (status, _) = write_json(
        app.clone(),
        "PATCH",
        &uri,
        serde_json::json!({ "name": "B/x" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, patched) = write_json(
        app.clone(),
        "PATCH",
        &uri,
        serde_json::json!({ "name": "B/Y" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "B/Y");
    assert_eq!(patched["id"], child_id.as_str());
    let suffix = child_id.strip_prefix("Label_").unwrap();
    let fix = handle.fixture.read().unwrap();
    let mailbox = fix.mailbox_by_id(suffix).unwrap();
    assert_eq!(mailbox.name, "Y");
    assert_eq!(
        fix.mailbox_by_id(mailbox.parent_id.as_deref().unwrap())
            .unwrap()
            .name,
        "B"
    );
}
