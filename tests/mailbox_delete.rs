#![allow(clippy::unwrap_used)]

//! Mailbox ids and mailbox deletes across protocols, against
//! `fixtures/mailbox-delete.toml`.
//!
//! Two invariants: a minted mailbox id is never reissued after its
//! mailbox is destroyed, and no protocol delete leaves an email naming a
//! mailbox that no longer exists. What happens to the messages differs
//! per protocol - IMAP unlinks and destroys orphans, Graph moves the
//! folder to Deleted Items (and only a delete from there is permanent),
//! Gmail strips the label and keeps every message - so each gets its own
//! test.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tower::ServiceExt;

use saehrimnir::fixture::{self, Fixture, Mailbox, MutationDiff};
use saehrimnir::shared::SharedHandles;
use saehrimnir::shared::{self, FixtureHandle};
use saehrimnir::{gmail, graph, imap};

const FIXTURE: &str = "fixtures/mailbox-delete.toml";

fn handle() -> FixtureHandle {
    shared::handle(fixture::load(std::path::Path::new(FIXTURE)).unwrap())
}

/// Every email's `mailbox_ids` names a live mailbox.
fn assert_no_dangling(fix: &Fixture) {
    for e in &fix.emails {
        assert!(!e.mailbox_ids.is_empty(), "{} in no mailbox", e.id);
        for m in &e.mailbox_ids {
            assert!(
                fix.mailboxes.iter().any(|mb| &mb.id == m),
                "{} still names destroyed mailbox {m}",
                e.id
            );
        }
    }
}

fn email<'a>(fix: &'a Fixture, id: &str) -> Option<&'a fixture::Email> {
    fix.emails.iter().find(|e| e.id == id)
}

fn mailbox<'a>(fix: &'a Fixture, id: &str) -> Option<&'a Mailbox> {
    fix.mailboxes.iter().find(|m| m.id == id)
}

// -- id minting --------------------------------------------------------

#[test]
fn minted_mailbox_id_is_never_reissued_after_destroy() {
    let mut fix = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    let declared = fix.mailboxes.len();
    let first = fix.mint_mailbox_id();
    assert_eq!(
        first,
        format!("mock-mailbox-{}", declared + 1),
        "first mint after load is unchanged: declared count + 1"
    );
    let created = first.clone();
    let _ = fix.mutate(|f| {
        f.mailboxes.push(Mailbox {
            id: created.clone(),
            account_id: "account-1".into(),
            name: "Fresh".into(),
            role: None,
            parent_id: None,
            sort_order: None,
            is_subscribed: true,
        });
        MutationDiff {
            mailbox_created: vec![created],
            ..Default::default()
        }
    });
    let gone = first.clone();
    let _ = fix.mutate(|f| {
        let mut d = MutationDiff::default();
        f.destroy_mailbox_cascade(&gone, fixture::MemberPolicy::UnlinkDestroyOrphans, &mut d);
        d
    });
    assert_ne!(fix.mint_mailbox_id(), first, "destroyed id reissued");
}

/// A `mock-mailbox-N` id created by a path that does not mint (the
/// change script authors its ids) still raises the high-water mark, even
/// when it is created and destroyed inside one transition.
#[test]
fn high_water_mark_learns_authored_ids_including_transient_ones() {
    let mut fix = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    let _ = fix.record_transition(MutationDiff {
        mailbox_created: vec!["mock-mailbox-40".into()],
        mailbox_destroyed: vec!["mock-mailbox-40".into()],
        mailbox_destroyed_accounts: vec!["account-2".into()],
        ..Default::default()
    });
    assert_eq!(fix.mint_mailbox_id(), "mock-mailbox-41");
}

/// A record created and destroyed inside one transition belongs to the
/// destroy's account, so both halves land in the same per-account log
/// and cancel there; the primary's state must not move.
#[test]
fn transient_secondary_mailbox_does_not_touch_primary_log() {
    let mut fix = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    let primary_before = fix.state_for("account-1").to_string();
    let secondary_before = fix.state_for("account-2").to_string();
    let _ = fix.record_transition(MutationDiff {
        mailbox_created: vec!["mbx-transient".into()],
        mailbox_destroyed: vec!["mbx-transient".into()],
        mailbox_destroyed_accounts: vec!["account-2".into()],
        ..Default::default()
    });
    assert_eq!(fix.state_for("account-1"), primary_before);
    assert_ne!(fix.state_for("account-2"), secondary_before);
    let delta = fix
        .jmap_changes(
            saehrimnir::fixture::JmapChangesKind::Mailbox,
            &secondary_before,
            "account-2",
            None,
        )
        .unwrap()
        .delta;
    assert!(delta.created.is_empty(), "{delta:?}");
    assert!(delta.destroyed.is_empty(), "{delta:?}");
}

// -- IMAP --------------------------------------------------------------

