#![allow(clippy::unwrap_used)]

//! JMAP EmailSubmission records and the `Email/set` create body model:
//! the scheduled-send lifecycle a reschedule drives (create held,
//! read back with `EmailSubmission/get`, cancel guarded by `ifInState`),
//! envelope derivation, attachments from `Blob/upload`, the generated
//! Message-ID, and `Email/queryChanges`.

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, routes};

const IDENTITY: &str = "identity-account-1-test_example_com";

fn app() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn call(app: &saehrimnir::web::Router, method: &str, args: Value) -> Value {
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
    app: &saehrimnir::web::Router,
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

async fn upload(
    app: &saehrimnir::web::Router,
    account: &str,
    content_type: &str,
    bytes: &[u8],
) -> String {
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

async fn submission_get(app: &saehrimnir::web::Router, ids: Value) -> Value {
    call(
        app,
        "EmailSubmission/get",
        json!({ "accountId": "account-1", "ids": ids }),
    )
    .await[0][1]
        .clone()
}

async fn draft_guard(app: &saehrimnir::web::Router, id: &str) -> Value {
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

#[tokio::test]
async fn submission_query_sorts_before_resolving_an_anchor() {
    let app = app();
    let created = call(
        &app,
        "EmailSubmission/set",
        json!({"accountId": "account-1", "create": {
            "first": {"identityId": IDENTITY, "emailId": "draft-001",
                "envelope": held_envelope("2026-03-02T09:00:00Z")},
            "second": {"identityId": IDENTITY, "emailId": "draft-001",
                "envelope": held_envelope("2026-03-01T09:00:00Z")}
        }}),
    )
    .await;
    let first = &created[0][1]["created"]["first"]["id"];
    let second = &created[0][1]["created"]["second"]["id"];
    assert!(first.is_string() && second.is_string(), "{created}");
    let args = json!({
        "accountId": "account-1", "anchor": second, "anchorOffset": 1, "position": -1,
        "sort": [{"property": "emailId"}, {"property": "threadId"}, {"property": "sentAt"}]
    });
    let result = call(&app, "EmailSubmission/query", args).await;
    assert_eq!(result[0][1]["position"], 1, "{result}");
    assert_eq!(result[0][1]["ids"], json!([first]));

    for (sort, error) in [
        (json!([{"property": "other"}]), "unsupportedSort"),
        (json!([false]), "invalidArguments"),
    ] {
        let result = call(
            &app,
            "EmailSubmission/query",
            json!({"accountId": "account-1", "sort": sort}),
        )
        .await;
        assert_eq!(result[0][1]["type"], error);
    }
}

#[tokio::test]
async fn submission_query_filters_stored_rows_and_validates_every_branch() {
    let app = app();
    let created = call(
        &app,
        "EmailSubmission/set",
        json!({"accountId": "account-1", "create": {
            "first": {"identityId": IDENTITY, "emailId": "draft-001",
                "envelope": held_envelope("2026-03-01T10:00:00.5+01:00")},
            "second": {"identityId": IDENTITY, "emailId": "draft-001",
                "envelope": held_envelope("2026-03-01T09:00:00.7Z")}
        }}),
    )
    .await;
    let first = &created[0][1]["created"]["first"]["id"];
    let second = &created[0][1]["created"]["second"]["id"];
    assert!(first.is_string() && second.is_string(), "{created}");

    for (filter, expected) in [
        (json!({}), json!([first, second])),
        (
            json!({"identityIds": [IDENTITY], "emailIds": ["draft-001"],
                "threadIds": ["draft-001"], "undoStatus": "pending",
                "after": "2026-03-01T09:00:00.5Z", "before": "2026-03-01T09:00:00.7Z"}),
            json!([first]),
        ),
        (
            json!({"operator": "NOT", "conditions": [
                {"before": "2026-03-01T09:00:00.7Z"}, {"undoStatus": "canceled"}
            ]}),
            json!([second]),
        ),
        (json!({"identityIds": ["other"]}), json!([])),
        (json!({"threadIds": ["other"]}), json!([])),
        (json!({"emailIds": []}), json!([])),
        (json!({"undoStatus": "PENDING"}), json!([])),
    ] {
        let result = call(
            &app,
            "EmailSubmission/query",
            json!({"accountId": "account-1", "filter": filter}),
        )
        .await;
        assert_eq!(result[0][1]["ids"], expected, "filter {filter}: {result}");
    }

    for (condition, error) in [
        (json!({"emailIds": [1]}), "invalidArguments"),
        (json!({"undoStatus": null}), "invalidArguments"),
        (
            json!({"before": "2026-03-01T10:00:00+01:00"}),
            "invalidArguments",
        ),
        (
            json!({"operator": "XOR", "conditions": []}),
            "invalidArguments",
        ),
        (json!({"unimplemented": true}), "unsupportedFilter"),
    ] {
        let result = call(
            &app,
            "EmailSubmission/query",
            json!({"accountId": "account-1", "filter": {
                "operator": "OR", "conditions": [{}, condition]
            }}),
        )
        .await;
        assert_eq!(result[0][1]["type"], error, "{result}");
    }
}

/// The reschedule preflight reads the row by id and requires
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
        json!({ "accountId": "account-1", "create": { "s": { "emailId": "draft-001", "identityId": IDENTITY } } }),
    )
    .await;
    assert_eq!(created[0][1]["created"]["s"]["undoStatus"], "final");
    let row = &submission_get(&app, Value::Null).await["list"][0];
    // No envelope given: derived from the headers.
    assert_eq!(row["identityId"], IDENTITY);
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
        json!({ "accountId": "account-1", "create": { "t": { "emailId": "draft-001", "identityId": IDENTITY } } }),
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

/// A client rebuilds a draft with fresh bodyValues for edited leaves and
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
    assert_eq!(response.into_body().bytes().await.unwrap().as_ref(), bytes);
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
                "a": { "emailId": "draft-001", "identityId": IDENTITY },
                "b": { "emailId": "draft-001", "identityId": IDENTITY },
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

/// A create: `bodyStructure` of multipart/mixed holding a
/// multipart/alternative text + html pair and one uploaded attachment.
/// The attachment is stored and served; both the text/plain and the
/// text/html values are stored and read back in their own lists (with
/// the RFC spelling `fetchHTMLBodyValues`); a Message-ID is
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
    let bytes = resp.into_body().bytes().await.unwrap();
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
                "a": { "emailId": "draft-001", "identityId": IDENTITY },
                "b": { "emailId": "draft-001", "identityId": IDENTITY },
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
                "identityId": IDENTITY,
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

/// RFC-shaped refusal instead of `unknownMethod` (which a client may read as
/// a lost capability): no query history is kept.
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

fn identities_app() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/submission-identities.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Send one request with optional `createdIds` and return the response envelope.
async fn request(app: &saehrimnir::web::Router, calls: Value, created_ids: Option<Value>) -> Value {
    let mut envelope = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": calls,
    });
    if let Some(ids) = created_ids {
        envelope["createdIds"] = ids;
    }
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
    body_json(resp).await
}

