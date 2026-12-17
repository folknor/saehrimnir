//! A Graph draft content edit across protocols, against
//! `fixtures/send-small.toml` (one structured draft, `draft-001`, in
//! Drafts). Exchange edits a draft in place under one item id; JMAP
//! (RFC 8621 section 4: only `keywords` and `mailboxIds` change) and
//! Gmail (a message id names fixed content) must see the edit as one
//! message replaced by another. So the email under the Graph item is
//! replaced: Graph keeps the id and sees one update, JMAP and Gmail see
//! the old id destroyed and a new one created, the old blob URL stops
//! serving, and the retired id stays reserved.

#![allow(clippy::unwrap_used)]

use std::path::Path;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use saehrimnir::shared::SharedHandles;
use saehrimnir::{
    fixture::{self, ChangeOp, ChangeStep},
    gmail, graph, routes,
};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Apps {
    graph: Router,
    jmap: Router,
    gmail: Router,
    handles: SharedHandles,
}

fn apps(change_script: Vec<ChangeStep>) -> Apps {
    let mut fix = fixture::load(Path::new("fixtures/send-small.toml")).unwrap();
    fix.change_script = change_script;
    let handles = SharedHandles::for_test(fix);
    Apps {
        graph: graph::router(graph::AppState::for_test(handles.clone())),
        jmap: routes::router(routes::AppState::for_test(handles.clone())),
        gmail: gmail::router(gmail::AppState::for_test(handles.clone())),
        handles,
    }
}

