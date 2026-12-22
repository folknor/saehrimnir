#![allow(clippy::unwrap_used)]

//! Cold-start backfill: a live change announced WHILE a paginated
//! backfill walk is in flight.
//!
//! These tests assert what the MOCK does. Each one checks three
//! things, because any of them silently failing would leave a
//! consumer-side gate passing while proving nothing:
//!
//! 1. The change lands strictly BETWEEN two pages of one walk - after
//!    page N's response, before page N+1's request is served.
//! 2. The change is really published on the change feed, not just
//!    applied to the fixture. A silently-applied mutation stages a
//!    resync, not an interleaving.
//! 3. The pages either side of it reflect the mutation exactly as an
//!    offset-paged server would.
//!
//! Ceiling: the mock places the change in the request sequence; it does
//! not schedule what the consumer's tasks do with it. Also pinned: the
//! offset-shift hole a mid-walk delete opens, and that
//! `POST /test/fixture/reset` rewinds the trigger counters with the
//! fixture. Fixtures: `backfill-race-{created,updated}.lua`,
//! `backfill-late-tombstone.lua`, `backfill-stale-inventory.lua` and
//! `backfill-message-versions.toml`.
//!
//! ## What the mock can and cannot guarantee
//!
//! Gmail history can release a held inventory page once it builds the
//! response carrying the announced record. Consumer-side application
//! is outside the mock's control. The stale-inventory window stages a
//! retired id on a later page while single-message hydration stays
//! authoritative.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::{fixture, gmail, graph, routes, shared::SharedHandles, smtp};

/// JMAP/admin router (for `/test/...`) plus the Gmail router, over one
/// shared handle bag so a watch registered on one and a trigger fired
/// on the other reach the same `PushHub` and the same request log.
fn routers(fixture_path: &str) -> (saehrimnir::web::Router, saehrimnir::web::Router) {
    let shared = load_shared(fixture_path);
    (admin_router(&shared), gmail_router(&shared))
}

fn load_shared(path: &str) -> SharedHandles {
    let fixture = fixture::load(std::path::Path::new(path)).unwrap();
    SharedHandles::for_test(fixture)
}

fn admin_router(shared: &SharedHandles) -> saehrimnir::web::Router {
    routes::router(routes::AppState {
        shared: shared.clone(),
        submission_log: smtp::SubmissionLog::default(),
        base_url: "http://localhost".into(),
    })
}

fn gmail_router(shared: &SharedHandles) -> saehrimnir::web::Router {
    gmail::router(gmail::AppState {
        shared: shared.clone(),
    })
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get(router: &saehrimnir::web::Router, uri: &str) -> Value {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
    body_json(resp).await
}

/// Register the Gmail Pub/Sub watch, i.e. subscribe to the change feed
/// before the backfill starts. Without it the mutation still happens
/// but nothing is published, and the race degrades into a plain
/// mid-walk mutation.
async fn watch(gmail_app: &saehrimnir::web::Router) {
    let resp = gmail_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/gmail/v1/users/me/watch")
                .header(header::AUTHORIZATION, "Bearer doesnt-matter")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "topicName": "projects/p/topics/mail" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// Walk `messages.list` to exhaustion at two ids per page, returning
/// one Vec of ids per page. This is the backfill.
async fn walk(gmail_app: &saehrimnir::web::Router) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let uri = match &token {
            None => "/gmail/v1/users/me/messages?maxResults=2".to_string(),
            Some(t) => format!("/gmail/v1/users/me/messages?maxResults=2&pageToken={t}"),
        };
        let body = get(gmail_app, &uri).await;
        pages.push(
            body["messages"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect(),
        );
        token = body
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_string);
        if token.is_none() {
            return pages;
        }
        assert!(pages.len() < 20, "walk did not terminate: {pages:?}");
    }
}

/// Every logged command in order, so the trigger's position relative
/// to the page requests can be asserted rather than assumed.
async fn commands(jmap: &saehrimnir::web::Router) -> Vec<String> {
    get(jmap, "/test/requests")
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["command"].as_str().unwrap().to_string())
        .collect()
}