async fn imap_session(fix: FixtureHandle, script: &[u8]) -> String {
    let (server, mut client) = tokio::io::duplex(32 * 1024);
    let (_tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rx = rx;
        imap::serve_connection(server, imap::Handles::new(fix), &mut rx).await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8(buf).unwrap()
}

#[tokio::test]
async fn imap_delete_removes_messages_with_the_mailbox() {
    let fix = handle();
    let out = imap_session(
        Arc::clone(&fix),
        b"\
        a1 LOGIN \"test@example.com\" \"p\"\r\n\
        d1 DELETE \"INBOX\"\r\n\
        d2 DELETE \"Work\"\r\n\
        d3 DELETE \"Work/Sub\"\r\n\
        d4 DELETE \"Work\"\r\n\
        a9 LOGOUT\r\n",
    )
    .await;
    assert!(out.contains("d1 NO "), "INBOX must not be deletable: {out}");
    assert!(out.contains("d2 NO "), "Work has an inferior: {out}");
    assert!(out.contains("d3 OK DELETE completed"), "{out}");
    assert!(out.contains("d4 OK DELETE completed"), "{out}");

    let f = fix.read().unwrap();
    assert_no_dangling(&f);
    assert!(mailbox(&f, "mbx-work").is_none());
    assert!(mailbox(&f, "mbx-work-sub").is_none());
    // Orphans go with their only mailbox, as UID EXPUNGE would.
    assert!(email(&f, "email-solo").is_none());
    assert!(email(&f, "email-sub").is_none());
    // A message also in INBOX loses only the deleted membership.
    assert_eq!(
        email(&f, "email-shared").unwrap().mailbox_ids,
        ["mbx-inbox"]
    );
    // The grant on the deleted mailbox is revoked with it.
    assert!(f.acls.iter().all(|a| a.mailbox_id != "mbx-work"));
}

// -- Graph -------------------------------------------------------------

async fn send(app: &axum::Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

#[tokio::test]
async fn graph_delete_moves_to_deleted_items_then_deletes_permanently() {
    let handles = SharedHandles::for_test(fixture::load(std::path::Path::new(FIXTURE)).unwrap());
    let fix = std::sync::Arc::clone(&handles.fixture);
    let app = graph::router(graph::AppState::for_test(handles));

    // Default folders, and a folder holding one, cannot be deleted.
    let (status, v) = send(&app, "DELETE", "/v1.0/me/mailFolders/inbox").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["code"], "ErrorDeleteDistinguishedFolder");

    // First delete is recoverable: Work moves under Deleted Items with
    // its subtree and every message intact.
    let (status, v) = send(&app, "DELETE", "/v1.0/me/mailFolders/mbx-work").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{v}");
    {
        let f = fix.read().unwrap();
        assert_eq!(
            mailbox(&f, "mbx-work").unwrap().parent_id.as_deref(),
            Some("mbx-trash")
        );
        assert!(mailbox(&f, "mbx-work-sub").is_some());
        for id in ["email-solo", "email-shared", "email-sub"] {
            assert!(email(&f, id).is_some(), "{id} lost by a recoverable delete");
        }
    }

    // Deleting it from Deleted Items is permanent: the subtree and every
    // message in it go, including one also filed elsewhere.
    let (status, v) = send(&app, "DELETE", "/v1.0/me/mailFolders/mbx-work").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{v}");
    let f = fix.read().unwrap();
    assert_no_dangling(&f);
    assert!(mailbox(&f, "mbx-work").is_none());
    assert!(mailbox(&f, "mbx-work-sub").is_none());
    for id in ["email-solo", "email-shared", "email-sub"] {
        assert!(email(&f, id).is_none(), "{id} survived a permanent delete");
    }
    assert!(email(&f, "email-tagged").is_some());
    assert!(f.acls.iter().all(|a| a.mailbox_id != "mbx-work"));
}

#[tokio::test]
async fn graph_delete_without_deleted_items_is_refused_not_made_permanent() {
    let mut raw = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    raw.mailboxes.retain(|m| m.id != "mbx-trash");
    let handles = SharedHandles::for_test(raw);
    let fix = std::sync::Arc::clone(&handles.fixture);
    let app = graph::router(graph::AppState::for_test(handles));
    let (status, v) = send(&app, "DELETE", "/v1.0/me/mailFolders/mbx-tag").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(mailbox(&fix.read().unwrap(), "mbx-tag").is_some());
}

// -- Gmail -------------------------------------------------------------

#[tokio::test]
async fn gmail_label_delete_strips_the_label_and_keeps_every_message() {
    let handles = SharedHandles::for_test(fixture::load(std::path::Path::new(FIXTURE)).unwrap());
    let fix = std::sync::Arc::clone(&handles.fixture);
    let app = gmail::router(gmail::AppState::for_test(handles));
    let (_, profile) = send(&app, "GET", "/gmail/v1/users/me/profile").await;
    let history_id = profile["historyId"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| profile["historyId"].to_string());

    let (status, _) = send(&app, "DELETE", "/gmail/v1/users/me/labels/Label_mbx-tag").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&app, "DELETE", "/gmail/v1/users/me/labels/Label_mbx-work").await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    {
        let f = fix.read().unwrap();
        assert_no_dangling(&f);
        // Tagged by membership AND by a same-named keyword: both go, or
        // the message would still carry a label that no longer exists.
        let tagged = email(&f, "email-tagged").unwrap();
        assert_eq!(tagged.mailbox_ids, ["mbx-inbox"]);
        assert!(!tagged.keywords.iter().any(|k| k == "mbx-tag"));
        assert!(
            !f.gmail_label_ids(tagged)
                .iter()
                .any(|l| l == "Label_mbx-tag")
        );
        // Its only label gone, a message lands in All Mail; none is lost.
        assert_eq!(
            email(&f, "email-solo").unwrap().mailbox_ids,
            ["mbx-archive"]
        );
        assert_eq!(
            email(&f, "email-shared").unwrap().mailbox_ids,
            ["mbx-inbox"]
        );
        // The child label survives, re-parented to the top.
        assert_eq!(mailbox(&f, "mbx-work-sub").unwrap().parent_id, None);
        assert!(f.acls.iter().all(|a| a.mailbox_id != "mbx-work"));
    }

    // history.list reports the removal per message.
    let (status, v) = send(
        &app,
        "GET",
        &format!("/gmail/v1/users/me/history?startHistoryId={history_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let removed: Vec<(String, Vec<String>)> = v["history"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|h| h["labelsRemoved"].as_array().cloned().unwrap_or_default())
        .map(|r| {
            (
                r["message"]["id"].as_str().unwrap().to_string(),
                serde_json::from_value(r["labelIds"].clone()).unwrap(),
            )
        })
        .collect();
    for (id, label) in [
        ("email-tagged", "Label_mbx-tag"),
        ("email-solo", "Label_mbx-work"),
        ("email-shared", "Label_mbx-work"),
    ] {
        assert!(
            removed
                .iter()
                .any(|(m, labels)| m == id && labels.iter().any(|l| l == label)),
            "no labelsRemoved {label} for {id}: {v}"
        );
    }
}

#[tokio::test]
async fn gmail_label_delete_without_all_mail_is_refused_before_any_change() {
    let mut raw = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    raw.mailboxes.retain(|m| m.id != "mbx-archive");
    let handles = SharedHandles::for_test(raw);
    let fix = std::sync::Arc::clone(&handles.fixture);
    let app = gmail::router(gmail::AppState::for_test(handles));
    let before = fix.read().unwrap().state_for("account-1").to_string();
    let (status, v) = send(&app, "DELETE", "/gmail/v1/users/me/labels/Label_mbx-work").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let f = fix.read().unwrap();
    assert_eq!(f.state_for("account-1"), before, "refusal must not mutate");
    assert!(mailbox(&f, "mbx-work").is_some());
    assert_eq!(email(&f, "email-shared").unwrap().mailbox_ids.len(), 2);
}

// -- JMAP: a reissued id would fold destroy + create ---------------------

#[tokio::test]
async fn jmap_create_after_destroy_gets_a_fresh_id() {
    let handles = SharedHandles::for_test(fixture::load(std::path::Path::new(FIXTURE)).unwrap());
    let app = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(handles));
    let call = |args: Value| {
        let app = app.clone();
        async move {
            let body = json!({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                "methodCalls": [["Mailbox/set", args, "c0"]],
            });
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/jmap/api")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            v["methodResponses"][0][1].clone()
        }
    };
    let created = call(json!({
        "accountId": "account-1",
        "create": { "a": { "name": "First" } }
    }))
    .await;
    let first = created["created"]["a"]["id"].as_str().unwrap().to_string();
    let destroyed = call(json!({ "accountId": "account-1", "destroy": [first] })).await;
    assert_eq!(destroyed["destroyed"], json!([first]), "{destroyed}");
    let again = call(json!({
        "accountId": "account-1",
        "create": { "b": { "name": "Second" } }
    }))
    .await;
    let second = again["created"]["b"]["id"].as_str().unwrap();
    assert_ne!(second, first, "destroyed mailbox id reissued");
}

#[tokio::test]
async fn recoverable_graph_delete_refuses_an_occupied_destination() {
    let fixture = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "recoverable-collision" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "trash", name = "Deleted Items", role = "trash" })
        mailbox({ id = "old-work", name = "work", parent_id = "trash" })
        mailbox({ id = "work", name = "Work" })
    "#,
        "@recoverable-collision",
    )
    .unwrap();
    let handles = SharedHandles::for_test(fixture);
    let app = graph::router(graph::AppState::for_test(handles.clone()));
    let (status, body) = send(&app, "DELETE", "/v1.0/me/mailFolders/work").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "ErrorInvalidRequest");
    let fix = handles.fixture.read().unwrap();
    assert_eq!(fix.primary_state(), handles.baseline.primary_state());
    assert_eq!(fix.mailbox_by_id("work").unwrap().parent_id, None);
}