async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn jmap(apps: &Apps, calls: Value) -> Value {
    let (status, v) = send(
        &apps.jmap,
        "POST",
        "/jmap/api",
        Some(json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": calls,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v
}

/// The live email under Graph item `graph_id`.
fn email_under(apps: &Apps, graph_id: &str) -> Option<String> {
    let fix = apps.handles.fixture.read().unwrap();
    fix.emails
        .iter()
        .find(|e| e.graph_id() == graph_id)
        .map(|e| e.id.clone())
}

async fn drafts_delta_link(apps: &Apps) -> String {
    let (_, latest) = send(
        &apps.graph,
        "GET",
        "/v1.0/me/mailFolders/mbx-drafts/messages/delta?$deltatoken=latest",
        None,
    )
    .await;
    let link = latest["@odata.deltaLink"].as_str().unwrap();
    link.split_once("graph.microsoft.com")
        .map_or(link, |(_, rest)| rest)
        .to_string()
}

async fn edit_subject(apps: &Apps, subject: &str) -> Value {
    let (status, patched) = send(
        &apps.graph,
        "PATCH",
        "/v1.0/me/messages/draft-001",
        Some(json!({ "subject": subject })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    patched
}

#[tokio::test]
async fn a_graph_draft_edit_replaces_the_message_for_jmap_and_gmail_only() {
    let apps = apps(Vec::new());
    let before = jmap(
        &apps,
        json!([["Email/get", {
        "accountId": "account-1", "ids": ["draft-001"], "properties": ["blobId", "subject"],
    }, "0"]]),
    )
    .await;
    let since = before["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();
    let old_blob = before["methodResponses"][0][1]["list"][0]["blobId"]
        .as_str()
        .unwrap()
        .to_string();
    let delta = drafts_delta_link(&apps).await;

    let (_, before_edit) = send(&apps.graph, "GET", "/v1.0/me/messages/draft-001", None).await;
    let patched = edit_subject(&apps, "Edited").await;
    assert_ne!(patched["@odata.etag"], before_edit["@odata.etag"]);
    assert_eq!(patched["id"], "draft-001");
    let new_id = email_under(&apps, "draft-001").unwrap();
    assert_ne!(new_id, "draft-001");

    // Graph: the same item, edited, one update on the delta.
    let (status, got) = send(&apps.graph, "GET", "/v1.0/me/messages/draft-001", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["subject"], "Edited");
    assert!(got["@odata.etag"].is_string());
    assert_eq!(got["@odata.etag"], patched["@odata.etag"]);
    let (_, rows) = send(&apps.graph, "GET", &delta, None).await;
    let rows = rows["value"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], "draft-001");
    assert!(rows[0].get("@removed").is_none());

    // JMAP: the old Email is gone, a new one carries the edit, and the
    // old whole-message blob no longer serves anything.
    let after = jmap(&apps, json!([
        ["Email/get", { "accountId": "account-1", "ids": ["draft-001", new_id], "properties": ["subject"] }, "0"],
        ["Email/changes", { "accountId": "account-1", "sinceState": since }, "1"],
    ]))
    .await;
    let got = &after["methodResponses"][0][1];
    assert_eq!(got["notFound"], json!(["draft-001"]));
    assert_eq!(got["list"][0]["subject"], "Edited");
    let changes = &after["methodResponses"][1][1];
    assert_eq!(changes["destroyed"], json!(["draft-001"]));
    assert_eq!(changes["created"], json!([new_id]));
    assert_eq!(changes["updated"], json!([]));
    let (status, _) = send(
        &apps.jmap,
        "GET",
        &format!("/jmap/download/account-1/{old_blob}/m.eml"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Gmail: the history records the replacement, and the old id is gone.
    let (_, history) = send(
        &apps.gmail,
        "GET",
        "/gmail/v1/users/me/history?startHistoryId=1",
        None,
    )
    .await;
    let record = &history["history"][0];
    assert_eq!(record["messagesDeleted"][0]["message"]["id"], "draft-001");
    assert_eq!(record["messagesAdded"][0]["message"]["id"], new_id.as_str());
    let (status, _) = send(
        &apps.gmail,
        "GET",
        "/gmail/v1/users/me/messages/draft-001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_an_edited_draft_elsewhere_tombstones_its_graph_item() {
    let apps = apps(Vec::new());
    edit_subject(&apps, "Edited").await;
    let delta = drafts_delta_link(&apps).await;
    let new_id = email_under(&apps, "draft-001").unwrap();

    let destroyed = jmap(
        &apps,
        json!([["Email/set", {
        "accountId": "account-1", "destroy": [new_id],
    }, "0"]]),
    )
    .await;
    assert_eq!(
        destroyed["methodResponses"][0][1]["destroyed"],
        json!([new_id])
    );

    let (_, rows) = send(&apps.graph, "GET", &delta, None).await;
    let rows = rows["value"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], "draft-001");
    assert_eq!(rows[0]["@removed"]["reason"], "deleted");
}

#[tokio::test]
async fn an_id_a_graph_edit_retired_is_never_issued_again() {
    let apps = apps(Vec::new());
    // Two edits retire draft-001 and then the first replacement.
    edit_subject(&apps, "First").await;
    let first = email_under(&apps, "draft-001").unwrap();
    edit_subject(&apps, "Second").await;
    let second = email_under(&apps, "draft-001").unwrap();
    assert_ne!(first, second);

    // A change script reauthoring the intermediate id is refused.
    {
        let mut fix = apps.handles.fixture.write().unwrap();
        let mut reauthored = fix.emails.iter().find(|e| e.id == second).unwrap().clone();
        reauthored.id.clone_from(&first);
        reauthored.subject = Some("Unrelated".into());
        fix.change_script = vec![ChangeStep {
            id: "reauthor".into(),
            ops: vec![ChangeOp::EmailCreate(Box::new(reauthored))],
        }];
    }
    let (status, refused) = send(&apps.jmap, "POST", "/test/fixture/step", Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["kind"], "reservedId");

    // A server mint skips the reserved ids too: it is never either one.
    let created = jmap(
        &apps,
        json!([["Email/set", {
        "accountId": "account-1",
        "create": { "c": { "mailboxIds": { "mbx-drafts": true }, "subject": "New" } },
    }, "0"]]),
    )
    .await;
    let minted = created["methodResponses"][0][1]["created"]["c"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !["draft-001", &first, &second].contains(&minted.as_str()),
        "{created}"
    );
}
