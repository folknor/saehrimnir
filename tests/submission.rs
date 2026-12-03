#![allow(clippy::unwrap_used)]

//! JMAP EmailSubmission records and the `Email/set` create body model:
//! the scheduled-send lifecycle bifrost's reschedule drives (create held,
//! read back with `EmailSubmission/get`, cancel guarded by `ifInState`),
//! envelope derivation, attachments from `Blob/upload`, the generated
//! Message-ID, and `Email/queryChanges`.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, routes};

const IDENTITY: &str = "identity-account-1-test_example_com";

fn app() -> axum::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn call(app: &axum::Router, method: &str, args: Value) -> Value {
    let envelope = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": [[method, args, "c0"]],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["methodResponses"].clone()
}

async fn upload_status(
    app: &axum::Router,
    account: &str,
    content_type: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/jmap/upload/{account}"))
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

async fn upload(app: &axum::Router, account: &str, content_type: &str, bytes: &[u8]) -> String {
    let (status, body) = upload_status(app, account, content_type, bytes).await;
    assert_eq!(status, StatusCode::CREATED);
    body["blobId"].as_str().unwrap().to_string()
}

fn held_envelope(until: &str) -> Value {
    json!({
        "mailFrom": { "email": "test@example.com", "parameters": { "HOLDUNTIL": until } },
        "rcptTo": [{ "email": "bob@example.com", "parameters": null }],
    })
}

async fn submission_get(app: &axum::Router, ids: Value) -> Value {
    call(
        app,
        "EmailSubmission/get",
        json!({ "accountId": "account-1", "ids": ids }),
    )
    .await[0][1]
        .clone()
}

async fn draft_guard(app: &axum::Router, id: &str) -> Value {
    let response = call(app, "EmailSubmission/query", json!({
        "accountId": "account-1", "limit": 1,
        "filter": { "operator": "AND", "conditions": [
            { "emailIds": [id] },
            { "operator": "OR", "conditions": [{ "undoStatus": "pending" }, { "undoStatus": "final" }] }
        ] }
    })).await;
    assert_eq!(response[0][0], "EmailSubmission/query", "{response}");
    response[0][1]["ids"].clone()
}

/// The reschedule preflight in bifrost reads the row by id and requires
/// it pending, with an identity, the email, an envelope and recipients;
/// it then cancels with `ifInState` set to the read's state. A stale
/// state is a method-level `stateMismatch` that changes nothing, which
/// is what keeps two concurrent reschedules from both replacing a send.
#[tokio::test]
async fn scheduled_submission_is_pending_readable_and_cancelable_once() {
    let app = app();
    let created = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "create": { "s": {
                "identityId": IDENTITY,
                "emailId": "draft-001",
                "envelope": held_envelope("2026-03-01T09:00:00Z"),
            } },
        }),
    )
    .await;
    let set = &created[0][1];
    assert_eq!(set["created"]["s"]["id"], "submission-1", "{created:?}");
    assert_eq!(set["created"]["s"]["undoStatus"], "pending");
    assert_eq!(set["created"]["s"]["sendAt"], "2026-03-01T09:00:00Z");
    assert_ne!(set["oldState"], set["newState"]);
    assert_eq!(
        draft_guard(&app, "draft-001").await,
        json!(["submission-1"])
    );
    assert_eq!(draft_guard(&app, "some-other-draft").await, json!([]));

    let got = submission_get(&app, json!(["submission-1", "submission-9"])).await;
    assert_eq!(got["notFound"], json!(["submission-9"]));
    let row = &got["list"][0];
    assert_eq!(row["id"], "submission-1");
    assert_eq!(row["identityId"], IDENTITY);
    assert_eq!(row["emailId"], "draft-001");
    assert_eq!(row["threadId"], "draft-001");
    assert_eq!(row["undoStatus"], "pending");
    assert_eq!(row["envelope"]["mailFrom"]["email"], "test@example.com");
    assert_eq!(
        row["envelope"]["mailFrom"]["parameters"]["HOLDUNTIL"],
        "2026-03-01T09:00:00Z"
    );
    assert_eq!(row["envelope"]["rcptTo"][0]["email"], "bob@example.com");
    let state = got["state"].as_str().unwrap().to_string();
    assert_eq!(state, set["newState"]);

    let cancel = |if_in_state: &str| {
        json!({
            "accountId": "account-1",
            "ifInState": if_in_state,
            "update": { "submission-1": { "undoStatus": "canceled" } },
        })
    };
    let stale = call(&app, "EmailSubmission/set", cancel("stale")).await;
    assert_eq!(stale[0][0], "error");
    assert_eq!(stale[0][1]["type"], "stateMismatch");
    assert_eq!(
        submission_get(&app, json!(["submission-1"])).await["list"][0]["undoStatus"],
        "pending",
        "a refused guard changes nothing"
    );

    let ok = call(&app, "EmailSubmission/set", cancel(&state)).await;
    assert_eq!(
        ok[0][1]["updated"],
        json!({ "submission-1": null }),
        "{ok:?}"
    );
    assert_eq!(ok[0][1]["oldState"], state.as_str());
    assert_ne!(ok[0][1]["newState"], state.as_str());
    assert_eq!(draft_guard(&app, "draft-001").await, json!([]));
    // The loser of a race re-reads, sees canceled, and stops; a guard on
    // the old state is now refused.
    let again = call(&app, "EmailSubmission/set", cancel(&state)).await;
    assert_eq!(again[0][1]["type"], "stateMismatch");
    let after = submission_get(&app, Value::Null).await;
    assert_eq!(after["list"][0]["undoStatus"], "canceled");
    // Canceling a canceled row is an unchanged success.
    let twice = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "update": { "submission-1": { "undoStatus": "canceled" } },
        }),
    )
    .await;
    assert_eq!(twice[0][1]["updated"], json!({ "submission-1": null }));
    assert_eq!(twice[0][1]["oldState"], twice[0][1]["newState"]);
}