/// Index of the single `ANNOUNCE <step>` row. Fails loudly when the
/// trigger did not fire, or fired more than once.
fn announce_index(commands: &[String], step: &str) -> usize {
    let needle = format!("ANNOUNCE {step}");
    let hits: Vec<usize> = commands
        .iter()
        .enumerate()
        .filter(|(_, c)| *c == &needle)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "expected exactly one {needle:?} row, got {hits:?} in {commands:?}"
    );
    hits[0]
}

/// Indices of the `messages.list` page requests, in order.
fn page_request_indices(commands: &[String]) -> Vec<usize> {
    commands
        .iter()
        .enumerate()
        .filter(|(_, c)| *c == "GET /gmail/v1/users/me/messages")
        .map(|(i, _)| i)
        .collect()
}

/// The Pub/Sub envelopes published onto the sink, newest last.
async fn published(jmap: &saehrimnir::web::Router) -> Vec<Value> {
    get(jmap, "/test/gmail/pubsub/messages")
        .await
        .as_array()
        .unwrap()
        .clone()
}

/// Every `history.list` record from the seed cursor: what the feed
/// tells the consumer to go and read.
async fn history(jmap_gmail: &saehrimnir::web::Router) -> Value {
    get(jmap_gmail, "/gmail/v1/users/me/history?startHistoryId=1").await
}