#[tokio::test]
async fn empty_created_ids_echoes_the_created_submission() {
    let response = request(
        &app(),
        json!([
            ["EmailSubmission/set", {
                "accountId": "account-1",
                "create": { "submit0": { "emailId": "draft-001", "identityId": IDENTITY } },
            }, "s"],
        ]),
        Some(json!({})),
    )
    .await;
    let id = response["methodResponses"][0][1]["created"]["submit0"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{response}"));
    assert_eq!(response["createdIds"], json!({ "submit0": id }));
}

/// Upload `headers` plus a body as a raw message, import it into Drafts
/// and submit it under `identity` (with `envelope` when given), all in
/// one request. Returns the `EmailSubmission/set` response.
async fn submit_raw(
    app: &saehrimnir::web::Router,
    headers: &str,
    identity: &str,
    envelope: Option<Value>,
) -> Value {
    let raw = format!("{headers}Subject: Raw\r\n\r\nBody.\r\n");
    let blob = upload(app, "account-1", "message/rfc822", raw.as_bytes()).await;
    let mut sub = json!({
        "identityId": identity,
        "#emailId": { "resultOf": "i", "name": "Email/import", "path": "/created/m/id" },
    });
    if let Some(envelope) = envelope {
        sub["envelope"] = envelope;
    }
    let res = request(
        app,
        json!([
            ["Email/import", {
                "accountId": "account-1",
                "emails": { "m": {
                    "blobId": blob,
                    "mailboxIds": { "mbx-drafts": true },
                    "keywords": { "$draft": true },
                } },
            }, "i"],
            ["EmailSubmission/set", { "accountId": "account-1", "create": { "s": sub } }, "s"],
        ]),
        None,
    )
    .await;
    let res = &res["methodResponses"];
    assert!(res[0][1]["created"]["m"]["id"].is_string(), "{res}");
    res[1][1].clone()
}

/// The stored envelope of the submission a `submit_raw` response created.
async fn stored_envelope(app: &saehrimnir::web::Router, set: &Value) -> Value {
    let id = set["created"]["s"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{set}"));
    submission_get(app, json!([id])).await["list"][0]["envelope"].clone()
}

/// RFC 8621 section 7 envelope derivation: MAIL FROM is the first
/// address of the last Sender field, else of the last From field, used as
/// spelled when the identity permits it and replaced by the identity's
/// email when it does not. A wildcard identity's email is a pattern, not
/// a mailbox, so it falls back to the From the identity was just shown to
/// cover.
#[tokio::test]
async fn derived_mail_from_follows_sender_then_from_with_the_identity_fallback() {
    let app = identities_app();
    for (identity, headers, mail_from) in [
        (
            "identity-alias",
            "From: alias@example.com\r\nSender: \"alias\"@example.com\r\n",
            "\"alias\"@example.com",
        ),
        (
            "identity-alias",
            "From: alias@example.com\r\nSender: delegate@other.example\r\n",
            "alias@example.com",
        ),
        (
            "identity-alias",
            "From: alias@EXAMPLE.com\r\n",
            "alias@EXAMPLE.com",
        ),
        // A present but empty last Sender field yields no candidate.
        (
            "identity-alias",
            "From: alias@EXAMPLE.com\r\nSender: alias@EXAMPLE.com\r\nSender:\r\n",
            "alias@example.com",
        ),
        (
            "identity-wild",
            "From: a@wild.example\r\nFrom: b@wild.example, c@wild.example\r\n",
            "b@wild.example",
        ),
        (
            "identity-wild",
            "From: author@wild.example\r\nSender: delegate@other.example\r\n",
            "author@wild.example",
        ),
        (
            "identity-wild",
            "From: author@wild.example\r\nFrom:\r\nSender: delegate@other.example\r\n",
            "author@wild.example",
        ),
    ] {
        let headers = format!("{headers}To: bob@example.com\r\n");
        let set = submit_raw(&app, &headers, identity, None).await;
        let envelope = stored_envelope(&app, &set).await;
        assert_eq!(
            envelope["mailFrom"],
            json!({ "email": mail_from, "parameters": null }),
            "{identity} {headers:?}"
        );
    }
}

/// Derived RCPT TO deduplicates by mailbox: the domain folds, the local
/// part does not, and a quoted spelling is the mailbox it spells. A
/// group with no members contributes nothing.
#[tokio::test]
async fn derived_recipients_deduplicate_by_mailbox() {
    let app = identities_app();
    let set = submit_raw(
        &app,
        "From: alias@example.com\r\nTo: Sales@x.example, sales@x.example\r\nCc: \"Sales\"@X.example, Nobody:;\r\n",
        "identity-alias",
        None,
    )
    .await;
    assert_eq!(
        stored_envelope(&app, &set).await["rcptTo"],
        json!([
            { "email": "Sales@x.example", "parameters": null },
            { "email": "sales@x.example", "parameters": null },
        ])
    );
}

/// An identity covers the mailbox an address spells, so a quoted local
/// part is its unquoted value, in the raw From and in an explicit MAIL
/// FROM alike. An envelope address may hold `<` or `>` only inside a
/// quoted local part; a bracketed SMTP path is malformed.
#[tokio::test]
async fn quoted_local_parts_are_the_mailbox_they_spell() {
    let app = identities_app();
    let envelope = |mail_from: &str| {
        Some(json!({
            "mailFrom": { "email": mail_from },
            "rcptTo": [{ "email": "bob@example.com" }],
        }))
    };
    for (identity, from, mail_from) in [
        (
            "identity-alias",
            "\"alias\"@example.com",
            "alias@example.com",
        ),
        (
            "identity-alias",
            "alias@example.com",
            "\"alias\"@example.com",
        ),
        (
            "identity-quoted",
            "\"a>b\"@example.com",
            "\"a>b\"@example.com",
        ),
    ] {
        let headers = format!("From: {from}\r\nTo: bob@example.com\r\n");
        let set = submit_raw(&app, &headers, identity, envelope(mail_from)).await;
        assert!(
            set["created"]["s"]["id"].is_string(),
            "{from} / {mail_from}: {set}"
        );
    }
    let headers = "From: alias@example.com\r\nTo: bob@example.com\r\n";
    let set = submit_raw(
        &app,
        headers,
        "identity-alias",
        envelope("\"Alias\"@example.com"),
    )
    .await;
    assert_eq!(set["notCreated"]["s"]["type"], "forbiddenMailFrom", "{set}");
    let set = submit_raw(
        &app,
        headers,
        "identity-alias",
        envelope("<alias@example.com>"),
    )
    .await;
    assert_eq!(
        set["notCreated"]["s"]["properties"],
        json!(["envelope"]),
        "{set}"
    );
}

/// Envelope addresses are judged by the RFC 5321 mailbox grammar, address
/// literals included: `[x]` is an RFC 5322 domain-literal but no RFC 5321
/// address literal, so `"a>b"@[x]` holds a `>` outside any valid mailbox.
/// An explicit envelope naming it is malformed, and a derived one refuses
/// the create with `invalidRecipients` listing exactly the failing
/// addresses, so a stored envelope is always one a client can replay.
#[tokio::test]
async fn envelope_addresses_use_the_rfc_5321_mailbox_grammar() {
    let app = identities_app();
    let headers = "From: alias@example.com\r\nTo: bob@example.com\r\n";
    let explicit = |rcpt: &str| {
        Some(json!({
            "mailFrom": { "email": "alias@example.com" },
            "rcptTo": [{ "email": rcpt }],
        }))
    };
    let set = submit_raw(&app, headers, "identity-alias", explicit("\"a>b\"@[x]")).await;
    assert_eq!(
        set["notCreated"]["s"]["properties"],
        json!(["envelope"]),
        "{set}"
    );
    let set = submit_raw(
        &app,
        headers,
        "identity-alias",
        explicit("\"a>b\"@[192.0.2.1]"),
    )
    .await;
    assert!(set["created"]["s"]["id"].is_string(), "{set}");

    let set = submit_raw(
        &app,
        "From: alias@example.com\r\nTo: bob@example.com, \"a>b\"@[x]\r\nCc: \"c>d\"@[192.0.2.1]\r\n",
        "identity-alias",
        None,
    )
    .await;
    assert_eq!(set["notCreated"]["s"]["type"], "invalidRecipients", "{set}");
    assert_eq!(
        set["notCreated"]["s"]["invalidRecipients"],
        json!(["\"a>b\"@[x]"]),
        "{set}"
    );
}

/// A KNOWN LIMIT of the header parser, not a contract: mail-parser 1.0.6
/// closes an angle-addr at the first `>` even inside its quoted local
/// part, so the From below reads as a broken address and the submission
/// is refused although the identity covers it. The bare form passes
/// (`quoted_local_parts_are_the_mailbox_they_spell`).
#[tokio::test]
async fn mail_parser_1_0_6_breaks_a_quoted_angle_bracket_inside_an_angle_addr() {
    let app = identities_app();
    let set = submit_raw(
        &app,
        "From: Example <\"a>b\"@example.com>\r\nTo: bob@example.com\r\n",
        "identity-quoted",
        None,
    )
    .await;
    assert_eq!(
        set["notCreated"]["s"]["type"], "forbiddenFrom",
        "mail-parser now reads this From whole: turn this test into a success case \
         and drop the limit note in src/jmap_headers.rs and the JMAP reference: {set}"
    );
}

/// `identityId` is an Id property, so a `#creationId` resolves through
/// the request's creation ids (RFC 8620 section 5.3) and the resolved id
/// is what the row stores; it must then still be an identity of the
/// request's account.
#[tokio::test]
async fn identity_id_resolves_creation_ids_then_the_account() {
    let app = identities_app();
    let raw = "From: alias@example.com\r\nTo: bob@example.com\r\nSubject: Raw\r\n\r\nBody.\r\n";
    let blob = upload(&app, "account-1", "message/rfc822", raw.as_bytes()).await;
    let res = request(
        &app,
        json!([
            ["Email/import", {
                "accountId": "account-1",
                "emails": { "m": { "blobId": blob, "mailboxIds": { "mbx-drafts": true } } },
            }, "i"],
            ["EmailSubmission/set", {
                "accountId": "account-1",
                "create": {
                    "mine": { "identityId": "#chosen", "emailId": "#m" },
                    "foreign": { "identityId": "#borrowed", "emailId": "#m" },
                },
            }, "s"],
        ]),
        Some(json!({
            "chosen": "identity-alias",
            "borrowed": "identity-account-2-other_example_org",
        })),
    )
    .await;
    let set = &res["methodResponses"][1][1];
    let err = &set["notCreated"]["foreign"];
    assert_eq!(err["type"], "invalidProperties", "{res}");
    assert_eq!(err["properties"], json!(["identityId"]));
    let id = set["created"]["mine"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{res}"));
    let row = &submission_get(&app, json!([id])).await["list"][0];
    assert_eq!(row["identityId"], "identity-alias");
}

#[tokio::test]
async fn implicit_email_set_obeys_keyword_quirks_and_protects_deletion() {
    for enabled in [false, true] {
        let mut fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
        fix.quirks.jmap.stored_keyword_spelling = enabled;
        fix.quirks.jmap.case_sensitive_keyword_patches = enabled;
        let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
        for patch in [
            json!({"keywords": {"Red":true, "red":true}}),
            json!({"keywords/RED":null}),
            json!({"keywords/$DELETED":true}),
        ] {
            let res = call(
                &app,
                "EmailSubmission/set",
                json!({
                    "accountId": "account-1",
                    "create": {"s": {"emailId":"draft-001", "identityId":IDENTITY}},
                    "onSuccessUpdateEmail": {"#s": patch}
                }),
            )
            .await;
            assert_eq!(res[1][0], "Email/set", "{res}");
            let result = &res[1][1];
            if patch.get("keywords/$DELETED").is_some() {
                assert_eq!(
                    result["notUpdated"]["draft-001"]["properties"],
                    json!(["keywords"])
                );
                assert_eq!(result["oldState"], result["newState"]);
            } else {
                assert_eq!(result["updated"], json!({"draft-001":null}));
            }
            let got = call(
                &app,
                "Email/get",
                json!({"accountId":"account-1","ids":["draft-001"]}),
            )
            .await;
            let expected = if enabled {
                json!({"Red":true,"red":true})
            } else if patch.get("keywords").is_some() {
                json!({"red":true})
            } else {
                json!({})
            };
            assert_eq!(got[0][1]["list"][0]["keywords"], expected);
        }
    }
}