/// A submission without a hold is final at once: it cannot be canceled,
/// only `undoStatus` may be patched, unknown ids are `notFound`, and a
/// destroy removes the row without touching the email.
#[tokio::test]
async fn final_submissions_refuse_cancel_and_destroy_drops_the_row() {
    let app = app();
    let created = call(
        &app,
        "EmailSubmission/set",
        json!({ "accountId": "account-1", "create": { "s": { "emailId": "draft-001" } } }),
    )
    .await;
    assert_eq!(created[0][1]["created"]["s"]["undoStatus"], "final");
    let row = &submission_get(&app, Value::Null).await["list"][0];
    // No identity named: stored null, envelope derived from the headers.
    assert!(row["identityId"].is_null());
    assert_eq!(row["envelope"]["mailFrom"]["email"], "test@example.com");
    assert_eq!(
        row["envelope"]["rcptTo"],
        json!([{ "email": "bob@example.com", "parameters": null }])
    );

    let res = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "update": {
                "submission-1": { "undoStatus": "canceled" },
                "submission-7": { "undoStatus": "canceled" },
            },
            "destroy": ["submission-8"],
        }),
    )
    .await;
    let set = &res[0][1];
    assert_eq!(set["notUpdated"]["submission-1"]["type"], "cannotUnsend");
    assert_eq!(set["notUpdated"]["submission-7"]["type"], "notFound");
    assert_eq!(set["notDestroyed"]["submission-8"]["type"], "notFound");
    assert_eq!(set["oldState"], set["newState"], "nothing changed");

    let res = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "update": { "submission-1": { "emailId": "email-001" } },
        }),
    )
    .await;
    assert_eq!(
        res[0][1]["notUpdated"]["submission-1"]["properties"],
        json!(["emailId"])
    );

    let res = call(
        &app,
        "EmailSubmission/set",
        json!({ "accountId": "account-1", "destroy": ["submission-1"] }),
    )
    .await;
    assert_eq!(res[0][1]["destroyed"], json!(["submission-1"]));
    assert_eq!(submission_get(&app, Value::Null).await["list"], json!([]));
    // A later create never reissues the destroyed id.
    let next = call(
        &app,
        "EmailSubmission/set",
        json!({ "accountId": "account-1", "create": { "t": { "emailId": "draft-001" } } }),
    )
    .await;
    assert_eq!(next[0][1]["created"]["t"]["id"], "submission-2");
}

