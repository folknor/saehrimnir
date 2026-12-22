#![allow(clippy::unwrap_used)]
#![allow(clippy::cast_possible_truncation)]

//! Integration tests for the provider push surfaces (JMAP WebSocket
//! `StateChange`, Gmail Cloud Pub/Sub, Graph webhooks) and IMAP
//! selected-mailbox updates during IDLE and at command boundaries.
//!
//! Each test wires one `SharedHandles` into all three protocol routers
//! (so the subscribe endpoint on one listener and the state-mutation
//! trigger on the JMAP `/test/fixture/step` listener share one
//! `PushHub`), registers a subscriber, drives a mutation through the
//! existing `/test/fixture/step` path, and asserts the push fired with
//! the real wire shape. Mirrors the `tests/step.rs` style.

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{gmail, graph, imap, lua, routes, smtp};
use tokio::sync::watch;

/// Build the JMAP / Gmail / Graph routers over one shared handle bag so
/// a watch / subscription registered on one and a step driven on
/// another hit the same `PushHub`.
fn routers() -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    SharedHandles,
) {
    let path = std::path::Path::new("fixtures/jmap-incremental.lua");
    let source = std::fs::read_to_string(path).unwrap();
    let chunk = format!("@{}", path.display());
    let fix = lua::load_source_with_dir(&source, &chunk, path.parent().unwrap()).unwrap();
    routers_for(fix)
}

/// Same three-router bag over a TOML fixture.
fn routers_toml(
    path: &str,
) -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    SharedHandles,
) {
    routers_for(saehrimnir::fixture::load(std::path::Path::new(path)).unwrap())
}

fn routers_for(
    fix: saehrimnir::fixture::Fixture,
) -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    SharedHandles,
) {
    let shared = SharedHandles::for_test(fix);
    let jmap = routes::router(routes::AppState {
        shared: shared.clone(),
        submission_log: smtp::SubmissionLog::default(),
        base_url: "http://localhost".into(),
    });
    let gmail_app = gmail::router(gmail::AppState {
        shared: shared.clone(),
    });
    let graph_app = graph::router(graph::AppState {
        shared: shared.clone(),
    });
    (jmap, gmail_app, graph_app, shared)
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get(router: &saehrimnir::web::Router, uri: &str) -> Value {
    let resp = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
    body_json(resp).await
}

async fn post(
    router: &saehrimnir::web::Router,
    uri: &str,
    body: Value,
) -> saehrimnir::web::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// Drive one `/test/fixture/step` against the JMAP listener.
async fn step(jmap: &saehrimnir::web::Router, expect: &str) {
    let resp = post(jmap, "/test/fixture/step", json!({ "expect": expect })).await;
    assert_eq!(resp.status(), StatusCode::OK, "step {expect}");
}

/// Minimal RFC 4648 standard-base64 decoder for asserting on the
/// Pub/Sub `message.data` payload.
fn base64_decode(s: &str) -> Vec<u8> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let chars: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::new();
    for chunk in chars.chunks(4) {
        let mut n = 0u32;
        let mut bits = 0;
        for &c in chunk {
            n = (n << 6) | val(c).unwrap();
            bits += 6;
        }
        // Drop the low padding bits, emit whole bytes high-first.
        let bytes = bits / 8;
        n >>= bits % 8;
        for i in (0..bytes).rev() {
            out.push(((n >> (i * 8)) & 0xff) as u8);
        }
    }
    out
}