#[tokio::test]
async fn untyped_watch_does_not_install_default_filters_or_publish() {
    let shared = load_shared("fixtures/backfill-race-created.lua");
    let response = gmail_router(&shared)
        .oneshot(
            Request::post("/gmail/v1/users/me/watch")
                .body(Body::from(r#"{"labelIds":["INBOX"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(shared.push.gmail_watch_get("account-1").is_none());
    assert!(shared.push.pubsub_messages().is_empty());
}

#[tokio::test]
async fn created_is_announced_mid_walk_and_also_served_by_a_later_page() {
    let (jmap, gmail_app) = routers("fixtures/backfill-race-created.lua");
    watch(&gmail_app).await;

    let pages = walk(&gmail_app).await;

    // The walk saw the pre-change inventory on page 1 and the new
    // message on a page served AFTER the announcement, so both sides
    // offered the consumer msg-new. Whether the consumer's live
    // handler actually records it before the backfill reaches page 4
    // is its own scheduling decision - see the module docs on what
    // the mock does and does not guarantee.
    assert_eq!(
        pages,
        vec![
            vec!["msg-5".to_string(), "msg-4".to_string()],
            vec!["msg-3".to_string(), "msg-2".to_string()],
            vec!["msg-1".to_string(), "msg-0".to_string()],
            vec!["msg-new".to_string()],
        ],
        "walk pages"
    );

    // The trigger fired strictly between page 1 and page 2.
    let commands = commands(&jmap).await;
    let announce = announce_index(&commands, "arrive-new");
    let requests = page_request_indices(&commands);
    assert_eq!(requests.len(), 4, "{commands:?}");
    assert!(
        requests[0] < announce && announce < requests[1],
        "announce must land between page 1 and page 2: {commands:?}"
    );

    // It really was announced, not just applied: one Pub/Sub envelope,
    // published while the walk was in flight.
    let msgs = published(&jmap).await;
    assert_eq!(msgs.len(), 2, "{msgs:?}");

    // And the feed's content names msg-new as an addition, so a
    // consumer following the feed ingests it from that side too.
    let hist = history(&gmail_app).await;
    let added: Vec<&str> = hist["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("messagesAdded"))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|e| e["message"]["id"].as_str())
        .collect();
    assert_eq!(added, vec!["msg-new"], "history: {hist}");
}

/// A late tombstone: an id the backfill already delivered is retracted
/// by the feed mid-walk.
///
/// This is an ORDERING fixture, not the resurrection race. The
/// consumer is handed msg-3 and only afterwards told it is gone;
/// correct handling is last-writer-wins on arrival order. The
/// resurrection race needs the inventory to still YIELD msg-3 after
/// the retraction, which this mock cannot do - its listing is live,
/// not a snapshot, so a destroyed message simply stops being listed
/// and the suppression path is never entered. Announcing earlier
/// would not help; it would only remove msg-3 from the walk sooner.
#[tokio::test]
async fn late_tombstone_retracts_an_id_the_backfill_already_delivered() {
    let (jmap, gmail_app) = routers("fixtures/backfill-late-tombstone.lua");
    watch(&gmail_app).await;

    let pages = walk(&gmail_app).await;

    // msg-3 was handed out by page 2, then retracted before page 3.
    assert_eq!(
        pages,
        vec![
            vec!["msg-5".to_string(), "msg-4".to_string()],
            vec!["msg-3".to_string(), "msg-2".to_string()],
            // msg-1 is skipped: removing a row BEFORE the paging cursor
            // shifts every later row left by one. That is what offset
            // pagination does under a concurrent delete, not a mock
            // artifact - pinned here so a change to it is a decision
            // rather than a surprise.
            vec!["msg-0".to_string()],
        ],
        "walk pages"
    );
    // Once retracted, the live listing stops offering it. This is
    // exactly why the fixture cannot stage the resurrection race: the
    // suppression path is only reachable when a page STILL offers a
    // destroyed id, which a live listing never does.
    assert!(
        pages[2..].iter().flatten().all(|id| id != "msg-3"),
        "a retracted id must never be served again: {pages:?}"
    );

    let commands = commands(&jmap).await;
    let announce = announce_index(&commands, "retract-3");
    let requests = page_request_indices(&commands);
    assert_eq!(requests.len(), 3, "{commands:?}");
    assert!(
        requests[1] < announce && announce < requests[2],
        "announce must land between page 2 and page 3: {commands:?}"
    );

    let msgs = published(&jmap).await;
    assert_eq!(msgs.len(), 2, "{msgs:?}");

    let hist = history(&gmail_app).await;
    let deleted: Vec<&str> = hist["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("messagesDeleted"))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|e| e["message"]["id"].as_str())
        .collect();
    assert_eq!(deleted, vec!["msg-3"], "history: {hist}");
}

#[tokio::test]
async fn updated_is_announced_before_the_page_that_serves_it() {
    let (jmap, gmail_app) = routers("fixtures/backfill-race-updated.lua");
    watch(&gmail_app).await;

    let pages = walk(&gmail_app).await;

    // The negative control. msg-1 is announced as UPDATED while the
    // walk is two pages away from it, and the walk still serves it. A
    // de-dup set that suppressed the backfill emission on the strength
    // of the update would drop msg-1 entirely - during a cold start
    // the consumer holds no row for it yet, so the update alone does
    // not describe the object.
    assert_eq!(
        pages,
        vec![
            vec!["msg-5".to_string(), "msg-4".to_string()],
            vec!["msg-3".to_string(), "msg-2".to_string()],
            vec!["msg-1".to_string(), "msg-0".to_string()],
        ],
        "an in-place update shifts nothing: {pages:?}"
    );

    let commands = commands(&jmap).await;
    let announce = announce_index(&commands, "touch-1");
    let requests = page_request_indices(&commands);
    assert_eq!(requests.len(), 3, "{commands:?}");
    assert!(
        requests[0] < announce && announce < requests[1],
        "announce must land between page 1 and page 2: {commands:?}"
    );

    let msgs = published(&jmap).await;
    assert_eq!(msgs.len(), 2, "{msgs:?}");

    // The feed reports a label change on msg-1 alone - an update, not
    // an add and not a delete. That distinction is what the consumer
    // branches on.
    let hist = history(&gmail_app).await;
    let records = hist["history"].as_array().unwrap();
    assert!(
        records.iter().all(|r| r.get("messagesAdded").is_none()),
        "an update must not project as an add: {hist}"
    );
    let labelled: Vec<(&str, Vec<&str>)> = records
        .iter()
        .filter_map(|r| r.get("labelsAdded"))
        .filter_map(Value::as_array)
        .flatten()
        .map(|e| {
            (
                e["message"]["id"].as_str().unwrap(),
                e["labelIds"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .collect(),
            )
        })
        .collect();
    assert_eq!(labelled.len(), 1, "history: {hist}");
    assert_eq!(labelled[0].0, "msg-1");
    assert!(labelled[0].1.contains(&"STARRED"), "history: {hist}");
}

/// A trigger fires once, on the nth match, and the counter is
/// per-trigger state of THIS run: `POST /test/fixture/reset` rewinds
/// the fixture and must zero it too, or a replayed script would fire
/// its `nth = 2` trigger on the first request of the second run.
#[tokio::test]
async fn reset_rewinds_the_trigger_counter_with_the_fixture() {
    let (jmap, gmail_app) = routers("fixtures/backfill-race-created.lua");
    let pages = walk(&gmail_app).await;
    assert_eq!(pages.len(), 4, "first walk: {pages:?}");

    let resp = jmap
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/fixture/reset")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Second walk: the fixture is back to six messages and the trigger
    // fires again at the same point, not immediately.
    let pages = walk(&gmail_app).await;
    assert_eq!(
        pages,
        vec![
            vec!["msg-5".to_string(), "msg-4".to_string()],
            vec!["msg-3".to_string(), "msg-2".to_string()],
            vec!["msg-1".to_string(), "msg-0".to_string()],
            vec!["msg-new".to_string()],
        ],
        "replayed walk must reproduce the first: {pages:?}"
    );
    let commands = commands(&jmap).await;
    let announce = announce_index(&commands, "arrive-new");
    let requests = page_request_indices(&commands);
    assert!(
        requests[0] < announce && announce < requests[1],
        "replayed trigger must fire between page 1 and page 2: {commands:?}"
    );
}

const STALE_FIXTURE: &str = "fixtures/backfill-stale-inventory.lua";
const FIRST_PAGE: &str = "/gmail/v1/users/me/messages?maxResults=2";
const FOLDER: &str = "/v1.0/me/mailFolders/mb-inbox/messages";
const DELTA: &str = "/v1.0/me/mailFolders/mb-inbox/messages/delta";

async fn assert_held(mut page: Pin<&mut impl Future>) {
    poll_fn(|cx| {
        assert!(page.as_mut().poll(cx).is_pending(), "page should be held");
        Poll::Ready(())
    })
    .await;
}

async fn request(
    app: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    auth: &str,
) -> saehrimnir::web::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn next_gmail_page(gmail_app: &saehrimnir::web::Router) -> String {
    let first = get(gmail_app, FIRST_PAGE).await;
    assert_eq!(ids(&first, "messages"), ["msg-3", "msg-2"]);
    format!(
        "{FIRST_PAGE}&pageToken={}",
        first["nextPageToken"].as_str().unwrap()
    )
}

fn ids<'a>(response: &'a Value, container: &str) -> Vec<&'a str> {
    response[container]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn gmail_history_releases_page_only_when_it_serves_the_announced_tombstones() {
    let shared = load_shared(STALE_FIXTURE);
    let gmail_app = gmail_router(&shared);
    let other_token = shared.token_store.mint("authorization_code", "account-2");
    let page_uri = next_gmail_page(&gmail_app).await;
    let page = get(&gmail_app, &page_uri);
    tokio::pin!(page);
    assert_held(page.as_mut()).await;

    let history_path = "/gmail/v1/users/me/history";
    let wrong_account = request(
        &gmail_app,
        "GET",
        history_path,
        &format!("Bearer {other_token}"),
    )
    .await;
    assert_eq!(wrong_account.status(), StatusCode::OK);
    assert_eq!(body_json(wrong_account).await["history"], json!([]));
    assert_held(page.as_mut()).await;

    for query in [
        "startHistoryId=2",
        "startHistoryId=1&historyTypes=messageAdded",
    ] {
        let filtered = get(&gmail_app, &format!("{history_path}?{query}")).await;
        assert_eq!(filtered["history"], json!([]));
        assert_held(page.as_mut()).await;
    }
    let unknown = request(
        &gmail_app,
        "GET",
        &format!("{history_path}?startHistoryId=99"),
        "",
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_held(page.as_mut()).await;

    let history = get(
        &gmail_app,
        &format!("{history_path}?startHistoryId=1&historyTypes=messageDeleted"),
    )
    .await;
    assert_eq!(
        history["history"][0]["messagesDeleted"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let second = tokio::time::timeout(std::time::Duration::from_secs(1), page)
        .await
        .unwrap();
    assert_eq!(ids(&second, "messages"), ["msg-1", "msg-0"]);
    assert_eq!(
        ids(
            &get(&gmail_app, "/gmail/v1/users/me/threads").await,
            "threads"
        ),
        ["msg-3", "msg-2", "msg-1", "msg-0"]
    );
    let log = shared.request_log.snapshot();
    let announce = log
        .iter()
        .find(|row| row.command == "ANNOUNCE retract")
        .unwrap();
    let barrier_id = &announce.detail["barrier_id"];
    assert!(barrier_id.is_number());
    assert!(
        log.iter()
            .any(|row| row.detail["barrier_ids"] == json!([barrier_id]))
    );
    let released = log
        .iter()
        .find(|row| row.command == "ANNOUNCE BARRIER retract")
        .unwrap();
    assert_eq!(released.detail["outcome"], "released");
    assert_eq!(&released.detail["barrier_id"], barrier_id);
    assert_eq!(
        released.detail["request"],
        "GET /gmail/v1/users/me/messages"
    );
}

#[tokio::test]
async fn reset_releases_a_held_page_and_rearms_the_fixture() {
    let shared = load_shared(STALE_FIXTURE);
    let admin = admin_router(&shared);
    let gmail_app = gmail_router(&shared);
    let uri = next_gmail_page(&gmail_app).await;
    let held = request(&gmail_app, "GET", &uri, "");
    tokio::pin!(held);
    assert_held(held.as_mut()).await;

    // This history request enters before reset but only reads the replay.
    shared.latency.set("gmail", 50);
    let previous_history = history(&gmail_app);
    tokio::pin!(previous_history);
    assert_held(previous_history.as_mut()).await;

    let reset = request(&admin, "POST", "/test/fixture/reset", "").await;
    assert_eq!(reset.status(), StatusCode::NO_CONTENT);
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(1), held)
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::CONFLICT);
    let log = get(&admin, "/test/requests").await;
    assert_eq!(log[0]["detail"]["outcome"], "reset");
    assert_eq!(
        get(&gmail_app, "/gmail/v1/users/me/profile").await["historyId"],
        "1"
    );

    let uri = next_gmail_page(&gmail_app).await;
    let replay = get(&gmail_app, &uri);
    tokio::pin!(replay);
    assert_held(replay.as_mut()).await;
    assert_eq!(previous_history.await["history"][0]["id"], "2");
    assert_held(replay.as_mut()).await;
    history(&gmail_app).await;
    tokio::time::timeout(std::time::Duration::from_secs(1), replay)
        .await
        .unwrap();
}

#[tokio::test]
async fn stale_inventory_is_scoped_to_listing_and_expires_without_reviving_an_old_lifetime() {
    let shared = load_shared(STALE_FIXTURE);
    let admin = admin_router(&shared);
    let gmail_app = gmail_router(&shared);
    let graph_app = graph::router(graph::AppState {
        shared: shared.clone(),
    });
    let latest = get(&graph_app, &format!("{DELTA}?$deltatoken=latest")).await;
    let delta_link = latest["@odata.deltaLink"].as_str().unwrap();

    let step = request(&admin, "POST", "/test/fixture/step", "").await;
    assert_eq!(step.status(), StatusCode::OK);
    let delta = get(&graph_app, delta_link).await;
    assert_eq!(ids(&delta, "value"), ["msg-1", "msg-0"]);
    assert_eq!(delta["value"][0]["@removed"]["reason"], "deleted");

    for inventory in [FOLDER, DELTA] {
        let first = get(&graph_app, &format!("{inventory}?$top=2")).await;
        assert_eq!(ids(&first, "value"), ["msg-3", "msg-2"]);
        let second = get(&graph_app, first["@odata.nextLink"].as_str().unwrap()).await;
        assert_eq!(ids(&second, "value"), ["msg-1", "msg-0"]);
    }
    for (app, uri) in [
        (&graph_app, "/v1.0/me/messages/msg-1"),
        (&gmail_app, "/gmail/v1/users/me/messages/msg-1"),
        (&gmail_app, "/gmail/v1/users/me/threads/msg-1"),
    ] {
        assert_eq!(
            request(app, "GET", uri, "").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    assert_eq!(
        request(&admin, "POST", "/test/fixture/step", "")
            .await
            .status(),
        StatusCode::OK
    );
    let graph_list = get(&graph_app, FOLDER).await;
    assert_eq!(
        ids(&graph_list, "value"),
        ["msg-1", "msg-3", "msg-2", "msg-0"]
    );
    assert_eq!(graph_list["value"][0]["subject"], "Replacement");
    let threads = get(&gmail_app, "/gmail/v1/users/me/threads").await;
    assert_eq!(
        ids(&threads, "threads"),
        ["replacement", "msg-3", "msg-2", "msg-0"]
    );

    assert_eq!(
        request(&admin, "POST", "/test/fixture/step", "")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        ids(&get(&graph_app, FOLDER).await, "value"),
        ["msg-1", "msg-3", "msg-2"]
    );
    // A list request is the first matching request here, so nth=2
    // leaves the already-applied script alone.
    let messages = get(&gmail_app, "/gmail/v1/users/me/messages").await;
    assert_eq!(ids(&messages, "messages"), ["msg-1", "msg-3", "msg-2"]);
}

#[tokio::test]
async fn gmail_message_version_tracks_derived_label_changes_without_moving_other_messages() {
    let (admin, gmail_app) = routers("fixtures/backfill-message-versions.toml");
    let affected = "/gmail/v1/users/me/messages/inbox-message";
    let control = "/gmail/v1/users/me/messages/control";
    assert_eq!(get(&gmail_app, affected).await["historyId"], "1");
    assert_eq!(get(&gmail_app, control).await["historyId"], "1");

    let role_change = request(&admin, "POST", "/test/fixture/step", "").await;
    assert_eq!(role_change.status(), StatusCode::OK);
    let changed = get(&gmail_app, affected).await;
    assert_eq!(changed["historyId"], "2");
    assert!(
        changed["labelIds"]
            .as_array()
            .unwrap()
            .contains(&json!("TRASH"))
    );
    assert_eq!(get(&gmail_app, control).await["historyId"], "1");

    // The TOML spelling stages both the hold and the stale thread. The
    // affected message now sits in Trash, so the list opens it as
    // the consumer's always does.
    let threads = get(
        &gmail_app,
        "/gmail/v1/users/me/threads?includeSpamTrash=true",
    );
    tokio::pin!(threads);
    assert_held(threads.as_mut()).await;
    history(&gmail_app).await;
    assert_eq!(ids(&threads.await, "threads"), ["inbox-message", "control"]);
}

#[tokio::test]
async fn gmail_history_hold_times_out_and_serves_inventory() {
    let (admin, gmail_app) = routers(STALE_FIXTURE);
    let uri = next_gmail_page(&gmail_app).await;
    let page = tokio::time::timeout(std::time::Duration::from_secs(10), get(&gmail_app, &uri))
        .await
        .unwrap();
    assert_eq!(ids(&page, "messages"), ["msg-1", "msg-0"]);
    let log = get(&admin, "/test/requests").await;
    let outcome = log
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["command"] == "ANNOUNCE BARRIER retract")
        .unwrap();
    assert_eq!(outcome["detail"]["outcome"], "timeout");
}