/// FUTURERELEASE parameters are validated rather than detected by key
/// presence; a submission whose envelope reaches nobody is refused.
#[tokio::test]
async fn malformed_holds_and_empty_envelopes_are_refused() {
    let app = app();
    let refused = |envelope: Value| {
        json!({
            "accountId": "account-1",
            "create": { "s": { "identityId": IDENTITY, "emailId": "draft-001", "envelope": envelope } },
        })
    };
    for (envelope, kind) in [
        (held_envelope("tomorrow"), "invalidProperties"),
        (
            json!({
                "mailFrom": { "email": "test@example.com", "parameters": { "holduntil": null } },
                "rcptTo": [{ "email": "bob@example.com" }],
            }),
            "invalidProperties",
        ),
        (
            json!({
                "mailFrom": {
                    "email": "test@example.com",
                    "parameters": { "holduntil": "2026-03-01T09:00:00Z", "holdfor": "60" },
                },
                "rcptTo": [{ "email": "bob@example.com" }],
            }),
            "invalidProperties",
        ),
        (
            json!({ "mailFrom": { "email": "test@example.com" }, "rcptTo": [] }),
            "noRecipients",
        ),
    ] {
        let res = call(&app, "EmailSubmission/set", refused(envelope.clone())).await;
        assert_eq!(
            res[0][1]["notCreated"]["s"]["type"], kind,
            "{envelope}: {res:?}"
        );
    }
    assert_eq!(submission_get(&app, Value::Null).await["list"], json!([]));

    let held_for = call(
        &app,
        "EmailSubmission/set",
        refused(json!({
            "mailFrom": { "email": "test@example.com", "parameters": { "HOLDFOR": "3600" } },
            "rcptTo": [{ "email": "bob@example.com" }],
        })),
    )
    .await;
    assert_eq!(held_for[0][1]["created"]["s"]["undoStatus"], "pending");
}

/// Bifrost rebuilds a draft with fresh bodyValues for edited leaves and
/// the old blob id plus raw Content-* fields for every untouched leaf.
#[tokio::test]
async fn structured_draft_replacement_carries_body_attachments_and_headers() {
    let app = app();
    let bytes = b"%PDF-1.4 tiny";
    let blob = upload(&app, "account-1", "application/pdf", bytes).await;
    let created = call(&app, "Email/set", json!({
        "accountId": "account-1",
        "create": { "source": {
            "mailboxIds": { "mbx-drafts": true },
            "keywords": { "$draft": true },
            "from": [{ "email": "test@example.com" }],
            "to": [{ "email": "bob@example.com" }],
            "subject": "Keep subject",
            "header:X-Trace": "  raw\r\n folded",
            "bodyStructure": { "type": "multipart/mixed", "subParts": [
                { "type": "multipart/alternative", "subParts": [
                    { "type": "text/plain", "partId": "plain" },
                    { "type": "text/html", "partId": "html" }
                ] },
                { "blobId": blob, "type": "application/pdf", "name": "a; \"b.pdf", "cid": "pdf" }
            ] },
            "bodyValues": { "plain": { "value": "old" }, "html": { "value": "<p>keep λ</p>\n" } }
        } }
    })).await;
    let id = created[0][1]["created"]["source"]["id"].as_str().unwrap();
    assert_eq!(draft_guard(&app, id).await, json!([]));
    let fetched = call(&app, "Email/get", json!({
        "accountId": "account-1", "ids": [id],
        "properties": ["id", "from", "mailboxIds", "keywords", "headers", "bodyStructure"],
        "bodyProperties": ["partId", "blobId", "type", "name", "disposition", "cid", "headers", "subParts"]
    })).await;
    let source = &fetched[0][1]["list"][0];
    let root = &source["bodyStructure"];
    assert_eq!(root["type"], "multipart/mixed");
    assert!(root["blobId"].is_null());
    let old_html = &root["subParts"][0]["subParts"][1];
    assert_eq!(old_html["type"], "text/html");
    assert_eq!(old_html["blobId"], format!("blob-{id}-html"));

    let carry = |leaf: &Value| {
        let mut part = json!({ "blobId": leaf["blobId"] });
        for header in leaf["headers"].as_array().unwrap() {
            let name = header["name"].as_str().unwrap();
            if !name.eq_ignore_ascii_case("Content-Transfer-Encoding") {
                part[format!("header:{name}")] = header["value"].clone();
            }
        }
        part
    };
    let mut replacement = json!({
        "mailboxIds": source["mailboxIds"], "keywords": source["keywords"],
        "messageId": ["replacement@example.com"],
        "bodyStructure": { "type": "multipart/mixed", "subParts": [
            { "type": "multipart/alternative", "subParts": [
                { "type": "text/plain", "partId": "edited" },
                carry(old_html)
            ] },
            carry(&root["subParts"][1])
        ] },
        "bodyValues": { "edited": { "value": "new" } }
    });
    for field in source["headers"].as_array().unwrap() {
        let name = field["name"].as_str().unwrap();
        if ["From", "To", "Subject", "X-Trace"].contains(&name) {
            replacement[format!("header:{name}")] = field["value"].clone();
        }
    }
    let mut bad = replacement.clone();
    bad["bodyStructure"]["subParts"][0]["subParts"][1]["blobId"] = json!("private-or-missing");
    let rejected = call(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1", "create": { "bad": bad }
        }),
    )
    .await;
    assert_eq!(rejected[0][1]["notCreated"]["bad"]["type"], "blobNotFound");
    assert_eq!(
        rejected[0][1]["notCreated"]["bad"]["notFound"],
        json!(["private-or-missing"])
    );

    let written = call(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1", "ifInState": fetched[0][1]["state"],
            "create": { "edited": replacement }
        }),
    )
    .await;
    let edited = written[0][1]["created"]["edited"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{written}"));
    let retired = call(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1", "ifInState": written[0][1]["newState"], "destroy": [id]
        }),
    )
    .await;
    assert_eq!(retired[0][1]["destroyed"], json!([id]));
    let reread = call(
        &app,
        "Email/get",
        json!({
            "accountId": "account-1", "ids": [edited], "fetchAllBodyValues": true,
            "properties": ["headers", "bodyStructure", "header:X-Trace"]
        }),
    )
    .await;
    let email = &reread[0][1]["list"][0];
    for (list, expected) in [("textBody", "new"), ("htmlBody", "<p>keep λ</p>\n")] {
        let part = email[list][0]["partId"].as_str().unwrap();
        assert_eq!(email["bodyValues"][part]["value"], expected);
    }
    assert_eq!(email["header:X-Trace"], "  raw\r\n folded");
    assert_eq!(email["subject"], "Keep subject");
    assert_eq!(email["from"][0]["email"], "test@example.com");
    assert_eq!(email["messageId"], json!(["replacement@example.com"]));
    let attachment = &email["bodyStructure"]["subParts"][1];
    assert_eq!(attachment["headers"], root["subParts"][1]["headers"]);
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/jmap/download/account-1/{blob}/attachment"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        bytes
    );
}

