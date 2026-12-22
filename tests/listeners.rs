#![allow(clippy::unwrap_used)]

//! The plumbing every HTTP listener shares (`src/listener.rs`): bearer
//! refusals classified per RFC 6750 on every enforcing listener, the
//! eviction count on `GET /test/requests`, and the Gmail push / history
//! behaviour that rides on the shared per-account change log (Pub/Sub
//! only for mail-bearing steps, a Gmail cursor surviving eviction of
//! mail-free transitions).

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{caldav, carddav, ews, gcal, gmail, graph, lua, people, routes, smtp};

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn send(
    app: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> saehrimnir::web::Response {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    let body = match body {
        Some(v) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
}

fn challenge(resp: &saehrimnir::web::Response) -> Option<String> {
    resp.headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|v| v.to_str().unwrap().to_string())
}

/// Every HTTP bearer-enforcing listener, over
/// one handle bag, each with a request it would otherwise serve.
fn enforcing_listeners() -> (
    Vec<(
        &'static str,
        saehrimnir::web::Router,
        &'static str,
        &'static str,
    )>,
    SharedHandles,
) {
    let fix = saehrimnir::fixture::load(std::path::Path::new("fixtures/jmap-oauth.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let s = || shared.clone();
    let apps = vec![
        ("jmap", jmap_router(&shared), "GET", "/jmap/session"),
        (
            "graph",
            graph::router(graph::AppState { shared: s() }),
            "GET",
            "/v1.0/me/mailFolders",
        ),
        (
            "gmail",
            gmail::router(gmail::AppState { shared: s() }),
            "GET",
            "/gmail/v1/users/me/profile",
        ),
        (
            "gcal",
            gcal::router(gcal::AppState { shared: s() }),
            "GET",
            "/calendar/v3/users/me/calendarList",
        ),
        (
            "people",
            people::router(people::AppState { shared: s() }),
            "GET",
            "/v1/contactGroups",
        ),
        (
            "caldav",
            caldav::router(caldav::AppState { shared: s() }),
            "OPTIONS",
            "/",
        ),
        (
            "carddav",
            carddav::router(carddav::AppState { shared: s() }),
            "OPTIONS",
            "/",
        ),
        (
            "ews",
            ews::router(ews::AppState {
                shared: s(),
                base_url: "http://127.0.0.1:0".into(),
            }),
            "POST",
            "/EWS/Exchange.asmx",
        ),
    ];
    (apps, shared)
}

/// The three RFC 6750 refusal classes, identically on every listener:
/// no credentials -> 401 bare `Bearer`; a malformed Bearer header ->
/// 400 `invalid_request`; a rejected token -> 401 `invalid_token`. A
/// live access token passes the gate (whatever the handler then says).
#[tokio::test]
async fn bearer_refusals_are_classified_on_every_listener() {
    let (apps, shared) = enforcing_listeners();
    let token = shared.token_store.mint("authorization_code", "account-1");
    let refresh_like = "mock-refresh-999";
    for (name, app, method, uri) in &apps {
        let cases: [(Option<String>, StatusCode, &str); 6] = [
            (None, StatusCode::UNAUTHORIZED, "Bearer"),
            (
                Some("Basic dXNlcjpwYXNz".into()),
                StatusCode::UNAUTHORIZED,
                "Bearer",
            ),
            (
                Some("Bearer".into()),
                StatusCode::BAD_REQUEST,
                "Bearer error=\"invalid_request\"",
            ),
            (
                Some("Bearer two tokens".into()),
                StatusCode::BAD_REQUEST,
                "Bearer error=\"invalid_request\"",
            ),
            (
                Some(format!("bearer\t{token}")),
                StatusCode::BAD_REQUEST,
                "Bearer error=\"invalid_request\"",
            ),
            (
                Some(format!("Bearer {refresh_like}")),
                StatusCode::UNAUTHORIZED,
                "Bearer error=\"invalid_token\"",
            ),
        ];
        for (auth, status, want) in cases {
            let resp = send(app, method, uri, auth.as_deref(), None).await;
            assert_eq!(resp.status(), status, "{name} {auth:?}");
            assert_eq!(challenge(&resp).as_deref(), Some(want), "{name} {auth:?}");
        }
        for auth in [format!("Bearer {token}"), format!("bearer  {token}")] {
            let resp = send(app, method, uri, Some(&auth), None).await;
            // Past the gate: whatever the handler answers, it is not a
            // bearer refusal (those always carry a challenge).
            assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{name} {auth:?}");
            assert!(challenge(&resp).is_none(), "{name} {auth:?}");
        }
    }
}

/// The protocol body envelopes survive the classification: Graph keeps
/// `InvalidAuthenticationToken`, the Google family `authError` with a
/// `code` matching the HTTP status, People its canonical status.
#[tokio::test]
async fn bearer_refusals_keep_each_protocol_envelope() {
    let (apps, _shared) = enforcing_listeners();
    let get = |name: &str| {
        apps.iter()
            .find(|(n, ..)| *n == name)
            .map(|(_, app, m, u)| (app.clone(), *m, *u))
            .unwrap()
    };

    let (app, m, u) = get("jmap");
    let body = body_json(send(&app, m, u, Some("Bearer"), None).await).await;
    assert_eq!(body["type"], "urn:ietf:params:jmap:error:forbidden");
    assert_eq!(body["status"], 400);

    let (app, m, u) = get("graph");
    let body = body_json(send(&app, m, u, Some("Bearer"), None).await).await;
    assert_eq!(body["error"]["code"], "InvalidAuthenticationToken");

    let (app, m, u) = get("gmail");
    let body = body_json(send(&app, m, u, Some("Bearer"), None).await).await;
    assert_eq!(body["error"]["code"], 400);
    assert_eq!(body["error"]["errors"][0]["reason"], "authError");
    assert!(body["error"].get("status").is_none());

    let (app, m, u) = get("people");
    let body = body_json(send(&app, m, u, None, None).await).await;
    assert_eq!(body["error"]["code"], 401);
    assert_eq!(body["error"]["status"], "UNAUTHENTICATED");
}

/// A denied request reaches neither the request-log ring nor an announce
/// trigger: bearer enforcement wraps the request tap.
#[tokio::test]
async fn denied_requests_are_not_tapped() {
    let (apps, shared) = enforcing_listeners();
    for (name, app, method, uri) in &apps {
        let resp = send(app, method, uri, None, None).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{name}");
    }
    assert!(shared.request_log.snapshot().is_empty());
}

fn jmap_router(shared: &SharedHandles) -> saehrimnir::web::Router {
    routes::router(routes::AppState {
        shared: shared.clone(),
        submission_log: smtp::SubmissionLog::default(),
        base_url: "http://localhost".into(),
    })
}

/// `GET /test/requests` reports the ring's eviction count beside the
/// rows, on both the plain and the stable view.
#[tokio::test]
async fn request_readout_carries_the_eviction_count() {
    let fix = saehrimnir::fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let jmap = jmap_router(&shared);
    for uri in ["/test/requests", "/test/requests?stable=true"] {
        let resp = send(&jmap, "GET", uri, None, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(saehrimnir::test_admin::EVICTED_HEADER)
                .map(|v| v.to_str().unwrap()),
            Some("0"),
            "{uri}"
        );
        assert!(body_json(resp).await.is_array());
    }
}

/// One account, one inbox, a contact folder; step 1 is a mail arrival,
/// then 300 contact-only steps (more than the 256-transition ring), then
/// a calendar-free mail flag change.
const CHURN: &str = r#"
fixture({ name = "gmail-churn", state = "gc-0" })
account({ id = "account-1", name = "test@example.com" })
mailbox({ id = "mb-inbox", name = "Inbox", role = "inbox", sort_order = 0 })
contact_folder({ id = "cf-default", display_name = "Contacts", is_default = true })
contact({ id = "contact-001", folder_id = "cf-default", display_name = "Alice", emails = { "alice@example.com" } })
email({
    id = "email-001",
    mailbox_ids = { "mb-inbox" },
    received_at = "2026-01-15T10:00:00Z",
    from = "alice@example.com",
    to = { "test@example.com" },
    subject = "Welcome",
    body_text = "Hello.",
    message_id = { "<001@example.com>" },
})
change({
    id = "mail",
    email_create = {
        {
            id = "email-002",
            mailbox_ids = { "mb-inbox" },
            received_at = "2026-01-15T11:00:00Z",
            from = "bob@example.com",
            to = { "test@example.com" },
            subject = "Lunch",
            body_text = "Noon?",
            message_id = { "<002@example.com>" },
        },
    },
})
for i = 1, 300 do
    change({
        id = "contact-" .. i,
        contact_update = { { id = "contact-001", display_name = "Alice " .. i } },
    })
end
"#;

fn churn() -> (
    saehrimnir::web::Router,
    saehrimnir::web::Router,
    SharedHandles,
) {
    let fix = lua::load_source_with_dir(CHURN, "=churn", std::path::Path::new("fixtures")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let jmap = jmap_router(&shared);
    let gmail_app = gmail::router(gmail::AppState {
        shared: shared.clone(),
    });
    (jmap, gmail_app, shared)
}

async fn step(jmap: &saehrimnir::web::Router, expect: &str) {
    let resp = send(
        jmap,
        "POST",
        "/test/fixture/step",
        None,
        Some(json!({ "expect": expect })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "step {expect}");
}

/// A Pub/Sub notification is published for a step that gives the
/// account Gmail history, and not for one that only moves its
/// `historyId` (a contact edit): its follow-up `history.list` would find
/// no record.
#[tokio::test]
async fn gmail_pubsub_publishes_only_for_mail_bearing_steps() {
    let (jmap, gmail_app, _shared) = churn();
    let resp = send(
        &gmail_app,
        "POST",
        "/gmail/v1/users/me/watch",
        None,
        Some(json!({ "topicName": "projects/p/topics/mail" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    step(&jmap, "mail").await;
    let msgs = body_json(send(&jmap, "GET", "/test/gmail/pubsub/messages", None, None).await).await;
    assert_eq!(
        msgs.as_array().unwrap().len(),
        2,
        "mail arrival publishes after registration"
    );

    step(&jmap, "contact-1").await;
    let msgs = body_json(send(&jmap, "GET", "/test/gmail/pubsub/messages", None, None).await).await;
    assert_eq!(
        msgs.as_array().unwrap().len(),
        2,
        "a contact edit publishes nothing"
    );
}

/// Mail-free transitions falling off the 256-entry ring do not evict a
/// Gmail cursor: every record it could have been shown is still there.
/// A cursor from before the last evicted MAIL change still 404s.
#[tokio::test]
async fn gmail_cursor_survives_eviction_of_mail_free_transitions() {
    let (jmap, gmail_app, _shared) = churn();
    step(&jmap, "mail").await;
    for i in 1..=300 {
        step(&jmap, &format!("contact-{i}")).await;
    }
    // historyId 2 = counter 1, the mail arrival (already seen). Every
    // transition evicted after it was a contact edit.
    let resp = send(
        &gmail_app,
        "GET",
        "/gmail/v1/users/me/history?startHistoryId=2",
        None,
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["historyId"], "302");
    assert!(
        body.get("history")
            .is_none_or(|h| h.as_array().unwrap().is_empty())
    );

    // historyId 1 = before the mail arrival, which the ring evicted.
    let resp = send(
        &gmail_app,
        "GET",
        "/gmail/v1/users/me/history?startHistoryId=1",
        None,
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// The DAV method dispatcher also handles verbs unknown to straumr.
/// Check keep-alive and process-wide ids across two independent servers.
#[tokio::test]
async fn dav_wire_methods_and_connection_ids() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    let shared = SharedHandles::for_test(
        saehrimnir::fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap(),
    );
    for app in [
        caldav::router(caldav::AppState::for_test(shared.clone())),
        carddav::router(carddav::AppState::for_test(shared.clone())),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(saehrimnir::listener::serve_http(listener, app, rx));
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"PROPFIND / HTTP/1.1\r\nHost: localhost\r\nDepth: 0\r\nContent-Length: 0\r\n\r\n\
              PROPPATCH / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut raw = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_string(&mut raw),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(raw.starts_with("HTTP/1.1 207 "), "{raw}");
        assert!(raw.contains("HTTP/1.1 405 "), "{raw}");
        assert!(
            raw.to_ascii_lowercase()
                .contains("allow: options, propfind"),
            "{raw}"
        );
        assert_eq!(raw.matches("Thu, 01 Jan 1970 00:00:00 GMT").count(), 2);
        stop.send(true).unwrap();
        server.await.unwrap().unwrap();
    }
    let rows = shared.request_log.snapshot();
    assert_eq!(rows.len(), 4);
    let ids: Vec<_> = rows
        .iter()
        .map(|entry| entry.connection_id.unwrap())
        .collect();
    assert_eq!(ids[0], ids[1]);
    assert_eq!(ids[2], ids[3]);
    assert_ne!(ids[0], ids[2]);
}