#[tokio::test]
async fn jmap_websocket_statechange_fires_on_step() {
    let (jmap, _gmail, _graph, shared) = routers();

    // Register a push listener for account-1 (what the WebSocket
    // upgrade handler does internally on connect).
    let mut rx = shared.push.register_jmap_ws("account-1".to_string());

    // Step 1 creates email-003 in account-1, advancing its state.
    step(&jmap, "new").await;

    // The StateChange frame reaches the registered listener.
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("push frame should arrive within timeout")
        .expect("channel open");
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["@type"], "StateChange");
    let changed = &frame["changed"]["account-1"];
    assert_eq!(changed["Email"], "inc-0.1");
    assert_eq!(changed["Mailbox"], "inc-0.1");
    assert_eq!(changed["Thread"], "inc-0.1");
    // Single-account, mail-only fixture: no calendar / contact keys.
    assert!(changed.get("CalendarEvent").is_none());
    assert!(changed.get("ContactCard").is_none());

    // The same frame is in the observability log.
    let log = get(&jmap, "/test/push/jmap").await;
    assert_eq!(log.as_array().unwrap().len(), 1);
    assert_eq!(log[0]["changed"]["account-1"]["Email"], "inc-0.1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_graph_and_admin_writes_publish_in_commit_order() {
    let (jmap, gmail, graph, shared) = routers();
    let mut ws = shared.push.register_jmap_ws("account-1".to_string());
    let mut idle = shared.push.register_imap_idle("account-1".to_string());
    assert_eq!(
        post(
            &gmail,
            "/gmail/v1/users/me/watch",
            json!({
                "topicName": "projects/p/topics/mail"
            })
        )
        .await
        .status(),
        StatusCode::OK,
    );

    let mut writes = tokio::task::JoinSet::new();
    for index in 0..12 {
        let graph = graph.clone();
        writes.spawn(async move {
            let response = post(
                &graph,
                "/v1.0/me/mailFolders",
                json!({
                    "displayName": format!("Folder {index}")
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::CREATED);
        });
    }
    let admin = jmap.clone();
    writes.spawn(async move { step(&admin, "new").await });
    while let Some(result) = writes.join_next().await {
        result.unwrap();
    }

    let log = shared.push.jmap_log();
    assert_eq!(log.len(), 13);
    for (index, frame) in log.iter().enumerate() {
        assert_eq!(
            frame["changed"]["account-1"]["Email"],
            format!("inc-0.{}", index + 1)
        );
        assert_eq!(
            serde_json::from_str::<Value>(&ws.try_recv().unwrap()).unwrap(),
            *frame
        );
        idle.try_recv().unwrap();
    }
    assert!(ws.try_recv().is_err());
    assert!(idle.try_recv().is_err());
    // Only the message delivery advances Gmail history with content.
    assert_eq!(shared.push.pubsub_messages().len(), 2);

    let rejected = post(
        &graph,
        "/v1.0/me/messages/missing-message/move",
        json!({
            "destinationId": "mb-archive",
        }),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
    assert_eq!(shared.push.jmap_log().len(), 13);

    let subscription = create_subscription(&graph, "me/messages", "direct-write").await;
    let moved = post(
        &graph,
        "/v1.0/me/messages/email-001/move",
        json!({
            "destinationId": "mb-archive",
        }),
    )
    .await;
    assert_eq!(moved.status(), StatusCode::CREATED);
    assert_eq!(shared.push.jmap_log().len(), 14);
    assert_eq!(shared.push.pubsub_messages().len(), 3);
    let notifications = shared.push.graph_log();
    assert_eq!(notifications.len(), 1);
    let change = &notifications[0]["body"]["value"][0];
    assert_eq!(change["subscriptionId"], subscription);
    assert_eq!(change["changeType"], "updated");
    assert_eq!(change["resourceData"]["id"], "email-001");
}

#[tokio::test]
async fn jmap_session_advertises_websocket_capability() {
    let (jmap, _gmail, _graph, _shared) = routers();
    let session = get(&jmap, "/jmap/session").await;
    let cap = &session["capabilities"]["urn:ietf:params:jmap:websocket"];
    assert_eq!(cap["supportsPush"], true);
    assert_eq!(cap["url"], "ws://localhost/jmap/ws");
}

#[tokio::test]
async fn gmail_pubsub_publishes_on_step_after_watch() {
    let (jmap, gmail_app, _graph, _shared) = routers();

    // A client subscribes via users.watch.
    let resp = post(
        &gmail_app,
        "/gmail/v1/users/me/watch",
        json!({ "topicName": "projects/p/topics/mail", "labelIds": ["INBOX"] }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let watch = body_json(resp).await;
    // Baseline historyId is 1 (counter 0 + 1).
    assert_eq!(watch["historyId"], "1");
    assert!(watch.get("expiration").is_some());

    let messages = get(&jmap, "/test/gmail/pubsub/messages").await;
    let messages = messages.as_array().unwrap();
    assert_eq!(messages.len(), 1);
    let initial = &messages[0];
    assert_eq!(initial["subscription"], "projects/p/subscriptions/mail");
    let data = initial["message"]["data"].as_str().unwrap();
    let decoded: Value = serde_json::from_slice(&base64_decode(data)).unwrap();
    assert_eq!(decoded["emailAddress"], "test@example.com");
    assert_eq!(decoded["historyId"].to_string(), watch["historyId"]);

    // A mutation advances account-1's state -> a Pub/Sub push is
    // published onto the mock source.
    step(&jmap, "new").await;

    let msgs = get(&jmap, "/test/gmail/pubsub/messages").await;
    let msgs = msgs.as_array().unwrap();
    assert_eq!(
        msgs.len(),
        2,
        "one notification each for registration and mutation"
    );
    let env = &msgs[1];
    assert_eq!(env["subscription"], "projects/p/subscriptions/mail");
    let data = env["message"]["data"].as_str().unwrap();
    let decoded: Value = serde_json::from_slice(&base64_decode(data)).unwrap();
    assert_eq!(decoded["emailAddress"], "test@example.com");
    // historyId advanced to 2 (counter 1 + 1) after the mutation.
    assert_eq!(decoded["historyId"], 2);

    let renewed = post(
        &gmail_app,
        "/gmail/v1/users/me/watch",
        json!({ "topicName": "projects/p/topics/renewed" }),
    )
    .await;
    assert_eq!(renewed.status(), StatusCode::OK);
    assert_eq!(body_json(renewed).await["historyId"], "2");
    let messages = get(&jmap, "/test/gmail/pubsub/messages").await;
    let messages = messages.as_array().unwrap();
    assert_eq!(messages.len(), 3);
    let initial = &messages[2];
    assert_eq!(initial["subscription"], "projects/p/subscriptions/renewed");
    let data = initial["message"]["data"].as_str().unwrap();
    let decoded: Value = serde_json::from_slice(&base64_decode(data)).unwrap();
    assert_eq!(decoded["historyId"], 2);
}

#[tokio::test]
async fn gmail_watch_filters_message_history() {
    for (watch, counts) in [
        (json!({"labelIds": ["STARRED"]}), [1, 2, 2, 3]),
        (
            json!({"labelIds": ["INBOX"], "labelFilterBehavior": "include"}),
            [2, 3, 4, 5],
        ),
        (
            json!({"labelIds": ["INBOX"], "labelFilterBehavior": "exclude"}),
            [1, 1, 1, 1],
        ),
        (
            json!({"labelIds": ["STARRED"], "labelFilterAction": "exclude"}),
            [2, 2, 3, 3],
        ),
        (
            json!({"labelIds": [], "labelFilterBehavior": "exclude"}),
            [2, 3, 4, 5],
        ),
    ] {
        let (jmap, gmail, _, _) = routers();
        let sink = "/test/gmail/pubsub/messages";
        let response = post(&gmail, "/gmail/v1/users/me/watch", watch.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(get(&jmap, sink).await.as_array().unwrap().len(), 1);
        for (name, count) in ["new", "change", "delete", "move"].into_iter().zip(counts) {
            step(&jmap, name).await;
            assert_eq!(
                get(&jmap, sink).await.as_array().unwrap().len(),
                count,
                "after {name} with {watch}"
            );
        }
    }
}

#[tokio::test]
async fn gmail_watch_quirks_control_registration_and_changes_independently() {
    for silent in [false, true] {
        for unfiltered in [false, true] {
            let source = format!(
                "{}\nquirks({{ gmail = {{ silent_watch = {silent}, unfiltered_watch = {unfiltered} }} }})",
                include_str!("../fixtures/jmap-incremental.lua")
            );
            let (admin, gmail, _, shared) =
                routers_for(lua::load_source(&source, "@watch").unwrap());
            let sink = "/test/gmail/pubsub/messages";
            for n in 1..=2 {
                let response = post(
                    &gmail,
                    "/gmail/v1/users/me/watch",
                    json!({"labelIds":["STARRED"]}),
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    get(&admin, sink).await.as_array().unwrap().len(),
                    if silent { 0 } else { n }
                );
            }
            let watch = shared.push.gmail_watch_get("account-1").unwrap();
            assert_eq!(watch.label_ids, ["STARRED"]);
            step(&admin, "new").await;
            let count = usize::from(!silent) * 2 + usize::from(unfiltered);
            assert_eq!(get(&admin, sink).await.as_array().unwrap().len(), count);
            step(&admin, "change").await;
            assert_eq!(get(&admin, sink).await.as_array().unwrap().len(), count + 1);
        }
    }
}

#[tokio::test]
async fn gmail_no_pubsub_without_watch() {
    let (jmap, _gmail, _graph, _shared) = routers();
    // No watch registered: a mutation publishes nothing.
    step(&jmap, "new").await;
    let msgs = get(&jmap, "/test/gmail/pubsub/messages").await;
    assert!(msgs.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn gmail_stop_cancels_watch() {
    let (jmap, gmail_app, _graph, _shared) = routers();
    post(
        &gmail_app,
        "/gmail/v1/users/me/watch",
        json!({ "topicName": "projects/p/topics/mail" }),
    )
    .await;
    let resp = post(&gmail_app, "/gmail/v1/users/me/stop", json!({})).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // After stop, only the notification from registration remains.
    step(&jmap, "new").await;
    let msgs = get(&jmap, "/test/gmail/pubsub/messages").await;
    assert_eq!(msgs.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn graph_validation_token_is_echoed() {
    let (_jmap, _gmail, graph_app, _shared) = routers();
    let resp = graph_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1.0/subscriptions?validationToken=abc-123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct.starts_with("text/plain"), "content-type was {ct}");
    let bytes = resp.into_body().bytes().await.unwrap();
    assert_eq!(&bytes[..], b"abc-123");
}

#[tokio::test]
async fn graph_webhook_notification_fires_on_step() {
    let (jmap, _gmail, graph_app, _shared) = routers();

    // Create a subscription bound to a (deliberately dead) loopback URL
    // so delivery is best-effort; the observability log proves the
    // notification fired with the right wire shape + clientState.
    let resp = post(
        &graph_app,
        "/v1.0/subscriptions",
        json!({
            "resource": "me/messages",
            "changeType": "created,updated,deleted",
            "notificationUrl": "http://127.0.0.1:9/none",
            "clientState": "secret-state-xyz",
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    let sub_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["clientState"], "secret-state-xyz");

    // Step 1 (create) advances account-1's state.
    step(&jmap, "new").await;

    let log = get(&jmap, "/test/push/graph").await;
    let log = log.as_array().unwrap();
    assert_eq!(log.len(), 1, "one notification emitted");
    let entry = &log[0];
    assert_eq!(entry["notification_url"], "http://127.0.0.1:9/none");
    let note = &entry["body"]["value"][0];
    assert_eq!(note["subscriptionId"], sub_id);
    assert_eq!(note["clientState"], "secret-state-xyz");
    assert_eq!(note["resource"], "me/messages");
    assert_eq!(note["changeType"], "created");
    assert_eq!(note["resourceData"]["id"], "email-003");
}

#[tokio::test]
async fn graph_webhook_delivers_to_loopback_endpoint() {
    let (jmap, _gmail, graph_app, _shared) = routers();

    // Stand up a one-shot loopback receiver and register it as the
    // subscription's notificationUrl, then assert the change-
    // notification carries the subscription's clientState.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let receiver = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        // Read until we have headers + the declared body.
        loop {
            let mut tmp = [0u8; 1024];
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                let len: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    let body = buf[pos + 4..pos + 4 + len].to_vec();
                    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .unwrap();
                    return body;
                }
            }
        }
        Vec::new()
    });

    let url = format!("http://127.0.0.1:{port}/notify");
    let resp = post(
        &graph_app,
        "/v1.0/subscriptions",
        json!({
            "resource": "me/messages",
            "notificationUrl": url,
            "clientState": "loopback-state",
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    step(&jmap, "new").await;

    let body = tokio::time::timeout(std::time::Duration::from_secs(3), receiver)
        .await
        .expect("loopback receiver should get the POST")
        .unwrap();
    let note: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(note["value"][0]["clientState"], "loopback-state");
    assert_eq!(note["value"][0]["resource"], "me/messages");
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Read from the duplex client until `needle` appears in the
/// accumulated bytes (or a timeout fires), returning everything read.
async fn read_until(client: &mut tokio::io::DuplexStream, needle: &str) -> String {
    let mut acc = String::new();
    let mut buf = [0u8; 1024];
    loop {
        if acc.contains(needle) {
            break;
        }
        let r =
            tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut buf)).await;
        let n = match r {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => panic!("read error: {e}"),
            Err(_) => panic!("timed out waiting for {needle:?}; got so far: {acc:?}"),
        };
        if n == 0 {
            break;
        }
        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    acc
}

// ── Personal + shared + public namespaces ───────────────────────────
//
// `fixtures/push-namespaces.toml` stages all three at once: a personal
// mailbox, a shared mailbox (owned by a second account and granted to
// the personal one via `[[acl]]`), and an org-wide public folder. The
// contract under test is that the shared and public resources do not
// disturb personal push.

/// Await a frame that must NOT arrive.
async fn expect_no_frame(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) {
    let r = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await;
    assert!(
        r.is_err(),
        "a mutation in another account must not push this one: {r:?}"
    );
}

async fn create_subscription(
    graph_app: &saehrimnir::web::Router,
    resource: &str,
    client_state: &str,
) -> String {
    let resp = post(
        graph_app,
        "/v1.0/subscriptions",
        json!({
            "resource": resource,
            "changeType": "created,updated,deleted",
            "notificationUrl": "http://127.0.0.1:9/none",
            "clientState": client_state,
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED, "subscribe {resource}");
    body_json(resp).await["id"].as_str().unwrap().to_string()
}

/// With personal, shared and public resources staged together, a state
/// advance pushes exactly the account it touched, over every transport,
/// and the public-folder subscription is excluded from the fan-out
/// rather than firing alongside the personal one.
#[tokio::test]
async fn personal_shared_and_public_push_per_account() {
    let (jmap, gmail_app, graph_app, shared) = routers_toml("fixtures/push-namespaces.toml");

    let mut personal_ws = shared.push.register_jmap_ws("account-personal".to_string());
    let mut shared_ws = shared.push.register_jmap_ws("account-shared".to_string());

    // Gmail watch binds to the bearer's account (the primary, i.e. the
    // personal one) - the shared mailbox has no watch.
    let resp = post(
        &gmail_app,
        "/gmail/v1/users/me/watch",
        json!({ "topicName": "projects/p/topics/mail" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // One Graph subscription per namespace.
    let personal_sub = create_subscription(&graph_app, "me/messages", "cs-personal").await;
    let shared_sub = create_subscription(
        &graph_app,
        "users/account-shared/mailFolders('inbox')/messages",
        "cs-shared",
    )
    .await;
    let public_sub = create_subscription(
        &graph_app,
        "publicfolders/pf-root-announce/messages",
        "cs-public",
    )
    .await;

    // The subscription set classifies each resource, and says up front
    // which ones a state advance fans out to.
    let subs = get(&jmap, "/test/push/subscriptions").await;
    let subs = subs.as_array().unwrap();
    assert_eq!(subs.len(), 3);
    let by_id = |id: &str| -> Value {
        subs.iter()
            .find(|s| s["id"] == id)
            .unwrap_or_else(|| panic!("subscription {id} missing"))
            .clone()
    };
    assert_eq!(by_id(&personal_sub)["namespace"], "personal");
    assert_eq!(by_id(&personal_sub)["account_id"], "account-personal");
    assert_eq!(by_id(&personal_sub)["emits"], true);
    // A `users/{id}/...` resource binds to the named principal, not the
    // bearer, so a shared-mailbox mutation reaches it.
    assert_eq!(by_id(&shared_sub)["namespace"], "shared");
    assert_eq!(by_id(&shared_sub)["account_id"], "account-shared");
    assert_eq!(by_id(&shared_sub)["emits"], true);
    assert_eq!(by_id(&public_sub)["namespace"], "public");
    assert_eq!(by_id(&public_sub)["emits"], false);

    // ── Personal arrival ────────────────────────────────────────────
    step(&jmap, "personal-arrival").await;

    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), personal_ws.recv())
        .await
        .expect("personal push should arrive")
        .expect("channel open");
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["changed"]["account-personal"]["Email"], "push-0.1");
    expect_no_frame(&mut shared_ws).await;

    // Gmail: registration and change notifications for the personal account.
    let msgs = get(&jmap, "/test/gmail/pubsub/messages").await;
    assert_eq!(msgs.as_array().unwrap().len(), 2);
    let decoded: Value =
        serde_json::from_slice(&base64_decode(msgs[1]["message"]["data"].as_str().unwrap()))
            .unwrap();
    assert_eq!(decoded["emailAddress"], "user@example.com");

    // Graph: the personal subscription fired; the public one did not,
    // and its exclusion is recorded rather than silent.
    let log = get(&jmap, "/test/push/graph").await;
    let log = log.as_array().unwrap();
    assert_eq!(
        log.len(),
        1,
        "only the personal subscription fires: {log:?}"
    );
    assert_eq!(log[0]["namespace"], "personal");
    assert_eq!(log[0]["body"]["value"][0]["clientState"], "cs-personal");
    assert_eq!(
        log[0]["body"]["value"][0]["resourceData"]["id"],
        "email-personal-002"
    );

    let excluded = get(&jmap, "/test/push/graph/excluded").await;
    let excluded = excluded.as_array().unwrap();
    assert_eq!(excluded.len(), 1, "the public sub is excluded once");
    assert_eq!(excluded[0]["subscription_id"], public_sub);
    assert_eq!(excluded[0]["namespace"], "public");

    // ── Shared arrival ──────────────────────────────────────────────
    step(&jmap, "shared-arrival").await;

    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), shared_ws.recv())
        .await
        .expect("shared push should arrive")
        .expect("channel open");
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["changed"]["account-shared"]["Email"], "push-0.1");
    expect_no_frame(&mut personal_ws).await;

    // No Gmail watch on the shared account: the sink is unchanged.
    let msgs = get(&jmap, "/test/gmail/pubsub/messages").await;
    assert_eq!(msgs.as_array().unwrap().len(), 2);

    // Graph: the shared subscription fired this time, the personal one
    // did not, and the public one stayed excluded exactly once (it is
    // bound to the personal account, so a shared advance never reaches
    // it at all).
    let log = get(&jmap, "/test/push/graph").await;
    let log = log.as_array().unwrap();
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(log[1]["namespace"], "shared");
    assert_eq!(log[1]["body"]["value"][0]["clientState"], "cs-shared");
    assert_eq!(
        log[1]["body"]["value"][0]["resourceData"]["id"],
        "email-shared-002"
    );
    let excluded = get(&jmap, "/test/push/graph/excluded").await;
    assert_eq!(excluded.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn graph_webhooks_filter_by_folder_and_kind_before_building_the_batch() {
    let (jmap, _, app, shared) = routers();
    create_subscription(&app, "me/mailFolders('inbox')/messages", "source").await;
    for (resource, kind, client) in [
        (
            "/me/mailFolders/arch%69ve/messages",
            "created",
            "destination",
        ),
        ("me/mailFolders/archive/messages", "updated", "wrong-kind"),
        ("me/messages", "deleted", "wrong-account-wide-kind"),
        (
            "users/test%40example.com/messages",
            "updated",
            "account-wide",
        ),
    ] {
        let response = post(
            &app,
            "/v1.0/subscriptions",
            json!({
                "resource": resource, "changeType": kind, "clientState": client,
                "notificationUrl": "http://127.0.0.1:9/none",
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED, "{client}");
    }
    let response = post(&app, "/v1.0/$batch", json!({"requests": [
        {"id": "1", "method": "POST", "url": "/me/messages/email-001/move", "body": {"destinationId": "archive"}},
    ]})).await;
    assert_eq!(body_json(response).await["responses"][0]["status"], 201);
    let notes = get(&jmap, "/test/push/graph").await;
    let notes = notes.as_array().unwrap();
    assert_eq!(notes.len(), 3, "{notes:?}");
    for (note, client, kind) in [
        (&notes[0], "source", "deleted"),
        (&notes[1], "destination", "created"),
        (&notes[2], "account-wide", "updated"),
    ] {
        let entry = &note["body"]["value"][0];
        assert_eq!(entry["clientState"], client);
        assert_eq!(entry["changeType"], kind);
        assert_eq!(entry["resourceData"]["id"], "email-001");
    }
    assert_eq!(shared.push.graph_log().len(), 3);
}

#[tokio::test]
async fn graph_contact_transition_only_notifies_contact_subscriptions() {
    let (_, _, app, _) = routers_toml("fixtures/jmap-small.toml");
    for (resource, expected) in [
        ("", StatusCode::BAD_REQUEST),
        ("me/tasks", StatusCode::BAD_REQUEST),
        ("me/mailFolders/missing/messages", StatusCode::NOT_FOUND),
    ] {
        let result = post(&app, "/v1.0/subscriptions", json!({"resource": resource})).await;
        assert_eq!(result.status(), expected, "{resource}");
    }
    let fix = saehrimnir::fixture::load(std::path::Path::new(
        "fixtures/graph-contacts-incremental.lua",
    ))
    .unwrap();
    let (jmap, _, app, shared) = routers_for(fix);
    create_subscription(&app, "me/messages", "mail").await;
    create_subscription(&app, "me/events", "events").await;
    create_subscription(&app, "me/contacts", "contacts").await;
    step(&jmap, "new").await;
    let notes = shared.push.graph_log();
    assert_eq!(notes.len(), 1, "{notes:?}");
    let entry = &notes[0]["body"]["value"][0];
    assert_eq!(entry["clientState"], "contacts");
    assert_eq!(entry["changeType"], "created");
    assert_eq!(entry["resourceData"]["id"], "contact-003");
    assert_eq!(
        entry["resourceData"]["@odata.type"],
        "#Microsoft.Graph.Contact"
    );
}

/// A public-folder subscription registered *first* still doesn't
/// poison the personal one that follows it: the personal notification
/// fires with its own clientState, and no notification ever carries the
/// public subscription's.
#[tokio::test]
async fn public_folder_subscription_does_not_poison_the_personal_set() {
    let (jmap, _gmail, graph_app, _shared) = routers_toml("fixtures/push-namespaces.toml");

    let public_sub = create_subscription(
        &graph_app,
        "publicfolders/pf-root-announce/messages",
        "cs-public",
    )
    .await;
    create_subscription(
        &graph_app,
        "me/mailFolders('inbox')/messages",
        "cs-personal",
    )
    .await;

    step(&jmap, "personal-arrival").await;

    let log = get(&jmap, "/test/push/graph").await;
    let log = log.as_array().unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["body"]["value"][0]["clientState"], "cs-personal");
    let rendered = serde_json::to_string(&log).unwrap();
    assert!(
        !rendered.contains("cs-public"),
        "public subscription leaked into the fan-out: {rendered}"
    );

    let excluded = get(&jmap, "/test/push/graph/excluded").await;
    assert_eq!(excluded[0]["subscription_id"], public_sub);
}

/// The fixture is readable as one arrangement: personal + shared
/// mailboxes with the ACL that links them, plus the public tree.
#[tokio::test]
async fn namespaces_fixture_projects_all_three_resource_kinds() {
    let (jmap, _gmail, _graph, _shared) = routers_toml("fixtures/push-namespaces.toml");
    let snap = get(&jmap, "/test/snapshot-state").await;
    let mailboxes = snap["mailboxes"].as_array().unwrap();
    assert_eq!(mailboxes.len(), 2);
    let acls = snap["acls"].as_array().unwrap();
    assert_eq!(acls.len(), 1);
    assert_eq!(acls[0]["mailbox_id"], "mbx-shared-inbox");
    assert_eq!(acls[0]["identifier"], "account-personal");
    let public = snap["public_folders"].as_array().unwrap();
    assert_eq!(public.len(), 1);
    assert_eq!(public[0]["id"], "pf-root-announce");
}

/// IMAP `IDLE` observes a state mutation driven through the *same*
/// test-admin step trigger that fires the other push surfaces: the
/// IMAP connection and the JMAP step router share one `PushHub`. After
/// `SELECT INBOX` + `IDLE`, stepping the change script makes the idling
/// client see `* n EXISTS` for an arriving message and `* n EXPUNGE`
/// for a deleted one, then `DONE` ends the idle.
#[tokio::test]
async fn imap_idle_observes_exists_and_expunge_on_step() {
    let (jmap, _gmail, _graph, shared) = routers();

    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let fix = std::sync::Arc::clone(&shared.fixture);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });

    // LOGIN, SELECT INBOX (2 baseline emails), enter IDLE.
    client
        .write_all(b"a1 LOGIN \"u\" \"p\"\r\na2 SELECT \"INBOX\"\r\na3 IDLE\r\n")
        .await
        .unwrap();
    let pre = read_until(&mut client, "+ idling").await;
    assert!(pre.contains("a2 OK"), "SELECT should complete: {pre:?}");
    assert!(pre.contains("* 2 EXISTS"), "baseline INBOX has 2: {pre:?}");

    // Step "new" creates email-003 in INBOX -> the idler reports the
    // new total via EXISTS. Arrivals never gain the \Recent flag.
    step(&jmap, "new").await;
    let after_new = read_until(&mut client, "RECENT").await;
    assert!(
        after_new.contains("* 3 EXISTS"),
        "expected EXISTS 3: {after_new:?}"
    );
    assert!(
        after_new.contains("* 0 RECENT"),
        "expected RECENT 0: {after_new:?}"
    );

    // Step "change" (flag-only, no membership change -> no EXISTS /
    // EXPUNGE) then "delete" (removes email-001, UID 1 / seq 1).
    step(&jmap, "change").await;
    step(&jmap, "delete").await;
    let after_delete = read_until(&mut client, "RECENT").await;
    assert!(
        after_delete.contains("* 1 EXPUNGE"),
        "expected EXPUNGE 1: {after_delete:?}"
    );
    assert!(after_delete.contains("* 0 RECENT"), "{after_delete:?}");

    // DONE ends the idle with a tagged OK.
    client.write_all(b"DONE\r\n").await.unwrap();
    let done = read_until(&mut client, "a3 OK").await;
    assert!(
        done.contains("a3 OK IDLE terminated"),
        "idle should terminate: {done:?}"
    );

    drop(client);
    let _ = task.await;
}

/// IDLE diffs against what the session was told, not against the mailbox
/// at IDLE entry: an arrival between SELECT and IDLE is announced as soon
/// as the idle starts. A flag change reaches the idler as an untagged
/// FETCH carrying MODSEQ (QRESYNC enables CONDSTORE), and once QRESYNC is
/// enabled an expunge is `* VANISHED <uid>`, never `* n EXPUNGE`
/// (RFC 7162 3.2.10.2).
#[tokio::test]
async fn imap_idle_under_qresync_reports_vanished_flags_and_pre_idle_arrivals() {
    let (jmap, _gmail, _graph, shared) = routers();

    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let fix = std::sync::Arc::clone(&shared.fixture);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });

    client
        .write_all(b"a1 LOGIN \"u\" \"p\"\r\na2 ENABLE QRESYNC\r\na3 SELECT \"INBOX\"\r\n")
        .await
        .unwrap();
    let pre = read_until(&mut client, "a3 OK").await;
    assert!(pre.contains("* 2 EXISTS"), "baseline INBOX has 2: {pre:?}");

    // Lands while no IDLE is running: nothing is sent yet.
    step(&jmap, "new").await;
    client.write_all(b"a4 IDLE\r\n").await.unwrap();
    let entry = read_until(&mut client, "RECENT").await;
    assert!(entry.contains("+ idling"), "idle started: {entry:?}");
    assert!(
        entry.contains("* 3 EXISTS"),
        "the pre-IDLE arrival is announced on entry: {entry:?}"
    );

    step(&jmap, "change").await;
    let flags = read_until(&mut client, "MODSEQ").await;
    assert!(
        flags.contains("* 2 FETCH (UID 2 FLAGS (") && flags.contains("\\Flagged"),
        "flag change reported as FETCH: {flags:?}"
    );

    step(&jmap, "delete").await;
    let gone = read_until(&mut client, "VANISHED").await;
    assert!(gone.contains("* VANISHED 1\r\n"), "VANISHED: {gone:?}");
    assert!(
        !gone.contains("EXPUNGE"),
        "no EXPUNGE under QRESYNC: {gone:?}"
    );

    client.write_all(b"DONE\r\n").await.unwrap();
    let done = read_until(&mut client, "a4 OK").await;
    assert!(done.contains("a4 OK IDLE terminated"), "{done:?}");

    drop(client);
    let _ = task.await;
}

/// Drive one or more complete command lines, ending at the last tag.
async fn imap_exchange(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    script: &str,
) -> String {
    use tokio::io::AsyncBufReadExt;
    let tag = script
        .lines()
        .next_back()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    client.write_all(script.as_bytes()).await.unwrap();
    let mut out = String::new();
    let tag = format!("{tag} ");
    loop {
        let start = out.len();
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.read_line(&mut out),
        )
        .await
        .unwrap_or_else(|_| panic!("waiting for {tag}: {out}"))
        .unwrap();
        assert_ne!(n, 0, "server closed: {out}");
        if out[start..].starts_with(&tag) {
            return out;
        }
    }
}

async fn imap_selected(
    shared: &SharedHandles,
    commands: &str,
) -> tokio::io::BufReader<tokio::io::DuplexStream> {
    let (server, client) = tokio::io::duplex(256);
    let mut client = tokio::io::BufReader::new(client);
    let handles = imap::Handles::new(std::sync::Arc::clone(&shared.fixture));
    tokio::spawn(async move {
        let (_tx, mut rx) = watch::channel(false);
        imap::serve_connection(server, handles, &mut rx)
            .await
            .unwrap();
    });
    let open = imap_exchange(&mut client, commands).await;
    assert!(open.contains(" EXISTS\r\n"), "{open}");
    client
}

const SELECT_INBOX: &str = "a LOGIN u p\r\nb SELECT INBOX\r\n";
const QRESYNC_INBOX: &str = "a LOGIN u p\r\nb ENABLE QRESYNC\r\nc EXAMINE INBOX\r\n";

#[tokio::test]
async fn imap_noop_coalesces_membership_and_flags_once_across_idle() {
    let (jmap, _, _, shared) = routers();
    let mut client = imap_selected(&shared, SELECT_INBOX).await;
    // The count stays at two. UID 2 moves down one position and UID 3
    // arrives. The flag report must use the surviving message's new seq.
    for change in ["new", "change", "delete"] {
        step(&jmap, change).await;
    }
    let poll = imap_exchange(
        &mut client,
        "c NOOP\r\nd NOOP\r\ne IDLE\r\nDONE\r\nf NOOP\r\n",
    )
    .await;
    assert_eq!(
        poll,
        "* 1 EXPUNGE\r\n* 2 EXISTS\r\n* 0 RECENT\r\n\
        * 1 FETCH (UID 2 FLAGS (\\Flagged \\Seen))\r\n\
        c OK NOOP completed\r\nd OK NOOP completed\r\n\
        + idling\r\ne OK IDLE terminated\r\nf OK NOOP completed\r\n"
    );
}

#[tokio::test]
async fn imap_uid_fetch_separates_live_and_historical_removals() {
    let (jmap, _, _, shared) = routers();
    let mut client = imap_selected(&shared, QRESYNC_INBOX).await;
    for change in ["new", "change", "delete"] {
        step(&jmap, change).await;
    }
    let out = imap_exchange(
        &mut client,
        "d UID FETCH 1,3 (UID FLAGS) (CHANGEDSINCE 1 VANISHED)\r\ne NOOP\r\n",
    )
    .await;
    assert_eq!(
        out,
        "* VANISHED (EARLIER) 1\r\n* VANISHED 1\r\n* 2 EXISTS\r\n* 0 RECENT\r\n\
        * 1 FETCH (UID 2 FLAGS (\\Flagged \\Seen) MODSEQ (3))\r\n\
        * 2 FETCH (UID 3 FLAGS () MODSEQ (2))\r\n\
        d OK UID FETCH completed\r\ne OK NOOP completed\r\n"
    );
}

/// The first FETCH is larger than the duplex buffer, so the second
/// writer can remove UID 1 while the server is still sending that row.
/// UID 2 must stay at position 2 until the next command announces it.
#[tokio::test]
async fn imap_numbering_survives_a_write_during_the_unsolicited_response() {
    for (command, reply) in [
        (
            "FETCH 2 UID",
            "* 2 FETCH (UID 2)\r\nc OK UID FETCH completed",
        ),
        (
            "STORE 2 +FLAGS (\\Seen)",
            "* 2 FETCH (UID 2 FLAGS (\\Seen))\r\nc OK UID STORE completed",
        ),
    ] {
        let (_, _, _, shared) = routers();
        let mut client = imap_selected(&shared, SELECT_INBOX).await;
        let mut writer = imap_selected(&shared, SELECT_INBOX).await;
        let keyword = "k".repeat(768);
        let update = format!("c UID STORE 1 FLAGS.SILENT ({keyword})\r\n");
        assert_eq!(
            imap_exchange(&mut writer, &update).await,
            "c OK UID STORE completed\r\n"
        );
        client
            .write_all(format!("c UID {command}\r\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(client.read_u8().await.unwrap(), b'*');
        let moved = imap_exchange(&mut writer, "d UID MOVE 1 Archive\r\n").await;
        assert!(moved.contains("* 1 EXPUNGE\r\n"), "{moved}");
        let rest = imap_exchange(&mut client, "d NOOP\r\n").await;
        assert_eq!(
            rest,
            format!(
                " 1 FETCH (UID 1 FLAGS ({keyword}))\r\n{reply}\r\n\
            * 1 EXPUNGE\r\n* 0 RECENT\r\nd OK NOOP completed\r\n"
            )
        );
    }
}

#[tokio::test]
async fn imap_refusal_reports_changes_but_reselection_starts_with_closed() {
    let (jmap, _, _, shared) = routers();
    let mut client = imap_selected(&shared, QRESYNC_INBOX).await;
    step(&jmap, "new").await;
    let refused = imap_exchange(&mut client, "d UID STORE 2 +FLAGS (\\Draft)\r\n").await;
    assert!(
        refused.starts_with("* 3 EXISTS\r\n* 0 RECENT\r\nd NO [READ-ONLY]"),
        "{refused}"
    );
    step(&jmap, "change").await;
    let copy = imap_exchange(&mut client, "e UID COPY 2 Archive\r\nf NOOP\r\n").await;
    assert_eq!(
        copy,
        "* 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen) MODSEQ (3))\r\n\
        e OK [COPYUID 1 2 1] UID COPY completed\r\nf OK NOOP completed\r\n"
    );
    step(&jmap, "delete").await;
    let reopen = imap_exchange(&mut client, "g SELECT Archive\r\nh NOOP\r\n").await;
    assert!(
        reopen.starts_with("* OK [CLOSED] previous mailbox closed\r\n* 1 EXISTS\r\n"),
        "{reopen}"
    );
    assert!(!reopen.contains("VANISHED"), "{reopen}");
}

#[tokio::test]
async fn imap_sequence_search_keeps_slots_until_a_safe_command() {
    for login in [SELECT_INBOX, QRESYNC_INBOX] {
        let (jmap, _, _, shared) = routers();
        let mut client = imap_selected(&shared, login).await;
        for change in ["new", "change", "delete"] {
            step(&jmap, change).await;
        }
        let out = imap_exchange(
            &mut client,
            "d UID SEARCH OR (NOT 1,3) UID 99\r\ne UID SEARCH 1\r\nf UID SEARCH *\r\n",
        )
        .await;
        let extra = if login == QRESYNC_INBOX {
            " MODSEQ (3)"
        } else {
            ""
        };
        assert_eq!(
            out,
            format!(
                "* 3 EXISTS\r\n* 0 RECENT\r\n\
            * 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen){extra})\r\n\
            * SEARCH 2\r\nd OK UID SEARCH completed\r\n\
            * SEARCH\r\ne OK UID SEARCH completed\r\n\
            * SEARCH 3\r\nf OK UID SEARCH completed\r\n"
            )
        );
        let removal = if login == QRESYNC_INBOX {
            "* VANISHED 1"
        } else {
            "* 1 EXPUNGE"
        };
        let out = imap_exchange(&mut client, "g UID SEARCH UID 2\r\nh UID FETCH 2 UID\r\n").await;
        assert_eq!(
            out,
            format!(
                "{removal}\r\n* 0 RECENT\r\n* SEARCH 2\r\ng OK UID SEARCH completed\r\n\
            * 1 FETCH (UID 2)\r\nh OK UID FETCH completed\r\n"
            )
        );
    }
}

#[tokio::test]
async fn imap_store_reports_external_flags_before_writing_and_never_echoes_silent() {
    let (jmap, _, _, shared) = routers();
    let mut client = imap_selected(&shared, SELECT_INBOX).await;
    let mut writer = imap_selected(&shared, SELECT_INBOX).await;
    step(&jmap, "new").await;
    step(&jmap, "change").await;
    let out = imap_exchange(
        &mut client,
        "c UID STORE 3 (UNCHANGEDSINCE 2) +FLAGS (\\Draft)\r\nd NOOP\r\n",
    )
    .await;
    assert_eq!(
        out,
        "* 3 EXISTS\r\n* 0 RECENT\r\n\
        * 2 FETCH (UID 2 FLAGS (\\Flagged \\Seen) MODSEQ (3))\r\n\
        * 3 FETCH (UID 3 FLAGS (\\Draft) MODSEQ (4))\r\n\
        c OK UID STORE completed\r\nd OK NOOP completed\r\n"
    );
    // Even a change on the very UID we silently store must reach us.
    imap_exchange(&mut writer, "c UID STORE 2 +FLAGS.SILENT (\\Deleted)\r\n").await;
    step(&jmap, "delete").await;
    let out = imap_exchange(
        &mut client,
        "e UID STORE 2 +FLAGS.SILENT (\\Answered)\r\nf NOOP\r\ng IDLE\r\nDONE\r\nh NOOP\r\n",
    )
    .await;
    assert_eq!(
        out,
        "* 1 EXPUNGE\r\n* 0 RECENT\r\n\
        * 1 FETCH (UID 2 FLAGS (\\Deleted \\Flagged \\Seen) MODSEQ (5))\r\n\
        * 1 FETCH (UID 2 MODSEQ (7))\r\ne OK UID STORE completed\r\n\
        f OK NOOP completed\r\n+ idling\r\ng OK IDLE terminated\r\nh OK NOOP completed\r\n"
    );
}

#[tokio::test]
async fn imap_close_expunge_is_silent_only_for_the_closing_session() {
    let (_, _, _, shared) = routers();
    let mut client = imap_selected(&shared, SELECT_INBOX).await;
    let mut writer = imap_selected(&shared, SELECT_INBOX).await;
    // The closing session never saw the arrival or the flag change.
    let out = imap_exchange(
        &mut writer,
        "c APPEND INBOX (\\Deleted) {3}\r\nabc\r\nd UID STORE 1 +FLAGS (\\Deleted)\r\n",
    )
    .await;
    assert!(out.contains("* 3 EXISTS\r\n"), "{out}");
    assert_eq!(
        imap_exchange(&mut client, "c CLOSE\r\n").await,
        "c OK CLOSE completed\r\n"
    );
    assert_eq!(
        imap_exchange(&mut writer, "e NOOP\r\n").await,
        "* 3 EXPUNGE\r\n* 1 EXPUNGE\r\n* 0 RECENT\r\ne OK NOOP completed\r\n"
    );
}

#[tokio::test]
async fn imap_move_and_expunge_number_after_external_removals() {
    for command in ["UID MOVE 3 Archive", "UID EXPUNGE 3"] {
        let (_, _, _, shared) = routers_toml("fixtures/imap-uid-reset.toml");
        let mut client = imap_selected(&shared, SELECT_INBOX).await;
        let mut writer = imap_selected(&shared, SELECT_INBOX).await;
        imap_exchange(&mut client, "c UID STORE 3 +FLAGS.SILENT (\\Deleted)\r\n").await;
        imap_exchange(&mut writer, "c UID MOVE 1:2 Archive\r\n").await;
        let out = imap_exchange(&mut client, &format!("d {command}\r\ne NOOP\r\n")).await;
        let own = out
            .strip_prefix("* 2 EXPUNGE\r\n* 1 EXPUNGE\r\n* 0 RECENT\r\n")
            .unwrap();
        if command.starts_with("UID MOVE") {
            assert!(own.starts_with("* OK [COPYUID "), "{own}");
        }
        assert!(own.contains("* 1 EXPUNGE\r\nd OK "), "{own}");
        assert!(
            own.ends_with("completed\r\ne OK NOOP completed\r\n"),
            "{own}"
        );
    }
}

#[tokio::test]
async fn imap_shared_selection_tracks_owner_and_ignores_unannounced_uids() {
    let (_, _, _, shared) = routers_toml("fixtures/imap-shared-copy.toml");
    let mut client = imap_selected(&shared,
        "a LOGIN alice@example.com p\r\nb ENABLE QRESYNC\r\nc EXAMINE #user/bob@example.com/INBOX\r\n").await;
    let mut bob = imap_selected(&shared, "a LOGIN bob@example.com p\r\nb SELECT INBOX\r\n").await;
    let mut alice =
        imap_selected(&shared, "a LOGIN alice@example.com p\r\nb SELECT INBOX\r\n").await;
    imap_exchange(&mut alice, "c UID STORE 1 +FLAGS (\\Draft)\r\n").await;
    let append = imap_exchange(&mut bob, "c APPEND INBOX {3}\r\nabc\r\nd NOOP\r\n").await;
    assert!(
        append.contains("* 2 EXISTS\r\n* 0 RECENT\r\nc OK [APPENDUID "),
        "{append}"
    );
    imap_exchange(
        &mut bob,
        "e UID MOVE 2 Archive\r\nf UID STORE 1 +FLAGS (\\Seen)\r\n",
    )
    .await;
    let out = imap_exchange(&mut client, "d CAPABILITY\r\n").await;
    assert!(
        out.starts_with("* 1 FETCH (UID 1 FLAGS (\\Seen) MODSEQ (4))\r\n* CAPABILITY "),
        "{out}"
    );
}

/// Drive the complete HTTP upgrade, including bytes already read beyond
/// the head. A masked ping in the same write must get a matching pong.
#[tokio::test]
async fn jmap_websocket_wire_upgrade_and_push() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    let (jmap, _, _, _) = routers();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_stop, rx) = watch::channel(false);
    tokio::spawn(saehrimnir::listener::serve_http(listener, jmap.clone(), rx));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let mut request = b"GET /jmap/ws HTTP/1.1\r\nHost: localhost\r\n\
            Connection: Upgrade\r\nUpgrade: websocket\r\n\
            Sec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Protocol: jmap\r\n\r\n"
            .to_vec();
        request.extend_from_slice(&[0x89, 0x81, 1, 2, 3, 4, b'x' ^ 1]);
        tcp.write_all(&request).await.unwrap();
        let mut reader = BufReader::new(tcp);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(
                reader.read_line(&mut headers).await.unwrap(),
                0,
                "{headers}"
            );
        }
        assert!(headers.starts_with("HTTP/1.1 101 "), "{headers}");
        let field = |name: &str| {
            headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.trim())
        };
        assert_eq!(field("Sec-WebSocket-Protocol"), Some("jmap"));
        assert_eq!(
            field("Sec-WebSocket-Accept"),
            Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
        );
        let mut pong = [0; 3];
        reader.read_exact(&mut pong).await.unwrap();
        assert_eq!(pong, [0x8a, 1, b'x']);
        step(&jmap, "new").await;
        assert_eq!(reader.read_u8().await.unwrap(), 0x81);
        let len = match reader.read_u8().await.unwrap() {
            126 => usize::from(reader.read_u16().await.unwrap()),
            n @ 0..=125 => usize::from(n),
            n => panic!("unexpected length or mask {n}"),
        };
        let mut data = vec![0; len];
        reader.read_exact(&mut data).await.unwrap();
        let frame: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(frame["@type"], "StateChange");
        assert_eq!(frame["changed"]["account-1"]["Email"], "inc-0.1");
    })
    .await
    .unwrap();
}