/// Two submissions of one email in one call, the first destroying it on
/// success: both are judged before any onSuccess action runs, so the
/// second still finds its email.
#[tokio::test]
async fn on_success_actions_run_after_every_submission_is_judged() {
    let app = app();
    let res = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "create": {
                "a": { "emailId": "draft-001" },
                "b": { "emailId": "draft-001" },
            },
            "onSuccessDestroyEmail": ["#a"],
        }),
    )
    .await;
    assert_eq!(res[0][1]["created"]["a"]["id"], "submission-1", "{res:?}");
    assert_eq!(res[0][1]["created"]["b"]["id"], "submission-2", "{res:?}");
    assert_eq!(res[1][0], "Email/set");
    assert_eq!(res[1][1]["destroyed"], json!(["draft-001"]));
}

/// bifrost's create: `bodyStructure` of multipart/mixed holding a
/// multipart/alternative text + html pair and one uploaded attachment.
/// The attachment is stored and served; both the text/plain and the
/// text/html values are stored and read back in their own lists (with
/// bifrost's RFC spelling `fetchHTMLBodyValues`); a Message-ID is
/// generated.
#[tokio::test]
async fn email_set_create_stores_uploaded_attachments_and_generates_message_id() {
    let app = app();
    let blob = upload(&app, "account-1", "application/pdf", b"%PDF-1.4 tiny").await;
    let res = call(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "create": { "e": {
                "mailboxIds": { "mbx-drafts": true },
                "from": [{ "email": "test@example.com" }],
                "to": [{ "email": "bob@example.com" }],
                "subject": "With attachment",
                "bodyStructure": {
                    "type": "multipart/mixed",
                    "subParts": [
                        {
                            "type": "multipart/alternative",
                            "subParts": [
                                { "partId": "text", "type": "text/plain" },
                                { "partId": "html", "type": "text/html" },
                            ],
                        },
                        { "blobId": blob, "type": "application/pdf", "name": "a.pdf", "disposition": "attachment" },
                    ],
                },
                "bodyValues": {
                    "html": { "value": "<p>rich</p>" },
                    "text": { "value": "plain" },
                },
            } },
        }),
    )
    .await;
    let id = res[0][1]["created"]["e"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{res:?}"))
        .to_string();
    let got = call(
        &app,
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": [id],
            "fetchTextBodyValues": true,
            "fetchHTMLBodyValues": true,
        }),
    )
    .await;
    let email = &got[0][1]["list"][0];
    let html_part = email["htmlBody"][0]["partId"].as_str().unwrap();
    assert_eq!(email["htmlBody"][0]["type"], "text/html");
    assert_eq!(email["bodyValues"][html_part]["value"], "<p>rich</p>");
    assert_eq!(email["hasAttachment"], true);
    assert_eq!(email["attachments"][0]["blobId"], blob.as_str());
    assert_eq!(email["attachments"][0]["name"], "a.pdf");
    assert_eq!(email["attachments"][0]["type"], "application/pdf");
    assert_eq!(email["attachments"][0]["size"], 13);
    assert_eq!(
        email["messageId"],
        json!([format!("{id}@saehrimnir.invalid")])
    );
    let text_part = email["textBody"][0]["partId"].as_str().unwrap();
    assert_eq!(email["bodyValues"][text_part]["value"], "plain");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/jmap/download/account-1/{blob}/a.pdf"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"%PDF-1.4 tiny");
}

/// Every unresolvable blob id is named in one `blobNotFound`, including
/// one uploaded to another (declared) account; nothing is created. An
/// upload to an undeclared account is refused outright.
#[tokio::test]
async fn email_set_create_refuses_unknown_and_foreign_blobs() {
    let fix = fixture::load(std::path::Path::new("fixtures/push-namespaces.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let (status, _) = upload_status(&app, "account-nobody", "text/plain", b"x").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let foreign = upload(&app, "account-shared", "text/plain", b"x").await;
    let res = call(
        &app,
        "Email/set",
        json!({
            "accountId": "account-personal",
            "create": { "e": {
                "mailboxIds": { "mbx-personal-inbox": true },
                "textBody": [{ "partId": "t", "type": "text/plain" }],
                "attachments": [{ "blobId": foreign }, { "blobId": "nope" }],
                "bodyValues": { "t": { "value": "hi" } },
            } },
        }),
    )
    .await;
    let err = &res[0][1]["notCreated"]["e"];
    assert_eq!(err["type"], "blobNotFound", "{res:?}");
    assert_eq!(err["notFound"], json!([foreign, "nope"]));

    // Malformed body shapes are refused naming the property, never
    // reinterpreted: both forms at once, a blob in a text list, a partId
    // in attachments, content on a multipart node.
    let app = self::app();
    for (create, prop) in [
        (
            json!({
                "bodyStructure": { "partId": "t", "type": "text/plain" },
                "textBody": [{ "partId": "t" }],
            }),
            "textBody",
        ),
        (json!({ "textBody": [{ "blobId": "b" }] }), "textBody"),
        (
            json!({ "textBody": [{ "partId": "t", "type": "text/html" }] }),
            "textBody",
        ),
        (
            json!({ "htmlBody": [{ "partId": "t", "type": "text/plain" }] }),
            "htmlBody",
        ),
        (json!({ "attachments": [{ "partId": "t" }] }), "attachments"),
        (
            json!({ "bodyStructure": { "type": "multipart/mixed", "blobId": "missing", "subParts": [] } }),
            "bodyStructure",
        ),
    ] {
        let mut create = create;
        create["mailboxIds"] = json!({ "mbx-drafts": true });
        create["bodyValues"] = json!({ "t": { "value": "hi" } });
        let res = call(
            &app,
            "Email/set",
            json!({ "accountId": "account-1", "create": { "e": create.clone() } }),
        )
        .await;
        assert_eq!(
            res[0][1]["notCreated"]["e"]["properties"],
            json!([prop]),
            "{create}: {res:?}"
        );
    }
}

/// The create body is stored whole or refused, never flattened: shapes
/// the stored plain + HTML pair cannot serve back are `invalidProperties`
/// on `bodyStructure` (two plain siblings, HTML-first alternative, a
/// `multipart/related`, a parameter beyond `charset=utf-8`); a leaf's
/// role comes from its place in the tree, so a
/// `text/html` attachment after the body stays an attachment.
#[tokio::test]
async fn email_set_create_body_is_stored_whole_or_refused() {
    let app = app();
    let leaf = |id: &str, t: &str| json!({ "partId": id, "type": t });
    for structure in [
        json!({ "type": "multipart/mixed", "subParts": [leaf("a", "text/plain"), leaf("b", "text/plain")] }),
        json!({ "type": "multipart/alternative", "subParts": [leaf("b", "text/html"), leaf("a", "text/plain")] }),
        json!({ "type": "multipart/related", "subParts": [leaf("a", "text/plain")] }),
        leaf("a", "text/plain; format=flowed"),
        leaf("a", "text/calendar"),
    ] {
        let res = call(
            &app,
            "Email/set",
            json!({
                "accountId": "account-1",
                "create": { "e": {
                    "mailboxIds": { "mbx-drafts": true },
                    "bodyStructure": structure.clone(),
                    "bodyValues": { "a": { "value": "" }, "b": { "value": "<p>b</p>" } },
                } },
            }),
        )
        .await;
        assert_eq!(
            res[0][1]["notCreated"]["e"]["properties"],
            json!(["bodyStructure"]),
            "{structure}: {res:?}"
        );
    }

    // HTML-only body plus a CID-bearing text/html attachment.
    let blob = upload(&app, "account-1", "text/html", b"<p>attached</p>").await;
    let res = call(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "create": { "e": {
                "mailboxIds": { "mbx-drafts": true },
                "bodyStructure": { "type": "multipart/mixed", "subParts": [
                    leaf("h", "text/html"),
                    { "blobId": blob, "type": "text/html", "cid": "c1" },
                ] },
                "bodyValues": { "h": { "value": "<p>only</p>" } },
            } },
        }),
    )
    .await;
    let id = res[0][1]["created"]["e"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{res:?}"))
        .to_string();
    let got = call(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": [id], "fetchAllBodyValues": true }),
    )
    .await;
    let email = &got[0][1]["list"][0];
    assert_eq!(email["textBody"], json!([]));
    let part = email["htmlBody"][0]["partId"].as_str().unwrap();
    assert_eq!(email["bodyValues"][part]["value"], "<p>only</p>");
    assert_eq!(email["attachments"][0]["type"], "text/html");
    assert_eq!(email["attachments"][0]["cid"], "c1");
}

/// Two submissions of one email, one patch valid and one not: the email
/// gets ONE outcome, and nothing of a refused set of patches applies.
/// A `null` undoStatus is refused rather than read as an empty patch,
/// so it cannot authorize an onSuccess action.
#[tokio::test]
async fn implicit_email_set_reports_one_outcome_per_email() {
    let app = app();
    let res = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "create": {
                "a": { "emailId": "draft-001" },
                "b": { "emailId": "draft-001" },
            },
            "onSuccessUpdateEmail": {
                "#a": { "keywords/$seen": true },
                "#b": { "mailboxIds/mbx-drafts": null },
            },
        }),
    )
    .await;
    let implicit = &res[1][1];
    assert!(implicit["updated"].is_null(), "{res:?}");
    assert_eq!(
        implicit["notUpdated"]["draft-001"]["properties"],
        json!(["mailboxIds"])
    );
    let got = call(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["draft-001"], "properties": ["keywords"] }),
    )
    .await;
    assert!(
        got[0][1]["list"][0]["keywords"].get("$seen").is_none(),
        "{got:?}"
    );

    let res = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "update": { "submission-1": { "undoStatus": null } },
            "onSuccessDestroyEmail": ["submission-1"],
        }),
    )
    .await;
    assert_eq!(
        res[0][1]["notUpdated"]["submission-1"]["properties"],
        json!(["undoStatus"]),
        "{res:?}"
    );
    assert!(res[1][1]["destroyed"].is_null(), "{res:?}");
}

/// SMTP keywords are case-insensitive: a hold given twice under two
/// spellings is refused rather than resolved by map order.
#[tokio::test]
async fn duplicate_hold_parameters_are_refused() {
    let app = app();
    let res = call(
        &app,
        "EmailSubmission/set",
        json!({
            "accountId": "account-1",
            "create": { "s": {
                "emailId": "draft-001",
                "envelope": {
                    "mailFrom": {
                        "email": "test@example.com",
                        "parameters": { "HOLDUNTIL": "2026-03-01T09:00:00Z", "holduntil": "garbage" },
                    },
                    "rcptTo": [{ "email": "bob@example.com" }],
                },
            } },
        }),
    )
    .await;
    assert_eq!(
        res[0][1]["notCreated"]["s"]["properties"],
        json!(["envelope"]),
        "{res:?}"
    );
}

/// RFC-shaped refusal instead of `unknownMethod` (which bifrost reads as
/// a capability change): no query history is kept.
#[tokio::test]
async fn email_query_changes_cannot_calculate() {
    let res = call(
        &app(),
        "Email/queryChanges",
        json!({ "accountId": "account-1", "sinceQueryState": "x" }),
    )
    .await;
    assert_eq!(res[0][0], "error");
    assert_eq!(res[0][1]["type"], "cannotCalculateChanges");
}
