#![allow(clippy::unwrap_used)]

//! End-to-end tests that drive the router via `Router::oneshot`
//! without binding a TCP port. Faster than spawning the binary and
//! sufficient for verifying the wire format - the subprocess + sentinel
//! + SIGTERM path is exercised by `scripts/smoke.sh`.

use std::sync::Arc;

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, lua, routes};

fn router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn jmap_call(method: &str, args: Value, call_id: &str) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, call_id]],
    });
    let resp = router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn participant_identity_get_returns_the_rsvp_address() {
    let fix = fixture::load(std::path::Path::new("fixtures/calendar-rsvp-small.toml")).unwrap();
    let state = fix.state_for("self").to_owned();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let request = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
        "methodCalls": [["ParticipantIdentity/get", {"accountId": "self"}, "rsvp"]],
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let response = body_json(resp).await;
    assert_eq!(
        response["methodResponses"],
        json!([["ParticipantIdentity/get", {
        "accountId": "self",
        "state": state,
        "list": [{
            "id": "participant-self",
            "name": "self@example.test",
            "calendarAddress": "mailto:self@example.test",
            "isDefault": true,
        }],
        "notFound": [],
    }, "rsvp"]])
    );
}

fn send_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

/// `is_personal = false` used to be a hard load-time rejection, so a
/// foreign / shared mailbox could not be staged at all. It now
/// round-trips through the normalizer and surfaces on the session's
/// per-account `isPersonal` flag, which is how a JMAP client tells the
/// user's own store apart from one it merely has access to.
#[tokio::test]
async fn session_reports_a_non_personal_account_as_non_personal() {
    let fix = fixture::load(std::path::Path::new("fixtures/shared-rights.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let accounts = v["accounts"].as_object().unwrap();

    assert_eq!(
        accounts["account-team"]["isPersonal"], false,
        "shared mailbox should advertise as non-personal: {accounts:?}"
    );
    assert_eq!(
        accounts["account-team"]["name"], "team@example.com",
        "{accounts:?}"
    );
    // The user's own accounts are unaffected.
    assert_eq!(accounts["account-alice"]["isPersonal"], true);
    assert_eq!(accounts["account-bob"]["isPersonal"], true);
    // Non-personal does not imply read-only - a shared mailbox can be
    // writable, and the fixture has no per-account write gate.
    assert_eq!(accounts["account-team"]["isReadOnly"], false);
    // The account still carries the mail capability, so a client can
    // actually open it.
    assert!(
        accounts["account-team"]["accountCapabilities"]["urn:ietf:params:jmap:mail"].is_object(),
        "{accounts:?}"
    );
}

#[tokio::test]
async fn session_advertises_submission_capability_and_max_delayed_send() {
    let resp = send_router()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    let caps = v["capabilities"].as_object().unwrap();
    let submission = caps
        .get("urn:ietf:params:jmap:submission")
        .expect("submission capability advertised");
    assert!(submission["maxDelayedSend"].as_u64().unwrap() > 0);
    // Clients read the delay window from the primary Submission account.
    let account = v["primaryAccounts"]["urn:ietf:params:jmap:submission"]
        .as_str()
        .unwrap();
    assert_eq!(account, "account-1");
    let account_submission =
        &v["accounts"][account]["accountCapabilities"]["urn:ietf:params:jmap:submission"];
    assert_eq!(
        account_submission["maxDelayedSend"],
        submission["maxDelayedSend"]
    );
}

#[tokio::test]
async fn jmap_raw_send_uploads_imports_and_submits_into_sent() {
    let app = send_router();

    // 1. Upload the assembled RFC 822 octets (Blob/upload).
    let raw = b"From: test@example.com\r\nTo: bob@example.com\r\nSubject: Raw send\r\nDisposition-Notification-To: test@example.com\r\n\r\nRaw body.\r\n";
    let upload = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/upload/account-1")
                .header(header::CONTENT_TYPE, "message/rfc822")
                .body(Body::from(raw.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload.status(), StatusCode::CREATED);
    let upload = body_json(upload).await;
    let blob_id = upload["blobId"].as_str().unwrap().to_string();
    assert_eq!(upload["accountId"], "account-1");

    // 2. Email/import into Drafts, then EmailSubmission/set with an
    //    `#emailId` back-reference and an onSuccessUpdateEmail moving
    //    the message into Sent. One envelope, two method calls.
    let envelope = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": [
            ["Email/import", {
                "accountId": "account-1",
                "emails": {
                    "i0": {
                        "blobId": blob_id,
                        "mailboxIds": { "mbx-drafts": true },
                        "keywords": { "$draft": true }
                    }
                }
            }, "c0"],
            ["EmailSubmission/set", {
                "accountId": "account-1",
                "create": {
                    "submit0": {
                        "identityId": "identity-account-1-test_example_com",
                        "#emailId": { "resultOf": "c0", "name": "Email/import", "path": "/created/i0/id" },
                        "undoStatus": "final"
                    }
                },
                "onSuccessUpdateEmail": {
                    "#submit0": { "mailboxIds": { "mbx-sent": true } }
                }
            }, "c1"]
        ]
    });
    let v = post_jmap(app.clone(), envelope).await;
    let mr = v["methodResponses"].as_array().unwrap();
    assert_eq!(mr[0][0], "Email/import");
    let imported_id = mr[0][1]["created"]["i0"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // The imported message is the uploaded bytes verbatim.
    assert_eq!(mr[0][1]["created"]["i0"]["size"], raw.len());
    assert_eq!(mr[1][0], "EmailSubmission/set");
    // Ids are minted per account, never derived from the email (one
    // email can be submitted twice: a reschedule does exactly that).
    assert_eq!(mr[1][1]["created"]["submit0"]["id"], "submission-1");
    // RFC 8621 §7.5: onSuccessUpdateEmail is an implicit Email/set whose
    // response follows the submission's under the same callId.
    assert_eq!(mr.len(), 3, "{mr:?}");
    assert_eq!(mr[2][0], "Email/set");
    assert_eq!(mr[2][2], "c1");
    assert_eq!(mr[2][1]["updated"], json!({ imported_id.clone(): null }));
    assert!(mr[2][1]["notUpdated"].is_null());

    // 3. A follow-up Email/get reflects the sent message in Sent with
    //    the parsed subject, no longer in Drafts.
    let got = post_jmap(
        app.clone(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/get", {
                "accountId": "account-1",
                "ids": [imported_id],
                "properties": [
                    "header:Disposition-Notification-To:asAddresses",
                    "header:Disposition-Notification-To",
                ],
            }, "g0"]],
        }),
    )
    .await;
    let email = &got["methodResponses"][0][1]["list"][0];
    assert_eq!(email["subject"], "Raw send");
    assert_eq!(email["mailboxIds"]["mbx-sent"], true);
    assert!(email["mailboxIds"].get("mbx-drafts").is_none());
    assert_eq!(email["size"], raw.len());
    // A raw message's header properties read its own header block, the
    // same bytes IMAP BODY[HEADER] serves.
    assert_eq!(
        email["header:Disposition-Notification-To:asAddresses"],
        json!([{ "name": null, "email": "test@example.com" }])
    );
    assert_eq!(
        email["header:Disposition-Notification-To"],
        " test@example.com"
    );
}

/// RFC 8621 §7: `identityId` is required. An omitted one, and one the
/// account does not hold, is `invalidProperties` naming it, refused
/// before any onSuccess action runs and minting nothing; the account's
/// own identity is accepted.
#[tokio::test]
async fn email_submission_resolves_identity_id_against_the_account() {
    let app = send_router();
    let submit = |identity: Option<Value>| {
        let mut sub = json!({ "emailId": "draft-001" });
        if let Some(identity) = identity {
            sub["identityId"] = identity;
        }
        json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:ietf:params:jmap:submission"
            ],
            "methodCalls": [
                ["EmailSubmission/set", {
                    "accountId": "account-1",
                    "create": { "submit0": sub },
                    "onSuccessDestroyEmail": ["#submit0"]
                }, "c0"]
            ]
        })
    };
    for bad in [
        None,
        Some(json!("identity-nobody")),
        Some(json!(7)),
        Some(Value::Null),
        Some(json!("#never-created")),
    ] {
        let v = post_jmap(app.clone(), submit(bad.clone())).await;
        let mr = v["methodResponses"].as_array().unwrap();
        let err = &mr[0][1]["notCreated"]["submit0"];
        assert_eq!(err["type"], "invalidProperties", "{bad:?}: {mr:?}");
        assert_eq!(err["properties"], json!(["identityId"]));
        assert!(
            mr[1][1]["destroyed"].is_null(),
            "{bad:?}: a refused submission must not run its onSuccess action: {mr:?}"
        );
    }
    let v = post_jmap(
        app.clone(),
        submit(Some(json!("identity-account-1-test_example_com"))),
    )
    .await;
    let mr = v["methodResponses"].as_array().unwrap();
    // The refused creates minted nothing.
    assert_eq!(
        mr[0][1]["created"]["submit0"]["id"], "submission-1",
        "{mr:?}"
    );
    assert_eq!(mr[1][1]["destroyed"], json!(["draft-001"]));
}

/// A rejected `onSuccessUpdateEmail` patch used to be swallowed: the
/// submission reported success, the email stayed put, and nothing on the
/// wire said why. RFC 8621 §7.5 makes the patch an implicit `Email/set`,
/// so the rejection belongs in THAT response's `notUpdated` while the
/// submission itself still lands in `created`.
#[tokio::test]
async fn email_submission_rejected_on_success_update_surfaces_in_implicit_email_set() {
    let app = send_router();
    let v = post_jmap(
        app.clone(),
        json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:ietf:params:jmap:submission"
            ],
            "methodCalls": [
                ["EmailSubmission/set", {
                    "accountId": "account-1",
                    "create": { "submit0": {
                        "emailId": "draft-001",
                        "identityId": "identity-account-1-test_example_com"
                    } },
                    // Drops the only membership and adds none: an email
                    // in no mailbox, which RFC 8621 §4.1.1 forbids.
                    "onSuccessUpdateEmail": {
                        "#submit0": { "mailboxIds/mbx-drafts": null }
                    }
                }, "c0"],
                ["EmailSubmission/set", {
                    "accountId": "account-1",
                    "create": { "submit1": {
                        "emailId": "draft-001",
                        "identityId": "identity-account-1-test_example_com"
                    } },
                    "onSuccessUpdateEmail": { "#submit1": 7 },
                    "onSuccessDestroyEmail": null
                }, "c1"]
            ]
        }),
    )
    .await;
    let mr = v["methodResponses"].as_array().unwrap();
    assert_eq!(mr.len(), 4, "{mr:?}");

    assert_eq!(mr[0][0], "EmailSubmission/set");
    assert_eq!(
        mr[0][1]["created"]["submit0"]["id"], "submission-1",
        "the submission itself succeeded"
    );
    assert!(mr[0][1]["notCreated"].is_null());

    assert_eq!(mr[1][0], "Email/set");
    assert_eq!(mr[1][2], "c0", "implicit response shares the callId");
    assert!(mr[1][1]["updated"].is_null(), "{:?}", mr[1][1]);
    let err = &mr[1][1]["notUpdated"]["draft-001"];
    assert_eq!(err["type"], "invalidProperties");
    assert_eq!(err["properties"], json!(["mailboxIds"]));

    assert_eq!(mr[2][0], "EmailSubmission/set");
    assert_eq!(mr[2][1]["created"]["submit1"]["id"], "submission-2");
    assert_eq!(mr[3][0], "Email/set");
    assert_eq!(mr[3][2], "c1");
    assert_eq!(mr[3][1]["notUpdated"]["draft-001"]["type"], "invalidPatch");

    // The refused patch applied nothing.
    let got = post_jmap(
        app,
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/get", { "accountId": "account-1", "ids": ["draft-001"] }, "g0"]],
        }),
    )
    .await;
    assert_eq!(
        got["methodResponses"][0][1]["list"][0]["mailboxIds"],
        json!({ "mbx-drafts": true })
    );
}

#[tokio::test]
async fn email_submission_rejects_malformed_on_success_arguments_before_writes() {
    let app = send_router();
    let get_args = json!({ "accountId": "account-1", "ids": ["draft-001"] });
    let before = jmap_call_on(&app, "Email/get", get_args.clone(), "get").await;
    for (update, destroy, argument) in [
        (
            json!({ "#submit0": { "mailboxIds": { "mbx-sent": true } } }),
            json!("#submit0"),
            "onSuccessDestroyEmail",
        ),
        (Value::Null, json!(["#submit0", 7]), "onSuccessDestroyEmail"),
        (json!([]), json!(["#submit0"]), "onSuccessUpdateEmail"),
    ] {
        let v = post_jmap(
            app.clone(),
            json!({
                "using": [
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:mail",
                    "urn:ietf:params:jmap:submission"
                ],
                "methodCalls": [
                    ["EmailSubmission/set", {
                        "accountId": "account-1",
                        "create": { "submit0": {
                            "emailId": "draft-001",
                            "identityId": "identity-account-1-test_example_com"
                        } },
                        "onSuccessUpdateEmail": update,
                        "onSuccessDestroyEmail": destroy
                    }, "submit"]
                ]
            }),
        )
        .await;
        let replies = v["methodResponses"].as_array().unwrap();
        assert_eq!(replies.len(), 1, "{replies:?}");
        let reply = &replies[0];
        assert_eq!(reply[0], "error", "{reply}");
        assert_eq!(reply[1]["type"], "invalidArguments", "{reply}");
        assert!(reply[1]["description"].as_str().unwrap().contains(argument));
        assert_eq!(reply[2], "submit");
        assert_eq!(
            jmap_call_on(&app, "Email/get", get_args.clone(), "get").await,
            before
        );
    }
}

/// No `onSuccess*` argument means no implicit call, so no extra
/// `Email/set` response appears.
#[tokio::test]
async fn email_submission_without_on_success_emits_no_implicit_email_set() {
    let v = post_jmap(
        send_router(),
        json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:ietf:params:jmap:submission"
            ],
            "methodCalls": [
                ["EmailSubmission/set", {
                    "accountId": "account-1",
                    "create": { "submit0": {
                        "emailId": "draft-001",
                        "identityId": "identity-account-1-test_example_com"
                    } }
                }, "c0"]
            ]
        }),
    )
    .await;
    let mr = v["methodResponses"].as_array().unwrap();
    assert_eq!(mr.len(), 1, "{mr:?}");
    assert_eq!(mr[0][0], "EmailSubmission/set");
    assert_eq!(
        mr[0][1]["created"]["submit0"]["id"], "submission-1",
        "{mr:?}"
    );
}

/// `onSuccessDestroyEmail` reports through the implicit `Email/set`'s
/// `destroyed`.
#[tokio::test]
async fn email_submission_on_success_destroy_reports_in_implicit_email_set() {
    let v = post_jmap(
        send_router(),
        json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:ietf:params:jmap:submission"
            ],
            "methodCalls": [
                ["EmailSubmission/set", {
                    "accountId": "account-1",
                    "create": { "submit0": {
                        "emailId": "draft-001",
                        "identityId": "identity-account-1-test_example_com"
                    } },
                    "onSuccessDestroyEmail": ["#submit0"]
                }, "c0"]
            ]
        }),
    )
    .await;
    let mr = v["methodResponses"].as_array().unwrap();
    assert_eq!(mr.len(), 2, "{mr:?}");
    assert_eq!(mr[1][0], "Email/set");
    assert_eq!(mr[1][1]["destroyed"], json!(["draft-001"]));
}

/// A missing `emailId` is `invalidProperties` naming `emailId`.
#[tokio::test]
async fn email_submission_missing_email_id_names_the_property() {
    let v = post_jmap(
        send_router(),
        json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:ietf:params:jmap:submission"
            ],
            "methodCalls": [
                ["EmailSubmission/set", {
                    "accountId": "account-1",
                    "create": { "submit0": {} }
                }, "c0"]
            ]
        }),
    )
    .await;
    let err = &v["methodResponses"][0][1]["notCreated"]["submit0"];
    assert_eq!(err["type"], "invalidProperties");
    assert_eq!(err["properties"], json!(["emailId"]));
}

#[tokio::test]
async fn session_resource_advertises_core_mail_and_principals() {
    let resp = router()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let caps = v.get("capabilities").unwrap().as_object().unwrap();
    assert!(caps.contains_key("urn:ietf:params:jmap:core"));
    assert!(caps.contains_key("urn:ietf:params:jmap:mail"));
    // RFC 9670 principals. A client gates shared-mailbox owner-email
    // resolution on this key being present, so it is advertised
    // unconditionally and the narrow `Principal/get` surface backs it.
    let principals = caps
        .get("urn:ietf:params:jmap:principals")
        .expect("principals capability advertised");
    assert_eq!(principals["accountIdForPrincipal"], "account-1");
    assert_eq!(principals["currentUserPrincipalId"], "principal-account-1");
    // jmap-small carries no contact folders, so contacts must NOT be
    // advertised - otherwise a client enters the contacts sync flow.
    assert!(!caps.contains_key("urn:ietf:params:jmap:contacts"));

    let accounts = v.get("accounts").unwrap().as_object().unwrap();
    assert_eq!(accounts.len(), 1);
    let acct = accounts.get("account-1").unwrap();
    assert_eq!(acct.get("isPersonal").unwrap(), true);
}

// ── JMAP principals (RFC 9670) ──────────────────────────────────────

fn shared_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/shared-rights.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn post_jmap_to(app: saehrimnir::web::Router, envelope: Value) -> Value {
    let resp = app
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

/// Level TWO of the consumer's owner-email gate: the foreign account
/// itself must carry `principals:owner` with a `principalId`. Without
/// it the resolution degrades to a name heuristic (or nothing), so the
/// principal id has to be on the SHARED account, not just the caller's.
#[tokio::test]
async fn session_advertises_an_owner_principal_on_every_account() {
    let resp = shared_router()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    let accounts = v["accounts"].as_object().unwrap();
    let owner =
        &accounts["account-team"]["accountCapabilities"]["urn:ietf:params:jmap:principals:owner"];
    assert_eq!(
        owner["principalId"], "principal-account-team",
        "{accounts:?}"
    );
    // The principals account the follow-up `Principal/get` is issued
    // against is the CALLER's, not the shared account's.
    assert_eq!(owner["accountIdForPrincipal"], "account-alice");
    // The personal account advertises its own owner too.
    assert_eq!(
        accounts["account-alice"]["accountCapabilities"]["urn:ietf:params:jmap:principals:owner"]["principalId"],
        "principal-account-alice"
    );
    // The `Principal/get` target account must itself advertise the
    // account-level principals capability, or a client refuses the call
    // before sending it. Only the principals account carries it.
    assert_eq!(
        accounts["account-alice"]["accountCapabilities"]["urn:ietf:params:jmap:principals"]["currentUserPrincipalId"],
        "principal-account-alice"
    );
    assert!(
        accounts["account-team"]["accountCapabilities"]
            .get("urn:ietf:params:jmap:principals")
            .is_none(),
        "{accounts:?}"
    );
}

/// The whole point of the surface: a shared account's owner email,
/// read out of `Principal/get` issued against the CALLER's account.
/// Scoping the principal lookup to the requesting `accountId` would
/// put the shared owner in `notFound`, and the consumer fails soft -
/// it would silently resolve no owner rather than erroring.
#[tokio::test]
async fn principal_get_resolves_a_foreign_accounts_owner_email() {
    let v = post_jmap_to(
        shared_router(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:principals"],
            "methodCalls": [["Principal/get", {
                "accountId": "account-alice",
                "ids": ["principal-account-team"],
                "properties": ["email", "name"],
            }, "p0"]],
        }),
    )
    .await;
    let mr = &v["methodResponses"][0];
    assert_eq!(mr[0], "Principal/get", "{v:?}");
    let result = &mr[1];
    assert_eq!(result["accountId"], "account-alice");
    assert!(result["state"].is_string(), "{result:?}");
    assert_eq!(result["notFound"], json!([]));
    let principal = &result["list"][0];
    assert_eq!(principal["id"], "principal-account-team");
    assert_eq!(principal["email"], "team@example.com");
    assert_eq!(principal["name"], "team@example.com");
    assert_eq!(principal["type"], "individual");
}

#[tokio::test]
async fn principal_get_reports_an_unknown_principal_as_not_found() {
    let v = post_jmap_to(
        shared_router(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:principals"],
            "methodCalls": [["Principal/get", {
                "accountId": "account-alice",
                "ids": ["principal-nope", "not-even-a-principal-id"],
            }, "p0"]],
        }),
    )
    .await;
    let result = &v["methodResponses"][0][1];
    assert_eq!(result["list"], json!([]));
    assert_eq!(
        result["notFound"],
        json!(["principal-nope", "not-even-a-principal-id"])
    );
}

#[tokio::test]
async fn principal_get_with_null_ids_lists_every_account_principal() {
    let v = post_jmap_to(
        shared_router(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:principals"],
            "methodCalls": [["Principal/get", { "accountId": "account-alice" }, "p0"]],
        }),
    )
    .await;
    let list = v["methodResponses"][0][1]["list"].as_array().unwrap();
    let ids: Vec<&str> = list.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "principal-account-alice",
            "principal-account-bob",
            "principal-account-team"
        ]
    );
}

#[tokio::test]
async fn principal_get_rejects_an_unknown_account() {
    let v = post_jmap_to(
        shared_router(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:principals"],
            "methodCalls": [["Principal/get", { "accountId": "account-nope" }, "p0"]],
        }),
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "error");
    assert_eq!(v["methodResponses"][0][1]["type"], "accountNotFound");
}

/// The principals capability unlocks exactly one method. The rest of
/// RFC 9670 (and the `ShareNotification` family) stays out of scope, so
/// a client probing it gets an honest `unknownMethod` rather than an
/// empty-but-successful answer it would treat as authoritative.
#[tokio::test]
async fn principal_set_and_share_notification_stay_unknown_methods() {
    for method in ["Principal/set", "Principal/query", "ShareNotification/get"] {
        let v = post_jmap_to(
            shared_router(),
            json!({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:principals"],
                "methodCalls": [[method, { "accountId": "account-alice" }, "p0"]],
            }),
        )
        .await;
        assert_eq!(v["methodResponses"][0][0], "error", "{method}: {v:?}");
        assert_eq!(v["methodResponses"][0][1]["type"], "unknownMethod");
    }
}

#[tokio::test]
async fn well_known_jmap_matches_session() {
    let r = router();
    let s = r
        .clone()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let w = r
        .oneshot(
            Request::builder()
                .uri("/.well-known/jmap")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let s = body_json(s).await;
    let w = body_json(w).await;
    assert_eq!(s, w);
}

#[tokio::test]
async fn mailbox_changes_with_matching_state_returns_empty_delta() {
    let v = jmap_call(
        "Mailbox/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c0",
    )
    .await;
    let mr = v.get("methodResponses").unwrap().as_array().unwrap();
    assert_eq!(mr[0][0], "Mailbox/changes");
    let body = &mr[0][1];
    assert_eq!(body["accountId"], "account-1");
    assert_eq!(body["oldState"], "fixture-state");
    assert_eq!(body["newState"], "fixture-state");
    assert_eq!(body["hasMoreChanges"], false);
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));
    // RFC 8621 section 2.2: always present; null with nothing to narrow.
    assert_eq!(body.get("updatedProperties"), Some(&Value::Null));
}

#[tokio::test]
async fn mailbox_changes_with_unknown_state_returns_cannot_calculate() {
    let v = jmap_call(
        "Mailbox/changes",
        json!({"accountId": "account-1", "sinceState": "stale"}),
        "c0",
    )
    .await;
    let mr = v.get("methodResponses").unwrap().as_array().unwrap();
    assert_eq!(mr[0][0], "error");
    assert_eq!(mr[0][1]["type"], "cannotCalculateChanges");
}

#[tokio::test]
async fn email_changes_with_matching_state_returns_empty_standard_delta() {
    let v = jmap_call(
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c0",
    )
    .await;
    let mr = v.get("methodResponses").unwrap().as_array().unwrap();
    assert_eq!(mr[0][0], "Email/changes");
    let body = &mr[0][1];
    assert_eq!(body["newState"], "fixture-state");
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));
    // RFC 8621 section 4.3: the standard /changes method, nothing added.
    assert!(body.get("updatedProperties").is_none());
}

#[tokio::test]
async fn email_changes_with_unknown_state_returns_cannot_calculate() {
    let v = jmap_call(
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "old"}),
        "c0",
    )
    .await;
    let mr = v.get("methodResponses").unwrap().as_array().unwrap();
    assert_eq!(mr[0][0], "error");
    assert_eq!(mr[0][1]["type"], "cannotCalculateChanges");
}

#[tokio::test]
async fn changes_methods_validate_account_and_since_state() {
    // Missing sinceState.
    let v = jmap_call("Email/changes", json!({"accountId": "account-1"}), "c0").await;
    assert_eq!(v["methodResponses"][0][0], "error");
    assert_eq!(v["methodResponses"][0][1]["type"], "invalidArguments");

    // Wrong account.
    let v = jmap_call(
        "Email/changes",
        json!({"accountId": "ghost", "sinceState": "fixture-state"}),
        "c0",
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "error");
    assert_eq!(v["methodResponses"][0][1]["type"], "accountNotFound");
}

#[tokio::test]
async fn mailbox_get_returns_fixture_mailboxes_in_order() {
    let v = jmap_call("Mailbox/get", json!({"accountId": "account-1"}), "c0").await;
    let mr = v.get("methodResponses").unwrap().as_array().unwrap();
    assert_eq!(mr[0][0], "Mailbox/get");
    assert_eq!(mr[0][2], "c0");
    let list = mr[0][1].get("list").unwrap().as_array().unwrap();
    let ids: Vec<&str> = list.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["mbx-inbox", "mbx-archive"]);

    let inbox = &list[0];
    assert_eq!(inbox.get("totalEmails").unwrap(), 2);
    // Both fixture emails are unread.
    assert_eq!(inbox.get("unreadEmails").unwrap(), 2);
    let rights = inbox.get("myRights").unwrap().as_object().unwrap();
    for k in ["mayReadItems", "mayAddItems", "mayDelete", "maySubmit"] {
        assert_eq!(rights.get(k).unwrap(), true, "{k}");
    }
}

#[tokio::test]
async fn email_query_initial_sync_shape() {
    // First page: filter by `after` and request `calculateTotal`.
    let v = jmap_call(
        "Email/query",
        json!({
            "accountId": "account-1",
            "filter": {"after": 0},
            "sort": [{"property": "receivedAt"}],
            "position": 0,
            "limit": 50,
            "calculateTotal": true,
        }),
        "q0",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    let ids: Vec<&str> = result["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    // The comparator omits isAscending, which RFC 8620 5.5 defaults to
    // true: email-001 (10:00) precedes email-002 (11:00). This test used
    // to expect newest-first only because the mock ignored `sort`.
    assert_eq!(ids, vec!["email-001", "email-002"]);
    assert_eq!(result["total"].as_u64().unwrap(), 2);
    assert_eq!(result["canCalculateChanges"], false);
    assert_eq!(result["queryState"], "fixture-state");
}

#[tokio::test]
async fn email_query_pagination_terminates_below_limit() {
    let v = jmap_call(
        "Email/query",
        json!({"accountId": "account-1", "limit": 1}),
        "q0",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    let ids = result["ids"].as_array().unwrap();
    assert_eq!(ids.len(), 1);

    // Position past total returns empty without erroring.
    let v2 = jmap_call(
        "Email/query",
        json!({"accountId": "account-1", "position": 99}),
        "q1",
    )
    .await;
    assert!(
        v2["methodResponses"][0][1]["ids"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn email_get_full_email_shape_with_body_values() {
    let v = jmap_call(
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": ["email-001"],
            "fetchTextBodyValues": true,
            "fetchHtmlBodyValues": true,
        }),
        "g0",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    let item = &result["list"][0];
    assert_eq!(item["id"], "email-001");
    assert_eq!(item["blobId"], "blob-email-001");
    // mailboxIds + keywords are bool maps, not arrays.
    assert_eq!(item["mailboxIds"], json!({"mbx-inbox": true}));
    let received = item["receivedAt"]
        .as_str()
        .expect("receivedAt is a UTCDate string");
    assert!(
        received.parse::<jiff::Timestamp>().is_ok(),
        "receivedAt {received:?} is RFC3339",
    );
    let from = item["from"].as_array().unwrap();
    assert_eq!(from[0]["email"], "alice@example.com");

    let part_id = item["textBody"][0]["partId"].as_str().unwrap();
    assert_eq!(item["bodyValues"][part_id]["value"], "First message body.");
    // No custom header property is emitted unrequested.
    assert!(
        item.as_object()
            .unwrap()
            .keys()
            .all(|k| !k.starts_with("header:"))
    );
}

#[tokio::test]
async fn email_get_serves_requested_header_properties_from_the_assembled_message() {
    // A structured (non-raw) email: the header block is rendered from the
    // canonical fields, so the parsed forms agree with the convenience
    // properties and the raw form with what IMAP BODY[HEADER] carries.
    let v = jmap_call(
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": ["email-001"],
            "properties": [
                "id",
                "header:SUBJECT:asText",
                "header:From:asAddresses",
                "header:Message-ID:asMessageIds",
                "header:MIME-Version",
                "header:X-Absent:asText",
                "header:X-Absent:all",
            ],
        }),
        "g0",
    )
    .await;
    let item = &v["methodResponses"][0][1]["list"][0];
    assert_eq!(item["header:SUBJECT:asText"], item["subject"]);
    assert_eq!(
        item["header:From:asAddresses"][0]["email"],
        item["from"][0]["email"]
    );
    assert_eq!(item["header:MIME-Version"], " 1.0");
    assert!(item["header:Message-ID:asMessageIds"].is_array());
    assert!(item["header:X-Absent:asText"].is_null());
    assert_eq!(item["header:X-Absent:all"], json!([]));
}

#[tokio::test]
async fn email_get_refuses_a_header_form_the_rfc_forbids() {
    // RFC 8621 section 4.1.2.2: `asText` is not permitted on an RFC 2369
    // list header; refused before any id is looked at.
    let v = jmap_call(
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": [],
            "properties": ["header:List-Unsubscribe:asText"],
        }),
        "g0",
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "error");
    assert_eq!(v["methodResponses"][0][1]["type"], "invalidArguments");
}

#[tokio::test]
async fn thread_get_null_ids_lists_every_thread() {
    // Omitting ids lists all threads in the requested account. Each
    // fixture email defaults to its own thread, so the list contains
    // two single-message threads sorted by id.
    let v = jmap_call("Thread/get", json!({ "accountId": "account-1" }), "t0").await;
    let result = &v["methodResponses"][0][1];
    assert_eq!(v["methodResponses"][0][0], "Thread/get");
    assert_eq!(result["accountId"], "account-1");
    assert!(result["state"].is_string());
    assert_eq!(result["notFound"], json!([]));
    assert_eq!(
        result["list"],
        json!([
            { "id": "email-001", "emailIds": ["email-001"] },
            { "id": "email-002", "emailIds": ["email-002"] },
        ]),
    );
}

#[tokio::test]
async fn thread_get_explicit_ids_partitions_found_and_not_found() {
    let v = jmap_call(
        "Thread/get",
        json!({ "accountId": "account-1", "ids": ["email-002", "no-such-thread"] }),
        "t1",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    assert_eq!(
        result["list"],
        json!([{ "id": "email-002", "emailIds": ["email-002"] }]),
    );
    assert_eq!(result["notFound"], json!(["no-such-thread"]));
}

#[tokio::test]
async fn thread_changes_projects_email_delta_onto_threads() {
    // A Thread is only its `emailIds`: a member's keyword change leaves
    // it unchanged, and losing its last member destroys it.
    let app = router();

    // Seed state via an empty Email/get.
    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": [] }),
        "t0",
    )
    .await;
    let seed = v["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();

    // No changes since the seed -> empty delta, state echoes back.
    let v = jmap_call_on(
        &app,
        "Thread/changes",
        json!({ "accountId": "account-1", "sinceState": seed }),
        "t1",
    )
    .await;
    let r = &v["methodResponses"][0][1];
    assert_eq!(v["methodResponses"][0][0], "Thread/changes");
    assert_eq!(r["created"], json!([]));
    assert_eq!(r["updated"], json!([]));
    assert_eq!(r["destroyed"], json!([]));
    assert_eq!(r["newState"], json!(seed));

    // Mutate email-001 (its threadId defaults to its own id), which
    // bumps the fixture state.
    jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "keywords/$flagged": true } },
        }),
        "t2",
    )
    .await;

    // The keyword change moved the state but not the thread's members.
    let v = jmap_call_on(
        &app,
        "Thread/changes",
        json!({ "accountId": "account-1", "sinceState": seed }),
        "t3",
    )
    .await;
    let r = &v["methodResponses"][0][1];
    assert_eq!(r["created"], json!([]));
    assert_eq!(r["updated"], json!([]));
    assert_eq!(r["destroyed"], json!([]));
    let new_state = r["newState"].as_str().unwrap().to_string();
    assert_ne!(new_state, seed);

    // Destroying its only email tombstones the thread, even though the
    // email is gone by the time the walk runs.
    jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "destroy": ["email-001"] }),
        "t2b",
    )
    .await;
    let v = jmap_call_on(
        &app,
        "Thread/changes",
        json!({ "accountId": "account-1", "sinceState": seed }),
        "t3b",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["destroyed"],
        json!(["email-001"])
    );
    let new_state = v["methodResponses"][0][1]["newState"]
        .as_str()
        .unwrap()
        .to_string();

    // From the post-mutation state, the delta is empty again.
    let v = jmap_call_on(
        &app,
        "Thread/changes",
        json!({ "accountId": "account-1", "sinceState": new_state }),
        "t4",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["updated"], json!([]));

    // An unknown sinceState cannot be calculated.
    let v = jmap_call_on(
        &app,
        "Thread/changes",
        json!({ "accountId": "account-1", "sinceState": "bogus-state" }),
        "t5",
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "error");
    assert_eq!(v["methodResponses"][0][1]["type"], "cannotCalculateChanges");
}

fn contacts_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn contacts_jmap_call(method: &str, args: Value, call_id: &str) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:contacts"],
        "methodCalls": [[method, args, call_id]],
    });
    let resp = contacts_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn contact_card_get_null_ids_projects_jscontact_cards() {
    // RFC 9610 / RFC 9553: every fixture contact projects to a
    // JSContact Card. A contacts sync reads back id,
    // addressBookIds (first key), name.full, and emails[*].address.
    let v = contacts_jmap_call("ContactCard/get", json!({ "accountId": "account-1" }), "c0").await;
    assert_eq!(v["methodResponses"][0][0], "ContactCard/get");
    let result = &v["methodResponses"][0][1];
    assert_eq!(result["accountId"], "account-1");
    assert!(result["state"].is_string());
    assert_eq!(result["notFound"], json!([]));

    // All four declared contacts, in declaration order.
    let list = result["list"].as_array().unwrap();
    assert_eq!(list.len(), 4);

    // contact-001: multi-address contact in the default folder.
    let alice = &list[0];
    assert_eq!(alice["@type"], "Card");
    assert_eq!(alice["version"], "1.0");
    assert_eq!(alice["id"], "contact-001");
    assert_eq!(alice["uid"], "contact-001");
    assert_eq!(alice["kind"], "individual");
    assert_eq!(alice["addressBookIds"], json!({ "cf-default": true }));
    assert_eq!(
        alice["name"],
        json!({ "@type": "Name", "full": "Alice Anderson" })
    );
    assert_eq!(
        alice["emails"],
        json!({
            "e1": { "@type": "EmailAddress", "address": "alice@example.com" },
            "e2": { "@type": "EmailAddress", "address": "alice.anderson@example.org" },
        }),
    );

    // contact-003: no display name, no emails - name/emails omitted,
    // envelope still well-formed.
    let bare = list.iter().find(|c| c["id"] == "contact-003").unwrap();
    assert!(bare.get("name").is_none());
    assert!(bare.get("emails").is_none());
    assert_eq!(bare["addressBookIds"], json!({ "cf-default": true }));

    // contact-100 lives in the sibling Vendors address book.
    let acme = list.iter().find(|c| c["id"] == "contact-100").unwrap();
    assert_eq!(acme["addressBookIds"], json!({ "cf-vendors": true }));
}

#[tokio::test]
async fn contact_card_get_explicit_ids_partitions_found_and_not_found() {
    let v = contacts_jmap_call(
        "ContactCard/get",
        json!({ "accountId": "account-1", "ids": ["contact-002", "no-such-contact"] }),
        "c1",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    let list = result["list"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "contact-002");
    assert_eq!(list[0]["name"]["full"], "Bob Bell");
    assert_eq!(result["notFound"], json!(["no-such-contact"]));
}

#[tokio::test]
async fn session_advertises_contacts_when_fixture_has_address_books() {
    let resp = contacts_router()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let caps = v["capabilities"].as_object().unwrap();
    assert!(caps.contains_key("urn:ietf:params:jmap:contacts"));
    let acct_caps = v["accounts"]["account-1"]["accountCapabilities"]
        .as_object()
        .unwrap();
    assert_eq!(
        acct_caps["urn:ietf:params:jmap:contacts"],
        json!({"maxAddressBooksPerCard": 1, "mayCreateAddressBook": false}),
    );
    assert_eq!(
        caps["urn:ietf:params:jmap:core"]["collationAlgorithms"],
        json!(["i;ascii-casemap", "i;octet", "i;unicode-casemap"]),
    );
    assert_eq!(
        v["primaryAccounts"]["urn:ietf:params:jmap:contacts"],
        "account-1"
    );
}

#[tokio::test]
async fn address_book_get_projects_contact_folders() {
    let v = contacts_jmap_call("AddressBook/get", json!({ "accountId": "account-1" }), "a0").await;
    assert_eq!(v["methodResponses"][0][0], "AddressBook/get");
    let result = &v["methodResponses"][0][1];
    let list = result["list"].as_array().unwrap();
    assert_eq!(list.len(), 2);

    let default = list.iter().find(|b| b["id"] == "cf-default").unwrap();
    assert_eq!(default["name"], "Contacts");
    assert_eq!(default["isDefault"], true);
    // myRights gates write capability for an address book.
    assert_eq!(default["myRights"]["mayWrite"], true);
    assert_eq!(default["myRights"]["mayDelete"], false);
    assert_eq!(default["myRights"]["mayShare"], false);
    assert_eq!(default.get("shareWith"), Some(&Value::Null));

    let vendors = list.iter().find(|b| b["id"] == "cf-vendors").unwrap();
    assert_eq!(vendors["name"], "Vendors");
    assert_eq!(vendors["isDefault"], false);
}

#[tokio::test]
async fn contact_card_set_refuses_false_in_whole_address_book_map() {
    let membership = json!({"cf-default": true, "cf-vendors": false});
    let response = contacts_jmap_call(
        "ContactCard/set",
        json!({
            "accountId": "account-1",
            "create": {"new": {"addressBookIds": membership}},
            "update": {"contact-001": {"addressBookIds": membership}},
        }),
        "s",
    )
    .await;
    let result = &response["methodResponses"][0][1];
    for error in [
        &result["notCreated"]["new"],
        &result["notUpdated"]["contact-001"],
    ] {
        assert_eq!(error["type"], "invalidProperties", "{result}");
        assert_eq!(error["properties"], json!(["addressBookIds"]));
    }
}

#[tokio::test]
async fn jmap_queries_validate_common_arguments() {
    for method in ["Email/query", "Mailbox/query", "ContactCard/query"] {
        for (field, value) in [
            ("calculateTotal", json!("true")),
            ("calculateTotal", Value::Null),
            ("position", Value::Null),
            ("anchorOffset", Value::Null),
            ("sort", json!("name")),
            ("sort", json!([{"property": "name", "isAscending": null}])),
            (
                "sort",
                json!([{"property": "name", "isAscending": "false"}]),
            ),
            ("sort", json!([{"property": "name", "collation": false}])),
        ] {
            let mut args = json!({"accountId": "account-1"});
            args[field] = value;
            let response = if method == "ContactCard/query" {
                contacts_jmap_call(method, args, "q").await
            } else {
                jmap_call(method, args, "q").await
            };
            assert_eq!(
                response["methodResponses"][0][1]["type"], "invalidArguments",
                "{method} {field}: {response}"
            );
        }
    }

    for (sort, expected) in [
        (json!([{"property": "name/given"}]), "unsupportedSort"),
        (json!([{"property": "name/surname"}]), "unsupportedSort"),
        (json!([{"property": "name/surname2"}]), "unsupportedSort"),
        (json!([{"property": "created"}]), "ContactCard/query"),
        (json!([]), "ContactCard/query"),
        (Value::Null, "ContactCard/query"),
    ] {
        let response = contacts_jmap_call(
            "ContactCard/query",
            json!({"accountId": "account-1", "sort": sort}),
            "q",
        )
        .await;
        let result = &response["methodResponses"][0];
        assert_eq!(
            result[1]["type"].as_str().or_else(|| result[0].as_str()),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn contact_query_date_bounds_require_utc_date_strings() {
    for (field, invalid) in [
        ("createdAfter", Value::Null),
        ("createdBefore", json!(1735689600)),
        ("updatedAfter", json!("2025-01-01T00:00:00+00:00")),
        ("updatedBefore", json!("2025-01-01T00:00:00.10Z")),
    ] {
        let v = contacts_jmap_call(
            "ContactCard/query",
            json!({"accountId": "account-1", "filter": {field: invalid}}),
            "q",
        )
        .await;
        let error = &v["methodResponses"][0][1];
        assert_eq!(error["type"], "invalidArguments", "{v}");
        assert!(
            error["description"].as_str().unwrap().contains(field),
            "{v}"
        );
    }
}

#[tokio::test]
async fn contact_card_query_filters_and_paginates() {
    // inAddressBook filter scopes to one folder; ids sort by id.
    let v = contacts_jmap_call(
        "ContactCard/query",
        json!({
            "accountId": "account-1",
            "filter": { "inAddressBook": "cf-default" },
            "calculateTotal": true,
        }),
        "q0",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    assert_eq!(
        result["ids"],
        json!(["contact-001", "contact-002", "contact-003"])
    );
    assert_eq!(result["total"], 3);

    // text filter matches display name...
    let v = contacts_jmap_call(
        "ContactCard/query",
        json!({ "accountId": "account-1", "filter": { "text": "acme" } }),
        "q1",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["ids"], json!(["contact-100"]));

    // ...and matches an email address.
    let v = contacts_jmap_call(
        "ContactCard/query",
        json!({ "accountId": "account-1", "filter": { "text": "bob@example.com" } }),
        "q2",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["ids"], json!(["contact-002"]));

    // limit paginates the full (unfiltered) account set, id-sorted.
    let v = contacts_jmap_call(
        "ContactCard/query",
        json!({ "accountId": "account-1", "limit": 2, "calculateTotal": true }),
        "q3",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    assert_eq!(result["ids"], json!(["contact-001", "contact-002"]));
    assert_eq!(result["total"], 4);
    assert_eq!(result["position"], 0);
    let v = contacts_jmap_call(
        "ContactCard/query",
        json!({
            "accountId": "account-1", "anchor": "contact-002", "anchorOffset": 1,
            "position": 100, "limit": 2, "calculateTotal": true
        }),
        "q4",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["ids"],
        json!(["contact-003", "contact-100"])
    );
    assert_eq!(v["methodResponses"][0][1]["position"], 2);
    assert_eq!(v["methodResponses"][0][1]["total"], 4);
}

#[tokio::test]
async fn contact_card_set_and_changes_round_trip() {
    let app = contacts_router();

    // Create a card, capturing the pre/post state tokens.
    let v = jmap_call_on(
        &app,
        "ContactCard/set",
        json!({
            "accountId": "account-1",
            "create": {
                "c1": {
                    "@type": "Card",
                    "addressBookIds": { "cf-default": true },
                    "name": { "@type": "Name", "full": "New Person" },
                    "emails": { "e1": { "@type": "EmailAddress", "address": "new@example.com" } },
                },
            },
        }),
        "s0",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    let new_id = result["created"]["c1"]["id"].as_str().unwrap().to_string();
    assert!(new_id.starts_with("mock-contact-"), "got {new_id}");
    let base_state = result["oldState"].as_str().unwrap().to_string();
    let after_create = result["newState"].as_str().unwrap().to_string();
    assert_ne!(base_state, after_create);

    // ContactCard/changes from the baseline surfaces the create.
    let v = jmap_call_on(
        &app,
        "ContactCard/changes",
        json!({ "accountId": "account-1", "sinceState": base_state }),
        "s1",
    )
    .await;
    let changes = &v["methodResponses"][0][1];
    assert_eq!(changes["created"], json!([new_id]));
    assert_eq!(changes["newState"], after_create);

    // The created card reads back through ContactCard/get.
    let v = jmap_call_on(
        &app,
        "ContactCard/get",
        json!({ "accountId": "account-1", "ids": [new_id.clone()] }),
        "s2",
    )
    .await;
    let card = &v["methodResponses"][0][1]["list"][0];
    assert_eq!(card["name"]["full"], "New Person");
    assert_eq!(card["emails"]["e1"]["address"], "new@example.com");
    assert_eq!(card["addressBookIds"], json!({ "cf-default": true }));

    // Update the name.
    let v = jmap_call_on(
        &app,
        "ContactCard/set",
        json!({
            "accountId": "account-1",
            "update": { new_id.clone(): { "name": { "@type": "Name", "full": "Renamed" } } },
        }),
        "s3",
    )
    .await;
    assert!(
        v["methodResponses"][0][1]["updated"]
            .as_object()
            .unwrap()
            .contains_key(&new_id)
    );
    let v = jmap_call_on(
        &app,
        "ContactCard/get",
        json!({ "accountId": "account-1", "ids": [new_id.clone()] }),
        "s4",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["name"]["full"],
        "Renamed"
    );

    // Destroy.
    let v = jmap_call_on(
        &app,
        "ContactCard/set",
        json!({ "accountId": "account-1", "destroy": [new_id.clone()] }),
        "s5",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["destroyed"], json!([new_id]));
    let v = jmap_call_on(
        &app,
        "ContactCard/get",
        json!({ "accountId": "account-1", "ids": [new_id.clone()] }),
        "s6",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["notFound"], json!([new_id]));
}

fn attach_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-attach.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn attach_jmap_call(method: &str, args: Value, call_id: &str) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, call_id]],
    });
    let resp = attach_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn email_get_surfaces_attachments_array() {
    let v = attach_jmap_call(
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": ["email-001"],
        }),
        "g0",
    )
    .await;
    let item = &v["methodResponses"][0][1]["list"][0];
    assert_eq!(item["hasAttachment"], true);
    let atts = item["attachments"].as_array().unwrap();
    assert_eq!(atts.len(), 1);
    let att = &atts[0];
    assert_eq!(att["blobId"], "blob-att-001");
    assert_eq!(att["name"], "sample.txt");
    assert_eq!(att["type"], "text/plain");
    assert_eq!(att["disposition"], "attachment");
    assert_eq!(att["isInline"], false);
    assert_eq!(att["partId"], "email-001:att-1");
    assert!(att["size"].is_i64());
}

#[tokio::test]
async fn jmap_download_returns_blob_bytes() {
    let resp = attach_router()
        .oneshot(
            Request::builder()
                .uri("/jmap/download/account-1/blob-att-001/sample.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain"
    );
    let cd = resp
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(cd.starts_with("attachment; filename*=UTF-8''sample.txt"));
    let bytes = resp.into_body().bytes().await.unwrap();
    assert!(bytes.starts_with(b"attachment payload"));
}

#[tokio::test]
async fn attachment_latency_tag_delays_jmap_download() {
    // Share one router so the latency we set is the same SharedHandles
    // the download endpoint consults. `attach_router()` builds a fresh
    // state per call.
    let app = attach_router();

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "per_protocol": { "attachment": 120 }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let start = std::time::Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/jmap/download/account-1/blob-att-001/sample.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let elapsed = start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(100),
        "expected >=100ms attachment delay, got {elapsed:?}"
    );
}

#[tokio::test]
async fn attachment_latency_per_blob_override_targets_one_attachment() {
    // Base "attachment" stays 0 so the matched blob is the only one
    // that sleeps. Two downloads: the targeted blob is slow, an
    // unrelated 404 is fast. (Single-attachment fixture, so we use a
    // 404 download as the "fast" comparison since both share the
    // download() entry point.)
    let app = attach_router();
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "per_protocol": { "attachment:blob-att-001": 150 }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let start = std::time::Instant::now();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/jmap/download/account-1/blob-att-001/sample.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let slow = start.elapsed();
    assert!(
        slow >= std::time::Duration::from_millis(120),
        "expected >=120ms for targeted blob, got {slow:?}"
    );

    let start = std::time::Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/jmap/download/account-1/blob-other/x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let fast = start.elapsed();
    assert!(
        fast < std::time::Duration::from_millis(50),
        "expected unrelated blob to skip the override, got {fast:?}"
    );
}

#[tokio::test]
async fn jmap_download_serves_whole_message_rfc822() {
    // A raw fetch reads the `Email` object's own blobId
    // (`blob-<id>`) and downloads it to scan the assembled message (e.g.
    // for `Disposition-Notification-To` MDN detection). The mock must
    // serve the assembled RFC822 for that blob, not 404 (it previously
    // matched only attachment blobs).
    let resp = router()
        .oneshot(
            Request::builder()
                .uri("/jmap/download/account-1/blob-email-001/raw.eml")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "message/rfc822"
    );
    let bytes = resp.into_body().bytes().await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("Subject: Hello"), "got: {body}");
    assert!(body.contains("First message body."), "got: {body}");
}

#[tokio::test]
async fn jmap_download_unknown_blob_returns_404_envelope() {
    let resp = attach_router()
        .oneshot(
            Request::builder()
                .uri("/jmap/download/account-1/blob-nonsense/x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let v = body_json(resp).await;
    assert!(v["type"].as_str().unwrap().contains("notFound"));
}

#[tokio::test]
async fn email_get_empty_ids_returns_state_only() {
    // get_email_state path: ids=[] purely to read the state token.
    let v = jmap_call(
        "Email/get",
        json!({"accountId": "account-1", "ids": []}),
        "g1",
    )
    .await;
    let result = &v["methodResponses"][0][1];
    assert_eq!(result["state"], "fixture-state");
    assert!(result["list"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_account_lands_in_response_not_http() {
    let v = jmap_call("Mailbox/get", json!({"accountId": "ghost"}), "c0").await;
    let entry = &v["methodResponses"][0];
    assert_eq!(entry[0], "error");
    assert_eq!(entry[1]["type"], "accountNotFound");
}

#[tokio::test]
async fn unknown_method_lands_in_response_not_http() {
    // `Email/copy` stays out of scope in v0 (Email/import and
    // EmailSubmission/set are now implemented for the send cut).
    let v = jmap_call("Email/copy", json!({}), "c0").await;
    let entry = &v["methodResponses"][0];
    assert_eq!(entry[0], "error");
    assert_eq!(entry[1]["type"], "unknownMethod");
}

#[tokio::test]
async fn malformed_json_yields_400() {
    // Plain HTTP 400 (the router's Json extractor) - the only non-200 path.
    let resp = router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("not-json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn full_initial_sync_dispatch_in_a_single_request() {
    // Exercise the initial sync methods in one request envelope.
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [
            ["Mailbox/get", {"accountId": "account-1"}, "0"],
            ["Email/query", {"accountId": "account-1", "calculateTotal": true}, "1"],
            ["Email/get", {
                "accountId": "account-1",
                "ids": ["email-001", "email-002"],
                "fetchTextBodyValues": true,
            }, "2"],
            ["Email/get", {"accountId": "account-1", "ids": []}, "3"],
        ],
    });
    let resp = router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    let mr = v["methodResponses"].as_array().unwrap();
    assert_eq!(mr.len(), 4);
    assert_eq!(mr[0][0], "Mailbox/get");
    assert_eq!(mr[1][0], "Email/query");
    assert_eq!(mr[2][0], "Email/get");
    assert_eq!(mr[3][0], "Email/get");
    // Each response carries its caller's callId.
    for (i, expected) in ["0", "1", "2", "3"].iter().enumerate() {
        assert_eq!(mr[i][2], *expected);
    }
    // `sessionState` is the session token, not the mail data state.
    assert_ne!(v["sessionState"], "fixture-state");
    assert!(v["sessionState"].as_str().unwrap().starts_with("sess-"));
    assert_eq!(mr[3][1]["state"], "fixture-state");
}

/// RFC 8620 §2 / §3.4 ties `sessionState` to the Session object.
/// Its value equals the session resource's `state` before and after
/// a mail mutation.
#[tokio::test]
async fn session_state_matches_session_resource_and_survives_email_set() {
    let app = router();
    let session = |app: saehrimnir::web::Router| async move {
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/jmap/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        body_json(resp).await["state"].as_str().unwrap().to_string()
    };
    let before = session(app.clone()).await;

    let v = post_jmap_to(
        app.clone(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/set", {
                "accountId": "account-1",
                "update": {"email-001": {"keywords/$flagged": true}},
            }, "0"]],
        }),
    )
    .await;
    let set = &v["methodResponses"][0];
    assert_eq!(set[0], "Email/set", "{v:?}");
    assert!(set[1]["updated"].get("email-001").is_some(), "{v:?}");
    assert_ne!(
        set[1]["oldState"], set[1]["newState"],
        "data state advanced: {v:?}"
    );
    assert_eq!(
        v["sessionState"],
        json!(before),
        "sessionState did not move"
    );
    assert_eq!(
        session(app).await,
        before,
        "session resource state did not move"
    );
}

#[tokio::test]
async fn responses_are_byte_identical_across_runs() {
    // The determinism contract: same fixture in -> same bytes out. Run
    // a non-trivial method twice and compare raw bytes.
    let payload = json!({
        "using": [],
        "methodCalls": [
            ["Email/query", {"accountId": "account-1", "calculateTotal": true}, "0"],
            ["Mailbox/get", {"accountId": "account-1"}, "1"],
        ],
    });
    let bytes1 = router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
        .into_body()
        .bytes()
        .await
        .unwrap();
    let bytes2 = router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
        .into_body()
        .bytes()
        .await
        .unwrap();
    assert_eq!(bytes1, bytes2);
}

// ── Reactive-callback tests ────────────────────────────────────────

fn router_with_lua_scenario(scenario: &str) -> saehrimnir::web::Router {
    let (fixture, dispatcher) = lua::load_source_with_dispatcher(scenario, "@cb-test").unwrap();
    routes::router(
        routes::AppState::for_test(SharedHandles::for_test(fixture))
            .with_dispatcher(Arc::new(dispatcher)),
    )
}

async fn post_jmap(router: saehrimnir::web::Router, body: Value) -> Value {
    let resp = post_jmap_response(router, body).await;
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

async fn post_jmap_response(
    router: saehrimnir::web::Router,
    body: Value,
) -> saehrimnir::web::Response {
    router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn jmap_email_get_callback_overrides_with_method_error() {
    let scenario = r#"
        fixture({ name = "cb" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "x",
        })
        on("jmap", "Email/get", function(req)
            -- Pass the accountId through to verify it landed in req.
            return { status = "serverFail", message = "acct=" .. req.account_id }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let v = post_jmap(
        router,
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/get", {"accountId": "account-1", "ids": ["e1"]}, "c0"]],
        }),
    )
    .await;
    let entry = &v["methodResponses"][0];
    assert_eq!(entry[0], "error");
    assert_eq!(entry[1]["type"], "serverFail");
    assert_eq!(entry[1]["description"], "acct=account-1");
    assert_eq!(entry[2], "c0");
}

#[tokio::test]
async fn jmap_callback_call_index_increments_per_method() {
    // call_index counts per (protocol, command), so two Email/get
    // calls plus an Email/query call should give Email/get a count
    // of 1 then 2, while Email/query stays at 1.
    let scenario = r#"
        fixture({ name = "ix" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("jmap", "Email/get", function(req)
            return { status = "EG", message = tostring(req.call_index) }
        end)
        on("jmap", "Email/query", function(req)
            return { status = "EQ", message = tostring(req.call_index) }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let v = post_jmap(
        router,
        json!({
            "using": [],
            "methodCalls": [
                ["Email/get",   {"accountId": "account-1", "ids": []}, "a"],
                ["Email/query", {"accountId": "account-1"},            "b"],
                ["Email/get",   {"accountId": "account-1", "ids": []}, "c"],
            ],
        }),
    )
    .await;
    let mr = v["methodResponses"].as_array().unwrap();
    assert_eq!(mr[0][1]["type"], "EG");
    assert_eq!(mr[0][1]["description"], "1");
    assert_eq!(mr[1][1]["type"], "EQ");
    assert_eq!(mr[1][1]["description"], "1");
    assert_eq!(mr[2][1]["type"], "EG");
    assert_eq!(mr[2][1]["description"], "2");
}

#[tokio::test]
async fn jmap_callback_nil_return_passes_through() {
    let scenario = r#"
        fixture({ name = "passthrough" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        email({
            id = "e1",
            mailbox_ids = {"mb"},
            received_at = "2026-01-15T10:00:00Z",
            body_text = "hi",
        })
        on("jmap", "Email/get", function(req)
            return nil
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let v = post_jmap(
        router,
        json!({
            "using": [],
            "methodCalls": [["Email/get", {"accountId": "account-1", "ids": ["e1"]}, "c"]],
        }),
    )
    .await;
    let entry = &v["methodResponses"][0];
    // No override - method runs normally, returns Email/get result.
    assert_eq!(entry[0], "Email/get");
    let item = &entry[1]["list"][0];
    assert_eq!(item["id"], "e1");
}

#[tokio::test]
async fn jmap_email_get_callback_sees_ids_as_lua_array() {
    // `req.ids` arrives as a 1-based Lua array of strings, populated
    // from the request's `ids[]`. Concatenating the entries with
    // table.concat verifies both the shape (table) and the order.
    let scenario = r#"
        fixture({ name = "ids" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("jmap", "Email/get", function(req)
            local joined = table.concat(req.ids, ",")
            return {
                status = "serverFail",
                message = "n=" .. #req.ids .. " ids=" .. joined,
            }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let v = post_jmap(
        router,
        json!({
            "using": [],
            "methodCalls": [[
                "Email/get",
                {"accountId": "account-1", "ids": ["e1", "e2", "e3"]},
                "c0",
            ]],
        }),
    )
    .await;
    let entry = &v["methodResponses"][0];
    assert_eq!(entry[0], "error");
    assert_eq!(entry[1]["type"], "serverFail");
    assert_eq!(entry[1]["description"], "n=3 ids=e1,e2,e3");
}

#[tokio::test]
async fn jmap_callback_ids_absent_when_request_omits_them() {
    // Mailbox/get with a missing `ids` (means "all") should not
    // surface `req.ids` at all - the script can rely on `req.ids
    // == nil` as the signal that the call requests every entry.
    let scenario = r#"
        fixture({ name = "noids" })
        account({ id = "account-1", name = "test@example.com" })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
        on("jmap", "Mailbox/get", function(req)
            local present = req.ids ~= nil
            return {
                status = "serverFail",
                message = "present=" .. tostring(present),
            }
        end)
    "#;
    let router = router_with_lua_scenario(scenario);
    let v = post_jmap(
        router,
        json!({
            "using": [],
            "methodCalls": [["Mailbox/get", {"accountId": "account-1"}, "c0"]],
        }),
    )
    .await;
    let entry = &v["methodResponses"][0];
    assert_eq!(entry[1]["description"], "present=false");
}

// ── /test/smtp/submissions ─────────────────────────────────────────

fn router_with_smtp_log(log: saehrimnir::smtp::SubmissionLog) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    routes::router(
        routes::AppState::for_test(SharedHandles::for_test(fix)).with_submission_log(log),
    )
}

fn sample_submission(from: &str, attachment_size: usize) -> saehrimnir::smtp::Submission {
    let body = format!(
        "From: <{from}>\r\n\
         To: <to@example.com>\r\n\
         Subject: hello\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"BOUND\"\r\n\
         \r\n\
         --BOUND\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         body text\r\n\
         --BOUND\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"big.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {payload}\r\n\
         --BOUND--\r\n",
        payload = "A".repeat(attachment_size),
    );
    saehrimnir::smtp::Submission {
        from: from.to_string(),
        recipients: vec!["to@example.com".to_string()],
        from_params: Default::default(),
        rcpt_params: vec![Default::default()],
        auth_mechanism: Some("PLAIN".to_string()),
        account_id: "account-1".to_string(),
        data: body.into_bytes(),
        received_at: jiff::Timestamp::now(),
        sent_email_id: None,
        seq: 0,
    }
}

#[tokio::test]
async fn test_smtp_submissions_returns_parsed_view() {
    let log = saehrimnir::smtp::SubmissionLog::default();
    log.push(sample_submission("alice@example.com", 64));
    let v = body_json(
        router_with_smtp_log(log)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/test/smtp/submissions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;

    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    let s = &arr[0];
    assert_eq!(s["from"], "alice@example.com");
    assert_eq!(s["recipients"][0], "to@example.com");
    assert_eq!(s["auth_mechanism"], "PLAIN");
    assert!(s["raw_size"].as_u64().unwrap() > 64);
    let parsed = &s["parsed"];
    assert_eq!(parsed["subject"], "hello");
    // mail-parser projects a text/plain body into both text and html
    // counts; assert both fields exist as numbers but don't pin the
    // exact values - the harness scripts care about attachments.
    assert!(parsed["text_body_count"].is_number());
    assert!(parsed["html_body_count"].is_number());
    // The projection now exposes the top-level headers and each
    // attachment's content-id (null when absent).
    let headers = parsed["headers"].as_array().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h["name"] == "Subject" && h["value"] == "hello"),
        "headers: {headers:?}"
    );
    let attachments = parsed["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["filename"], "big.pdf");
    assert_eq!(attachments[0]["content_type"], "application/pdf");
    assert!(attachments[0]["size"].as_u64().unwrap() > 0);
    assert!(
        attachments[0]
            .as_object()
            .unwrap()
            .contains_key("content_id")
    );
    assert_eq!(s["seq"], 1);
    let sha = attachments[0]["sha256"].as_str().unwrap();
    assert_eq!(sha.len(), 64, "sha256: {sha}");
}

#[tokio::test]
async fn test_smtp_submissions_delete_clears_log() {
    let log = saehrimnir::smtp::SubmissionLog::default();
    log.push(sample_submission("alice@example.com", 16));
    log.push(sample_submission("bob@example.com", 16));
    assert_eq!(log.snapshot().len(), 2);

    let resp = router_with_smtp_log(log.clone())
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/test/smtp/submissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(log.snapshot().len(), 0);

    let v = body_json(
        router_with_smtp_log(log)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/test/smtp/submissions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(v.as_array().unwrap().len(), 0);
}

// ── /test/requests + /test/fixture/{reset,step} ─────────────────────

fn router_with_logs(
    smtp_log: saehrimnir::smtp::SubmissionLog,
    request_log: saehrimnir::request_log::RequestLog,
) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    routes::router(
        routes::AppState::for_test(SharedHandles::for_test(fix))
            .with_submission_log(smtp_log)
            .with_request_log(request_log),
    )
}

#[tokio::test]
async fn jmap_method_calls_land_in_request_log() {
    let request_log = saehrimnir::request_log::RequestLog::default();
    let app = router_with_logs(
        saehrimnir::smtp::SubmissionLog::default(),
        request_log.clone(),
    );

    let req = Request::builder()
        .method("POST")
        .uri("/jmap/api")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                "methodCalls": [
                    ["Mailbox/get", { "accountId": "account-1" }, "c0"],
                    ["Email/query", { "accountId": "account-1" }, "c1"]
                ]
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // One entry per method call, in submission order.
    let snap = request_log.snapshot();
    assert_eq!(snap.len(), 2, "{snap:?}");
    assert_eq!(snap[0].protocol, "jmap");
    assert_eq!(snap[0].command, "Mailbox/get");
    assert_eq!(snap[0].detail["call_id"], "c0");
    assert_eq!(snap[1].command, "Email/query");
    assert_eq!(snap[1].detail["call_id"], "c1");
}

/// `Email/get` request-log rows surface `accountId`, `ids[]`, and
/// `properties[]` in `detail`. Lets a delta-after-mutation script
/// distinguish a metadata-only get from a body-bearing one without
/// having to inspect the response shape.
#[tokio::test]
async fn jmap_request_log_surfaces_ids_and_properties() {
    let request_log = saehrimnir::request_log::RequestLog::default();
    let app = router_with_logs(
        saehrimnir::smtp::SubmissionLog::default(),
        request_log.clone(),
    );

    let req = Request::builder()
        .method("POST")
        .uri("/jmap/api")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                "methodCalls": [
                    ["Email/get", {
                        "accountId": "account-1",
                        "ids": ["email-1", "email-2"],
                        "properties": ["id", "keywords"]
                    }, "c0"],
                    ["Email/query", { "accountId": "account-1" }, "c1"]
                ]
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let snap = request_log.snapshot();
    assert_eq!(snap[0].command, "Email/get");
    assert_eq!(snap[0].detail["account_id"], "account-1");
    assert_eq!(snap[0].detail["ids"], json!(["email-1", "email-2"]));
    assert_eq!(snap[0].detail["properties"], json!(["id", "keywords"]));

    // Email/query call doesn't carry ids/properties so those fields
    // stay absent (only call_id + account_id surface).
    assert_eq!(snap[1].command, "Email/query");
    assert_eq!(snap[1].detail["account_id"], "account-1");
    assert!(snap[1].detail.get("ids").is_none(), "{:?}", snap[1].detail);
    assert!(
        snap[1].detail.get("properties").is_none(),
        "{:?}",
        snap[1].detail
    );
}

#[tokio::test]
async fn test_requests_get_returns_snapshot_and_delete_clears() {
    let request_log = saehrimnir::request_log::RequestLog::default();
    request_log.record("imap", "CAPABILITY", json!({"tag": "a1"}));
    request_log.record("smtp", "EHLO", json!({"args": "client"}));

    let app = router_with_logs(
        saehrimnir::smtp::SubmissionLog::default(),
        request_log.clone(),
    );

    // GET returns the array.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test/requests")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["protocol"], "imap");
    assert_eq!(arr[0]["command"], "CAPABILITY");
    assert_eq!(arr[1]["protocol"], "smtp");

    // DELETE clears.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/test/requests")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(request_log.is_empty());
}

#[tokio::test]
async fn test_fixture_reset_clears_both_logs() {
    let smtp_log = saehrimnir::smtp::SubmissionLog::default();
    smtp_log.push(sample_submission("alice@example.com", 16));
    let request_log = saehrimnir::request_log::RequestLog::default();
    request_log.record("imap", "CAPABILITY", json!({}));

    let app = router_with_logs(smtp_log.clone(), request_log.clone());
    let resp = app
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
    assert_eq!(smtp_log.snapshot().len(), 0);
    assert!(request_log.is_empty());
}

#[tokio::test]
async fn test_fixture_step_with_no_change_script_reports_end_of_script() {
    let app = router_with_logs(
        saehrimnir::smtp::SubmissionLog::default(),
        saehrimnir::request_log::RequestLog::default(),
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/fixture/step")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Fixture has no change_script; cursor is past the (empty) end,
    // so the response is the boring end-of-script shape.
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["ok"], true);
    assert_eq!(v["applied"], false);
    assert!(v["step"].is_null());
}

// ── /test/latency + /test/snapshot-state + /test/requests?stable ────

#[tokio::test]
async fn test_latency_round_trips_through_post_and_get() {
    let app = router();

    // Default is empty.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test/latency")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert_eq!(v, json!({}));

    // Set both global and per-protocol.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "global_ms": 5,
                        "per_protocol": { "graph": 25, "imap": 10 }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["global"], 5);
    assert_eq!(v["graph"], 25);
    assert_eq!(v["imap"], 10);

    // Setting a key to 0 clears it.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "per_protocol": { "graph": 0 } })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert!(v.get("graph").is_none());
    assert_eq!(v["global"], 5);
    assert_eq!(v["imap"], 10);
}

#[tokio::test]
async fn test_latency_actually_delays_jmap_dispatch() {
    // Share the router so the latency we set above is the same
    // SharedHandles the JMAP call consults. The `router()` helper
    // builds a fresh AppState per call, so use a single instance.
    let app = router();

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "global_ms": 100 })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [["Mailbox/get",
                         { "accountId": "account-1", "ids": Value::Null },
                         "c0"]],
    });
    let start = std::time::Instant::now();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let elapsed = start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(80),
        "expected >=80ms, got {elapsed:?}"
    );
}

#[tokio::test]
async fn test_latency_rejects_malformed() {
    let app = router();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "global_ms": "five" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_latency_rejects_values_above_cap() {
    // Without the cap, `u64::MAX` would deadlock every dispatch path
    // for ~584M years. The clamp is the documented defence; both
    // global and per-protocol values are gated.
    let app = router();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "global_ms": u64::MAX })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert!(
        v["detail"].as_str().unwrap().contains("exceeds cap"),
        "wrong detail: {v:?}"
    );

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "per_protocol": { "graph": 999_999u64 }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_snapshot_state_projects_fixture_image() {
    let app = router();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/test/snapshot-state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["name"], "jmap-small");
    let mailboxes = v["mailboxes"].as_array().unwrap();
    assert!(!mailboxes.is_empty());
    assert!(mailboxes.iter().any(|m| m["role"] == "inbox"));
    let emails = v["emails"].as_array().unwrap();
    assert!(!emails.is_empty());
    // Body bytes deliberately not in snapshot.
    assert!(emails[0].get("body_text").is_none());
    // The pinned instant form: RFC 3339 UTC, `Z` suffix (not chrono's
    // former `+00:00`), no fraction for a whole-second instant.
    assert!(
        emails
            .iter()
            .any(|e| e["received_at"] == "2026-01-15T10:00:00Z"),
        "{emails:?}"
    );
}

#[tokio::test]
async fn test_requests_stable_strips_received_at() {
    let app = router();
    // Drive a JMAP call into the SAME router so the request log we
    // read from below sees the entry. (`jmap_call` builds a fresh
    // router with its own SharedHandles; not what we want here.)
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [["Mailbox/get",
                         { "accountId": "account-1", "ids": Value::Null },
                         "c0"]],
    });
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Without ?stable: received_at present.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/test/requests")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    let arr = v.as_array().unwrap();
    assert!(arr.iter().any(|e| e.get("received_at").is_some()));
    // Wall-clock form: fixed nine fractional digits, `Z`
    // (`YYYY-MM-DDTHH:MM:SS.nnnnnnnnnZ`, 30 bytes).
    for e in arr {
        let s = e["received_at"].as_str().unwrap();
        assert_eq!(s.len(), 30, "{s}");
        assert_eq!(&s[19..20], ".", "{s}");
        assert!(s.ends_with('Z'), "{s}");
    }

    // With ?stable=true: received_at gone.
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/test/requests?stable=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    let arr = v.as_array().unwrap();
    assert!(!arr.is_empty());
    for e in arr {
        assert!(
            e.get("received_at").is_none(),
            "stable mode must strip received_at; got {e:?}"
        );
        assert!(e["protocol"].is_string());
        assert!(e["command"].is_string());
    }
}

// ── /oauth/* + /test/oauth/invalidate ───────────────────────────────

fn router_with_token_store(store: saehrimnir::oauth::TokenStore) -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)).with_token_store(store))
}

#[tokio::test]
async fn oauth_token_authorization_code_grant_mints_active_token() {
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_token_store(store.clone());

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code\
                    &code=fixture-code\
                    &client_id=test\
                    &client_secret=secret\
                    &redirect_uri=http://localhost/cb",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let access = v["access_token"].as_str().unwrap();
    let refresh = v["refresh_token"].as_str().unwrap();
    assert_eq!(v["token_type"], "Bearer");
    assert_eq!(v["expires_in"], 3600);
    assert!(access.starts_with("mock-access-"));
    assert_ne!(access, refresh);

    // Both tokens are registered in the store.
    assert!(store.is_active(access));
    assert!(store.is_active(refresh));
}

#[tokio::test]
async fn oauth_token_refresh_grant_works_via_json_body() {
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_token_store(store.clone());

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "grant_type": "refresh_token",
                        "refresh_token": "rt-abc",
                        "client_id": "test"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert!(
        v["access_token"]
            .as_str()
            .unwrap()
            .starts_with("mock-access-")
    );
}

#[tokio::test]
async fn oauth_refresh_grant_resolves_account_from_refresh_token() {
    // A refresh on a multi-account fixture: ratatoskr's refresh request
    // carries only refresh_token + client_id + grant_type (no
    // account_id), so the secondary account's refresh must mint a
    // secondary-bound access token by looking the refresh token up in
    // the store - not silently fall back to primary (which would let
    // the secondary read the primary's mailbox).
    let store = saehrimnir::oauth::TokenStore::default();
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let app = routes::router(
        routes::AppState::for_test(SharedHandles::for_test(fix)).with_token_store(store.clone()),
    );

    // Mint the initial token pair bound to the secondary account (the
    // authorization_code leg, which still accepts the account_id knob).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code\
                    &code=fixture-code\
                    &client_id=test\
                    &account_id=account-secondary",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let refresh = v["refresh_token"].as_str().unwrap().to_string();

    // Refresh with ONLY the refresh token + client_id.
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=refresh_token&refresh_token={refresh}&client_id=test"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let access = v["access_token"].as_str().unwrap();

    // The minted access token is bound to the secondary, not primary.
    let bound = store
        .snapshot()
        .into_iter()
        .find(|t| t.token == access)
        .expect("minted access token present in store");
    assert_eq!(bound.account_id, "account-secondary");
}

#[tokio::test]
async fn oauth_invalidate_revokes_paired_refresh_so_refresh_grant_returns_invalid_grant() {
    // The unrecoverable-auth-failure gate: after a harness invalidates
    // the access token, a token refresher tries a refresh_token
    // grant. That grant must FAIL (400 invalid_grant) because the
    // paired refresh token was revoked alongside the access token -
    // otherwise the mock silently mints a fresh access token and the
    // provider call recovers, making the auth-failure scenario
    // unreachable.
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_token_store(store.clone());

    // Mint an access + refresh pair.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code&code=abc&client_id=test",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let access = v["access_token"].as_str().unwrap().to_string();
    let refresh = v["refresh_token"].as_str().unwrap().to_string();

    // Harness invalidates the ACCESS token (what the gate sends).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/oauth/invalidate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "token": access }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Refresh with the (now revoked) refresh token -> 400 invalid_grant.
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=refresh_token&refresh_token={refresh}&client_id=test"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert_eq!(v["error"], "invalid_grant");
    // The revoked refresh minted nothing.
    assert!(v.get("access_token").is_none());
}

#[tokio::test]
async fn oauth_refresh_grant_with_unknown_not_revoked_token_still_mints() {
    // Guards the blast radius: only an EXPLICITLY invalidated refresh
    // token is rejected. A refresh token that was never issued (and
    // never revoked) keeps the permissive "unknown token falls back to
    // primary" behaviour, so the token-rotation flows other tests rely
    // on are undisturbed.
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_token_store(store);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=refresh_token&refresh_token=never-issued&client_id=test",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert!(
        v["access_token"]
            .as_str()
            .unwrap()
            .starts_with("mock-access-")
    );
}

#[tokio::test]
async fn oauth_token_rejects_unsupported_grant_type() {
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_token_store(store);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("grant_type=password"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert_eq!(v["error"], "unsupported_grant_type");
}

#[tokio::test]
async fn oauth_userinfo_returns_account_claims_with_active_token() {
    let store = saehrimnir::oauth::TokenStore::default();
    let token = store.mint("authorization_code", "account-1");

    let app = router_with_token_store(store);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/oauth/userinfo")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["sub"], "account-1");
    assert_eq!(v["email"], "test@example.com");
    assert_eq!(v["email_verified"], true);
    assert_eq!(v["name"], "test@example.com");
    assert_eq!(v["iss"], "https://saehrimnir.test/oauth");
}

#[tokio::test]
async fn oauth_userinfo_rejects_unknown_token() {
    let app = router_with_token_store(saehrimnir::oauth::TokenStore::default());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/oauth/userinfo")
                .header(header::AUTHORIZATION, "Bearer nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let v = body_json(resp).await;
    assert_eq!(v["error"], "invalid_token");
}

#[tokio::test]
async fn test_oauth_invalidate_drops_token_from_store() {
    let store = saehrimnir::oauth::TokenStore::default();
    let token = store.mint("authorization_code", "account-1");
    assert!(store.is_active(&token));

    let app = router_with_token_store(store.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/oauth/invalidate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"token": token}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(!store.is_active(&token));
}

#[tokio::test]
async fn test_oauth_invalidate_unknown_token_is_404() {
    let app = router_with_token_store(saehrimnir::oauth::TokenStore::default());
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/oauth/invalidate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"token": "ghost"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn fixture_reset_clears_token_store_too() {
    let store = saehrimnir::oauth::TokenStore::default();
    let _ = store.mint("authorization_code", "account-1");
    assert_eq!(store.active_count(), 1);

    let app = router_with_token_store(store.clone());
    let resp = app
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
    assert_eq!(store.active_count(), 0);
}

// ── Bearer enforcement ──────────────────────────────────────────────

fn router_with_enforce(store: saehrimnir::oauth::TokenStore) -> saehrimnir::web::Router {
    use saehrimnir::fixture::OAuthConfig;
    let mut fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    fix.oauth = OAuthConfig {
        enforce: true,
        issuer: "https://saehrimnir.test/oauth".to_string(),
    };
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)).with_token_store(store))
}

#[tokio::test]
async fn jmap_session_enforces_bearer_when_fixture_oauth_enforce_is_true() {
    let store = saehrimnir::oauth::TokenStore::default();
    let app = router_with_enforce(store.clone());
    // No header.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .header(header::HOST, "127.0.0.1:9999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let v = body_json(resp).await;
    assert_eq!(v["status"], 401);
    assert_eq!(v["type"], "urn:ietf:params:jmap:error:forbidden");

    // With a valid token.
    let token = store.mint("authorization_code", "account-1");
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// End-to-end revoked-token-recovery walk against
/// `fixtures/jmap-oauth.toml` (the named bearer-enforced variant of
/// jmap-small). Proves that the fixture parses with `oauth.enforce
/// = true` and that sync -> revoke -> 401 -> re-mint -> sync works
/// through the same JMAP endpoint.
#[tokio::test]
async fn jmap_oauth_fixture_drives_revoked_token_recovery_flow() {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-oauth.toml")).unwrap();
    assert!(fix.oauth.enforce, "fixture must enable bearer enforcement");

    let store = saehrimnir::oauth::TokenStore::default();
    let app = routes::router(
        routes::AppState::for_test(SharedHandles::for_test(fix)).with_token_store(store.clone()),
    );

    // Step 1: client mints a token via the OAuth provider.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("grant_type=authorization_code&code=abc"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let token = v["access_token"].as_str().unwrap().to_string();

    // Step 2: bearer-gated sync succeeds.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Step 3: harness revokes the token.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/oauth/invalidate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "token": token }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Step 4: same request now 401s with the JMAP forbidden envelope.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let v = body_json(resp).await;
    assert_eq!(v["type"], "urn:ietf:params:jmap:error:forbidden");

    // Step 5: re-mint and sync again.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("grant_type=authorization_code&code=xyz"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let fresh = v["access_token"].as_str().unwrap();
    assert_ne!(fresh, token, "re-mint must produce a distinct token");

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::AUTHORIZATION, format!("Bearer {fresh}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ── Email/set + Mailbox/set round-trip ──────────────────────────────

/// Helper for multi-call round-trip tests: pin a single router so
/// every method-call hits the same fixture handle.
#[tokio::test]
async fn email_set_rejects_malformed_destroy_without_applying_it() {
    let app = router();
    for destroy in [json!([1, "email-001"]), json!("email-001")] {
        let result = jmap_call_on(
            &app,
            "Email/set",
            json!({ "accountId": "account-1", "destroy": destroy }),
            "set",
        )
        .await;
        assert_eq!(result["methodResponses"][0][0], "error");
        assert_eq!(result["methodResponses"][0][1]["type"], "invalidArguments");
    }

    let result = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["email-001"] }),
        "get",
    )
    .await;
    assert_eq!(
        result["methodResponses"][0][1]["list"][0]["id"],
        "email-001"
    );
}

async fn jmap_call_on(
    router: &saehrimnir::web::Router,
    method: &str,
    args: Value,
    call_id: &str,
) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, call_id]],
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

/// `Email/set update` flips a keyword on an existing fixture email,
/// then `Email/changes(sinceState=fixture-state)` lists the same id
/// in `updated`. Proves the per-state change log walks correctly
/// across at least one mutation.
#[tokio::test]
async fn email_set_update_round_trips_through_email_changes() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": {
                "email-001": { "keywords/$seen": true }
            }
        }),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["accountId"], "account-1");
    assert_eq!(body["oldState"], "fixture-state");
    let new_state = body["newState"].as_str().unwrap().to_string();
    assert_ne!(new_state, "fixture-state", "state must bump on mutation");
    assert_eq!(body["updated"], json!({ "email-001": null }));
    assert!(body["notUpdated"].is_null());

    // Email/changes from the original seed surfaces email-001 in
    // `updated` and reports the new state.
    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c1",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["oldState"], "fixture-state");
    assert_eq!(body["newState"], new_state);
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!(["email-001"]));
    assert_eq!(body["destroyed"], json!([]));
}

/// `Email/set destroy` removes an email; `Email/changes` lists it
/// under `destroyed`; `Email/get` reports the id under `notFound`.
#[tokio::test]
async fn email_set_destroy_round_trips() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({"accountId": "account-1", "destroy": ["email-001"]}),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["destroyed"], json!(["email-001"]));
    assert!(body["notDestroyed"].is_null());

    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c1",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["destroyed"],
        json!(["email-001"])
    );

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": ["email-001"]}),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["list"], json!([]));
    assert_eq!(body["notFound"], json!(["email-001"]));
}

/// `Email/set create` assigns a deterministic `mock-email-N` id;
/// the new email surfaces in the next `Email/changes` (`created`)
/// and in `Email/get` (`list`).
#[tokio::test]
async fn email_set_create_round_trips_through_email_get() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "create": {
                "draft": {
                    "mailboxIds": { "mbx-inbox": true },
                    "keywords": { "$draft": true }
                }
            }
        }),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    let server_id = body["created"]["draft"]["id"].as_str().unwrap().to_string();
    assert_eq!(server_id, "mock-email-3");
    assert!(body["notCreated"].is_null());
    let created_entry = body["created"]["draft"].clone();

    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c1",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["created"],
        json!([server_id.clone()])
    );

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": [server_id.clone()]}),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["list"][0]["id"], server_id);
    assert_eq!(body["list"][0]["mailboxIds"], json!({ "mbx-inbox": true }));
    assert_eq!(body["list"][0]["keywords"], json!({ "$draft": true }));
    // The create response's server-set properties are the stored
    // email's: what Email/get reports, not placeholders.
    for k in ["id", "blobId", "threadId", "size"] {
        assert_eq!(created_entry[k], body["list"][0][k], "{k}");
    }
    assert!(created_entry["size"].as_u64().unwrap() > 0);
}

/// Created-then-destroyed in the same change window cancels per
/// RFC 8620 §5.2: the surviving delta lists neither id.
#[tokio::test]
async fn mailbox_set_create_then_destroy_cancels_in_changes() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "create": { "scratch": { "name": "Scratch" } }
        }),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    let server_id = body["created"]["scratch"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(server_id, "mock-mailbox-3");

    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({"accountId": "account-1", "destroy": [server_id.clone()]}),
        "c1",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["destroyed"],
        json!([server_id.clone()])
    );

    let v = jmap_call_on(
        &app,
        "Mailbox/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["destroyed"], json!([]));
}

/// Destroying a non-empty mailbox fails with `mailboxHasEmail`.
#[tokio::test]
async fn mailbox_set_destroy_rejects_non_empty_mailbox() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({"accountId": "account-1", "destroy": ["mbx-inbox"]}),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["destroyed"].is_null());
    assert_eq!(body["notDestroyed"]["mbx-inbox"]["type"], "mailboxHasEmail");
    assert_eq!(body["oldState"], "fixture-state");
    assert_eq!(body["newState"], "fixture-state");
}

// ── Email/set: mailboxIds must never end up empty ───────────────────
//
// RFC 8621 §4.1.1: an Email belongs to one or more Mailboxes at all
// times. There is no All Mail on JMAP, so an update that would empty
// `mailboxIds` has no representable result and the mock refuses it
// per-item with `invalidProperties` instead of manufacturing an
// unmailboxed email that downstream sync would then ingest. This is
// the deliberate opposite of the Gmail listener, where the same shape
// is a legitimate archive (`tests/gmail.rs`).

/// Full-replace `mailboxIds: {}` is refused: the id lands in
/// `notUpdated` with `invalidProperties`, the membership is unchanged,
/// and the account's state does not advance.
#[tokio::test]
async fn email_set_full_replace_to_empty_mailbox_ids_is_rejected() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "mailboxIds": {} } }
        }),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["updated"].is_null(), "nothing may report as updated");
    assert_eq!(body["notUpdated"]["email-001"]["type"], "invalidProperties");
    // RFC 8620 §5.3: the SetError names the offending property.
    assert_eq!(
        body["notUpdated"]["email-001"]["properties"],
        json!(["mailboxIds"])
    );
    assert_eq!(
        body["oldState"], body["newState"],
        "a refused update must not bump state"
    );

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": ["email-001"]}),
        "c1",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["mailboxIds"],
        json!({ "mbx-inbox": true }),
        "membership must survive the refusal intact"
    );
}

/// A full replace whose every value is `false` names no members at all
/// (RFC 8620 `Set`: a member's value MUST be `true`), so it collapses
/// to the same empty set as `{}` and takes the same refusal - rather
/// than the pre-fix behaviour of reading the keys and silently
/// treating `false` as membership.
#[tokio::test]
async fn email_set_all_false_mailbox_ids_replace_is_rejected() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "mailboxIds": { "mbx-archive": false } } }
        }),
        "c0",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["updated"].is_null());
    assert_eq!(body["notUpdated"]["email-001"]["type"], "invalidProperties");

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": ["email-001"]}),
        "c1",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["mailboxIds"],
        json!({ "mbx-inbox": true }),
    );
}

/// The per-key patch form hits the same rule: `mailboxIds/<id>: null`
/// removing the ONLY membership is refused. `false` is the same
/// removal encoding and takes the same answer.
#[tokio::test]
async fn email_set_removing_last_mailbox_membership_by_key_is_rejected() {
    for removal in [json!(null), json!(false)] {
        let app = router();

        let v = jmap_call_on(
            &app,
            "Email/set",
            json!({
                "accountId": "account-1",
                "update": { "email-001": { "mailboxIds/mbx-inbox": removal } }
            }),
            "c0",
        )
        .await;
        let body = &v["methodResponses"][0][1];
        assert!(body["updated"].is_null(), "removal encoding {removal:?}");
        assert_eq!(
            body["notUpdated"]["email-001"]["type"], "invalidProperties",
            "removal encoding {removal:?}"
        );
        assert_eq!(body["oldState"], body["newState"]);
    }
}

/// The rule is "must not END empty", not "must not remove": an email
/// in two mailboxes may drop either one. Also covers the mixed patch
/// (drop one, add another) that a well-behaved move drives, which nets
/// out non-empty whatever order the patch paths are folded in.
#[tokio::test]
async fn email_set_losing_one_of_two_mailbox_memberships_succeeds() {
    let app = router();

    // Stage a two-mailbox email out of the single-mailbox fixture.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "mailboxIds/mbx-archive": true } }
        }),
        "c0",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["updated"],
        json!({ "email-001": null })
    );

    // Drop the inbox membership: archive still holds it, so this is a
    // perfectly representable state and must apply.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "mailboxIds/mbx-inbox": null } }
        }),
        "c1",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["updated"], json!({ "email-001": null }));
    assert!(body["notUpdated"].is_null());
    assert_ne!(body["oldState"], body["newState"]);

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": ["email-001"]}),
        "c2",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["mailboxIds"],
        json!({ "mbx-archive": true }),
    );

    // Swap back to the inbox in one patch: the transient empty set
    // between the remove and the add is not a rejection.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": {
                "email-001": {
                    "mailboxIds/mbx-archive": null,
                    "mailboxIds/mbx-inbox": true
                }
            }
        }),
        "c3",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["updated"],
        json!({ "email-001": null })
    );

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({"accountId": "account-1", "ids": ["email-001"]}),
        "c4",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["mailboxIds"],
        json!({ "mbx-inbox": true }),
    );
}

/// A refused update records NO transition: the account's change log is
/// untouched, so `Email/changes` from the original seed still reports
/// the steady state. A second email updated in the SAME envelope still
/// applies - the rejection is per-item, not per-request - and is the
/// only id the delta carries.
#[tokio::test]
async fn email_set_rejected_mailbox_removal_leaves_change_log_untouched() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c0",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["newState"], "fixture-state");

    // Refusal alone: no state movement at all.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "mailboxIds": {} } }
        }),
        "c1",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["newState"], "fixture-state");

    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["oldState"], "fixture-state");
    assert_eq!(body["newState"], "fixture-state");
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));

    // Mixed envelope: the refused id must not poison its neighbour,
    // and the delta must carry the neighbour alone.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": {
                "email-001": { "mailboxIds": {} },
                "email-002": { "keywords/$flagged": true }
            }
        }),
        "c3",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["updated"], json!({ "email-002": null }));
    assert_eq!(body["notUpdated"]["email-001"]["type"], "invalidProperties");

    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c4",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["updated"], json!(["email-002"]));
}

/// Create takes the same rule (RFC 8621 §4.6 requires the new Email to
/// name at least one Mailbox): an empty or all-`false` `mailboxIds`
/// lands in `notCreated` with `invalidProperties` and mints nothing.
#[tokio::test]
async fn email_set_create_with_empty_mailbox_ids_is_rejected() {
    for mailbox_ids in [json!({}), json!({ "mbx-inbox": false })] {
        let app = router();

        let v = jmap_call_on(
            &app,
            "Email/set",
            json!({
                "accountId": "account-1",
                "create": {
                    "draft": { "mailboxIds": mailbox_ids, "keywords": { "$draft": true } }
                }
            }),
            "c0",
        )
        .await;
        let body = &v["methodResponses"][0][1];
        assert!(body["created"].is_null(), "mailboxIds {mailbox_ids:?}");
        assert_eq!(
            body["notCreated"]["draft"]["type"], "invalidProperties",
            "mailboxIds {mailbox_ids:?}"
        );
        assert_eq!(
            body["notCreated"]["draft"]["properties"],
            json!(["mailboxIds"]),
            "mailboxIds {mailbox_ids:?}"
        );
        assert_eq!(body["oldState"], body["newState"]);

        let v = jmap_call_on(
            &app,
            "Email/changes",
            json!({"accountId": "account-1", "sinceState": "fixture-state"}),
            "c1",
        )
        .await;
        assert_eq!(
            v["methodResponses"][0][1]["created"],
            json!([]),
            "mailboxIds {mailbox_ids:?}"
        );
    }
}

/// `ifInState` mismatch short-circuits the envelope and leaves the
/// fixture untouched.
#[tokio::test]
async fn email_set_if_in_state_mismatch_rejects_envelope() {
    let app = router();

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "ifInState": "wrong-state",
            "update": { "email-001": { "keywords/$seen": true } }
        }),
        "c0",
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "error");
    assert_eq!(v["methodResponses"][0][1]["type"], "stateMismatch");

    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({"accountId": "account-1", "sinceState": "fixture-state"}),
        "c1",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["oldState"], "fixture-state");
    assert_eq!(body["newState"], "fixture-state");
    assert_eq!(body["updated"], json!([]));
}

// The session lists both accounts. Each JMAP call selects one by accountId.
fn multi_account_router() -> saehrimnir::web::Router {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)))
}

#[tokio::test]
async fn multi_account_jmap_session_lists_every_declared_account() {
    let resp = multi_account_router()
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let accounts = v.get("accounts").unwrap().as_object().unwrap();
    // Every declared account is advertised. The
    // primary appears in `primaryAccounts`; per-account capabilities
    // are derived from that account's own resources.
    assert_eq!(accounts.len(), 2);
    assert!(accounts.contains_key("account-primary"));
    assert!(accounts.contains_key("account-secondary"));
    assert_eq!(
        v["primaryAccounts"]["urn:ietf:params:jmap:mail"],
        "account-primary"
    );
    assert_eq!(v["username"], "primary@example.com");
}

async fn multi_account_jmap_call(method: &str, args: Value) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [[method, args, "c0"]],
    });
    let resp = multi_account_router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/jmap/api")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["methodResponses"][0].clone()
}

#[tokio::test]
async fn multi_account_mailbox_get_scopes_by_accountid() {
    // accountId=primary returns primary's mailbox only.
    let resp =
        multi_account_jmap_call("Mailbox/get", json!({ "accountId": "account-primary" })).await;
    assert_eq!(resp[0], "Mailbox/get");
    let body = &resp[1];
    assert_eq!(body["accountId"], "account-primary");
    let list = body["list"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "mbx-primary-inbox");

    // accountId=secondary returns secondary's mailbox only.
    let resp =
        multi_account_jmap_call("Mailbox/get", json!({ "accountId": "account-secondary" })).await;
    let body = &resp[1];
    assert_eq!(body["accountId"], "account-secondary");
    let list = body["list"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "mbx-secondary-inbox");
}

#[tokio::test]
async fn multi_account_email_get_scopes_by_accountid() {
    // accountId=primary returns primary's email only.
    let resp = multi_account_jmap_call(
        "Email/get",
        json!({
            "accountId": "account-primary",
            "ids": ["email-primary-001", "email-secondary-001"],
        }),
    )
    .await;
    let body = &resp[1];
    let list = body["list"].as_array().unwrap();
    let not_found = body["notFound"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "email-primary-001");
    // Secondary's email is invisible under accountId=primary.
    assert_eq!(not_found, &vec![json!("email-secondary-001")]);

    // Symmetric assertion for secondary.
    let resp = multi_account_jmap_call(
        "Email/get",
        json!({
            "accountId": "account-secondary",
            "ids": ["email-primary-001", "email-secondary-001"],
        }),
    )
    .await;
    let body = &resp[1];
    let list = body["list"].as_array().unwrap();
    let not_found = body["notFound"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "email-secondary-001");
    assert_eq!(not_found, &vec![json!("email-primary-001")]);
}

#[tokio::test]
async fn multi_account_unknown_accountid_returns_account_not_found() {
    let resp =
        multi_account_jmap_call("Mailbox/get", json!({ "accountId": "account-bogus" })).await;
    assert_eq!(resp[0], "error");
    assert_eq!(resp[1]["type"], "accountNotFound");
}

#[tokio::test]
async fn multi_account_email_changes_partition_destroyed_by_account() {
    // A destroy on the secondary's email lands in the change log;
    // primary's per-account walker must NOT see the tombstone, and
    // secondary's must. Pre-fix `email_delta_since` was global and
    // primary's /changes would surface every secondary mutation too.
    let app = multi_account_router();

    // Capture the load-time state token (= fixture seed) so we can
    // walk forward from it after the mutation.
    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-primary", "ids": [] }),
        "c0",
    )
    .await;
    let seed = v["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();

    // Destroy secondary's only email.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-secondary",
            "destroy": ["email-secondary-001"],
        }),
        "c1",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["destroyed"], json!(["email-secondary-001"]));

    // Primary's /changes walk from the seed sees nothing.
    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({ "accountId": "account-primary", "sinceState": seed }),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["destroyed"],
        json!([]),
        "primary's /changes leaked secondary's destroy: {body}"
    );
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));

    // Secondary's /changes walk from the seed sees the destroy.
    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({ "accountId": "account-secondary", "sinceState": seed }),
        "c3",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["destroyed"], json!(["email-secondary-001"]));
}

#[tokio::test]
async fn multi_account_email_changes_partition_updates_by_account() {
    // A keyword flip on the secondary's email must not surface in
    // primary's /changes walk. Pre-fix the global walker reported
    // every update regardless of account.
    let app = multi_account_router();

    // Capture the seed.
    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-primary", "ids": [] }),
        "c0",
    )
    .await;
    let seed = v["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();

    // Flip $seen on secondary's email.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-secondary",
            "update": { "email-secondary-001": { "keywords/$seen": true } },
        }),
        "c1",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["updated"],
        json!({ "email-secondary-001": null })
    );

    // Primary's /changes walk: empty.
    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({ "accountId": "account-primary", "sinceState": seed }),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["destroyed"], json!([]));

    // Secondary's /changes walk: the update.
    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({ "accountId": "account-secondary", "sinceState": seed }),
        "c3",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["updated"], json!(["email-secondary-001"]));
}

#[tokio::test]
async fn multi_account_mailbox_changes_partition_by_account() {
    // Create + destroy a mailbox on the secondary; primary's
    // /changes must not surface it.
    let app = multi_account_router();

    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-primary", "ids": [] }),
        "c0",
    )
    .await;
    let seed = v["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();

    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-secondary",
            "create": { "scratch": { "name": "Scratch" } },
        }),
        "c1",
    )
    .await;
    let server_id = v["methodResponses"][0][1]["created"]["scratch"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let v = jmap_call_on(
        &app,
        "Mailbox/changes",
        json!({ "accountId": "account-primary", "sinceState": seed }),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));

    let v = jmap_call_on(
        &app,
        "Mailbox/changes",
        json!({ "accountId": "account-secondary", "sinceState": seed }),
        "c3",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["created"], json!([server_id]));
}

#[tokio::test]
async fn multi_account_secondary_write_does_not_move_primary_state() {
    // Exercise the per-account state isolation (src/fixture.rs module docs):
    //   1. Initial sync of primary -> persist primary's Email state
    //      token S_p (the value Email/get returns).
    //   2. Raw Email/set on the SECONDARY flips $seen. Its own
    //      newState must advance (oldState != newState) ...
    //   3. ... but primary's Email/changes(sinceState = S_p) must
    //      report newState == S_p with empty arrays. The old mock
    //      bumped one global counter on step 2 and reported
    //      primary's whole object set as `updated` in step 3.
    let app = multi_account_router();

    // Step 1: primary's baseline Email state token.
    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-primary", "ids": [] }),
        "c0",
    )
    .await;
    let s_p = v["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();

    // Step 2: secondary write advances the SECONDARY's token only.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-secondary",
            "update": { "email-secondary-001": { "keywords/$seen": true } },
        }),
        "c1",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["updated"], json!({ "email-secondary-001": null }));
    assert_ne!(
        body["oldState"], body["newState"],
        "secondary write must advance the secondary's own state token: {body}"
    );

    // Step 3: primary's delta is a no-op. newState == S_p, no objects.
    let v = jmap_call_on(
        &app,
        "Email/changes",
        json!({ "accountId": "account-primary", "sinceState": s_p }),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["newState"],
        json!(s_p),
        "secondary write moved primary's Email state token: {body}"
    );
    assert_eq!(
        body["created"],
        json!([]),
        "primary leaked a created: {body}"
    );
    assert_eq!(
        body["updated"],
        json!([]),
        "primary leaked an updated: {body}"
    );
    assert_eq!(
        body["destroyed"],
        json!([]),
        "primary leaked a destroyed: {body}"
    );

    // Mailbox mirror: the same isolation for Mailbox/changes.
    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-primary", "ids": [] }),
        "c3",
    )
    .await;
    let mb_s_p = v["methodResponses"][0][1]["state"]
        .as_str()
        .unwrap()
        .to_string();
    jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-secondary",
            "create": { "scratch": { "name": "Scratch" } },
        }),
        "c4",
    )
    .await;
    let v = jmap_call_on(
        &app,
        "Mailbox/changes",
        json!({ "accountId": "account-primary", "sinceState": mb_s_p }),
        "c5",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["newState"],
        json!(mb_s_p),
        "secondary write moved primary's Mailbox state: {body}"
    );
    assert_eq!(body["created"], json!([]));
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["destroyed"], json!([]));
}

#[tokio::test]
async fn multi_account_email_query_scopes_by_accountid() {
    // The query path is Email/query with a filter; assert that
    // primary's filter sees only primary's emails.
    let resp =
        multi_account_jmap_call("Email/query", json!({ "accountId": "account-secondary" })).await;
    let body = &resp[1];
    assert_eq!(body["accountId"], "account-secondary");
    let ids = body["ids"].as_array().unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0], "email-secondary-001");
}

#[tokio::test]
async fn oauth_token_endpoint_accepts_account_id_form_field() {
    // The mock honours an optional `account_id` on the token-form
    // body so harness scripts can mint a token bound to a specific
    // declared account. Real OAuth providers don't expose this knob;
    // the wire shape is invisible to clients that don't set it.
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code&account_id=account-secondary",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let token = v["access_token"].as_str().unwrap();

    // Userinfo with the resulting token surfaces secondary's claims.
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/oauth/userinfo")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["sub"], "account-secondary");
    assert_eq!(v["email"], "secondary@example.com");
}

#[tokio::test]
async fn jmap_session_primary_accounts_follow_bearer_token() {
    // Regression: `primaryAccounts.{mail,calendars}` and `username`
    // used to pin to the fixture primary regardless of bearer, so
    // ratatoskr's second-account JMAP sync routed every method call
    // under the wrong accountId. The session resource now resolves
    // the bearer via `oauth::account_from_bearer` (same helper Gmail
    // / Graph / People / IMAP-SASL use) and pins primaryAccounts to
    // the caller. No-bearer / unknown-token requests still fall back
    // to primary - see the no-bearer test above.
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));

    // Mint a token bound to the secondary account via the same
    // form-field path harness scripts use.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code&account_id=account-secondary",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let secondary_token = body_json(resp).await["access_token"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/jmap/session")
                .header(header::AUTHORIZATION, format!("Bearer {secondary_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(
        v["primaryAccounts"]["urn:ietf:params:jmap:mail"],
        "account-secondary"
    );
    assert_eq!(
        v["primaryAccounts"]["urn:ietf:params:jmap:core"],
        "account-secondary"
    );
    assert_eq!(v["username"], "secondary@example.com");
    // The accounts map still enumerates every declared account
    // (the bearer doesn't filter the map - only the primary
    // pointers).
    let accounts = v["accounts"].as_object().unwrap();
    assert!(accounts.contains_key("account-primary"));
    assert!(accounts.contains_key("account-secondary"));
}

#[tokio::test]
async fn oauth_token_endpoint_rejects_unknown_account_id() {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "grant_type=authorization_code&account_id=account-bogus",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert_eq!(v["error"], "invalid_request");
}

#[tokio::test]
async fn multi_account_oauth_userinfo_returns_primary_claims() {
    let store = saehrimnir::oauth::TokenStore::default();
    let token = store.mint("authorization_code", "account-primary");
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let app = routes::router(
        routes::AppState::for_test(SharedHandles::for_test(fix)).with_token_store(store),
    );

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/oauth/userinfo")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["sub"], "account-primary");
    assert_eq!(v["email"], "primary@example.com");
}

/// JMAP container CRUD over HTTP: a
/// fresh mailbox is created (no parent), `Mailbox/set` updates its
/// `parentId` to point at a second created mailbox, and a follow-up
/// `Mailbox/get` must reflect the reparent. Drives the move patch
/// exactly the way a client does - a lone
/// `parentId` plus a `role: null` clear in the same update body.
#[tokio::test]
async fn mailbox_set_create_move_round_trips_through_mailbox_get() {
    let app = router();

    // Create the parent (no parentId).
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "create": { "p0": { "name": "HarnessParent" } },
        }),
        "c0",
    )
    .await;
    let parent_id = v["methodResponses"][0][1]["created"]["p0"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Create the child (no parentId).
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "create": { "c0": { "name": "HarnessChild" } },
        }),
        "c1",
    )
    .await;
    let child_id = v["methodResponses"][0][1]["created"]["c0"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Before the move the child has no parent.
    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1" }),
        "g0",
    )
    .await;
    let pre_move_state = v["methodResponses"][0][1]["state"]
        .as_str()
        .expect("Mailbox/get carries a state token")
        .to_string();
    let child = v["methodResponses"][0][1]["list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == json!(child_id.as_str()))
        .unwrap();
    assert_eq!(child["parentId"], Value::Null);

    // Move the child under the parent and clear its role.
    let mut move_update = serde_json::Map::new();
    move_update.insert(
        child_id.clone(),
        json!({ "parentId": parent_id.clone(), "role": Value::Null }),
    );
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "update": Value::Object(move_update) }),
        "c2",
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "Mailbox/set");
    assert_eq!(
        v["methodResponses"][0][1]["updated"][&child_id],
        Value::Null
    );
    assert!(
        v["methodResponses"][0][1]["notUpdated"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
    );

    // The follow-up Mailbox/get must reflect the reparent.
    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1" }),
        "g1",
    )
    .await;
    let child = v["methodResponses"][0][1]["list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == json!(child_id.as_str()))
        .unwrap();
    assert_eq!(
        child["parentId"], parent_id,
        "child mailbox did not reparent on the server after Mailbox/set parentId move"
    );

    // The reparent must ALSO surface in the `Mailbox/changes` delta as an
    // `updated` id. This is the path a resync actually consumes: a
    // steady-state delta cycle walks `Mailbox/changes` and only re-fetches the
    // ids it reports, rather than re-running a full `Mailbox/get` inventory. A
    // parentId-only move is a property change, so it is an `updated` (not a
    // `created`/`destroyed`); if the mock failed to record the update in the
    // per-account change log, the delta would omit the new parent.
    let v = jmap_call_on(
        &app,
        "Mailbox/changes",
        json!({ "accountId": "account-1", "sinceState": pre_move_state }),
        "ch0",
    )
    .await;
    assert_eq!(v["methodResponses"][0][0], "Mailbox/changes");
    let updated = v["methodResponses"][0][1]["updated"].as_array().unwrap();
    assert!(
        updated.iter().any(|id| id == &json!(child_id.as_str())),
        "Mailbox/changes did not surface the reparented child as `updated`: {updated:?}"
    );

    // Rename the child (lone `name` change).
    let mut rename_update = serde_json::Map::new();
    rename_update.insert(child_id.clone(), json!({ "name": "HarnessRenamed" }));
    jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "update": Value::Object(rename_update) }),
        "c3",
    )
    .await;
    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1" }),
        "g2",
    )
    .await;
    let list = v["methodResponses"][0][1]["list"].as_array().unwrap();
    let child = list
        .iter()
        .find(|m| m["id"] == json!(child_id.as_str()))
        .unwrap();
    assert_eq!(child["name"], "HarnessRenamed");
    // The rename preserved the parent.
    assert_eq!(child["parentId"], parent_id);
    assert!(list.iter().all(|m| m["name"] != json!("HarnessChild")));

    // Destroy the (empty) child, then the parent.
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "destroy": [child_id.clone()] }),
        "c4",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["destroyed"], json!([child_id]));
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "destroy": [parent_id.clone()] }),
        "c5",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["destroyed"], json!([parent_id]));

    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1" }),
        "g3",
    )
    .await;
    let list = v["methodResponses"][0][1]["list"].as_array().unwrap();
    assert!(list.iter().all(|m| m["name"] != json!("HarnessRenamed")));
    assert!(list.iter().all(|m| m["name"] != json!("HarnessParent")));
}

// ── Fixture identity digest ─────────────────────────────────────────
//
// `GET /test/fixture/identity` publishes `{ name, path, sha256 }` for
// the fixture source this process was launched with. The consumer
// problem it solves: a repository that keeps its own copy of a fixture
// file has nothing enforcing that the two copies stay in step, so the
// gate can drift into proving something else without anyone noticing.
// The digest lets the consumer assert, at setup time, that the mock it
// is driving is the copy it thinks it is driving.
//
// Two properties matter and are pinned below: the digest is over the
// SOURCE BYTES (so `sha256sum <file>` reproduces it without this
// crate), and it is a general affordance keyed on nothing but the
// loaded file.

/// Reference SHA-256 over `bytes`, computed independently of the
/// production path's helper so the test would catch a hex-encoding or
/// wrong-input regression rather than agreeing with itself.
fn reference_sha256(bytes: &[u8]) -> String {
    let d = straumr_tls::hash::sha256(bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

async fn identity_of(fixture_path: &str) -> Value {
    let fix = fixture::load(std::path::Path::new(fixture_path)).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/test/fixture/identity")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn fixture_identity_publishes_source_digest_for_a_lua_fixture() {
    let path = "fixtures/gmail-incremental.lua";
    let v = identity_of(path).await;

    assert_eq!(v["name"], "gmail-incremental");
    // The digest is over the file as it sits on disk. A consumer with
    // its own copy reproduces this with plain `sha256sum` - no shared
    // code, which is what makes the check usable across a repo
    // boundary.
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(v["sha256"], reference_sha256(&bytes));

    // Path is absolute, resolved against the SERVER's cwd. Never
    // against a compile-time manifest dir: saehrimnir is a nested
    // workspace and the binary is routinely spawned from a parent
    // checkout, where a manifest-relative path names the wrong file.
    let reported = v["path"].as_str().unwrap();
    assert!(
        std::path::Path::new(reported).is_absolute(),
        "path must be absolute: {reported}"
    );
    assert!(
        reported.ends_with("fixtures/gmail-incremental.lua"),
        "{reported}"
    );
    assert_eq!(
        std::fs::read(reported).unwrap(),
        bytes,
        "reported path must name the file that was actually hashed"
    );
}

/// General affordance, not a special case for one file: the same
/// route answers for a TOML fixture, and two different fixtures report
/// two different digests. Equal digests here would mean the field was
/// wired to something constant.
#[tokio::test]
async fn fixture_identity_is_general_and_discriminates_between_fixtures() {
    let toml = identity_of("fixtures/jmap-small.toml").await;
    assert_eq!(toml["name"], "jmap-small");
    assert_eq!(
        toml["sha256"],
        reference_sha256(&std::fs::read("fixtures/jmap-small.toml").unwrap())
    );

    let lua_twin = identity_of("fixtures/jmap-small.lua").await;
    // The two spellings normalise to the same fixture CONTENT (pinned
    // in tests/lua_fixture.rs) but are different source files, so the
    // digest must differ. This is exactly the drift a consumer is
    // trying to detect.
    assert_ne!(toml["sha256"], lua_twin["sha256"]);
}

/// A source-string load has no file behind it, so `path` is null while
/// the digest still covers the source. A consumer reading a null path
/// knows it is talking to a hand-built fixture, not a file it can
/// compare against.
#[tokio::test]
async fn fixture_identity_from_a_source_string_has_no_path() {
    let source = r#"
        fixture({ name = "inline", state = "s0" })
        account({ id = "a", name = "a@example.test", primary = true })
        mailbox({ id = "mb", name = "Inbox", role = "inbox" })
    "#;
    let fix = lua::load_source(source, "@inline").unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/test/fixture/identity")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert_eq!(v["name"], "inline");
    assert_eq!(v["path"], Value::Null);
    assert_eq!(v["sha256"], reference_sha256(source.as_bytes()));
}

/// `POST /test/fixture/reset` rewinds the fixture to its post-load
/// baseline. The identity must survive that: a consumer that checks
/// the digest once at setup and resets between cases would otherwise
/// see it vanish mid-run.
#[tokio::test]
async fn fixture_identity_survives_reset() {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));

    let before = body_json(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/test/fixture/identity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;

    let resp = app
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

    let after = body_json(
        app.oneshot(
            Request::builder()
                .uri("/test/fixture/identity")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(before, after);
}

// ── Mailbox/query ──────────────────────────────────────────────────

/// Seven mailboxes, so a page size of 3 walks four pages (3, 3, 1, then
/// the empty terminal page). Flat `sortOrder asc, name asc` order is
/// proj-a ("Alpha"), proj-b ("beta"), inbox, drafts, sent, zeta
/// ("aardvark"), work: names compare case-folded, so "beta" sorts
/// before "Inbox" and "aardvark" before "Work".
const MAILBOX_QUERY_SCENARIO: &str = r#"
fixture({ name = "mailbox-query" })
account({ id = "acct", name = "q@example.com" })
mailbox({ id = "inbox", name = "Inbox", role = "inbox", sort_order = 0, is_subscribed = true })
mailbox({ id = "sent", name = "Sent", role = "sent", sort_order = 1, is_subscribed = true })
mailbox({ id = "drafts", name = "Drafts", role = "drafts", sort_order = 1, is_subscribed = true })
mailbox({ id = "work", name = "Work", sort_order = 5, is_subscribed = true })
mailbox({ id = "proj-a", name = "Alpha", parent_id = "work", sort_order = 0, is_subscribed = true })
mailbox({ id = "proj-b", name = "beta", parent_id = "work", sort_order = 0, is_subscribed = false })
mailbox({ id = "zeta", name = "aardvark", sort_order = 5, is_subscribed = true })
"#;

const FLAT_ORDER: [&str; 7] = [
    "proj-a", "proj-b", "inbox", "drafts", "sent", "zeta", "work",
];

async fn mailbox_query_call(args: Value) -> Value {
    let mut args = args;
    args["accountId"] = json!("acct");
    let body = post_jmap(
        router_with_lua_scenario(MAILBOX_QUERY_SCENARIO),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Mailbox/query", args, "q"]],
        }),
    )
    .await;
    body["methodResponses"][0].clone()
}

fn ids_of(response: &Value) -> Vec<String> {
    response[1]["ids"]
        .as_array()
        .unwrap_or_else(|| panic!("no ids in {response}"))
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

/// A mailbox inventory walk, request for request: sort
/// `sortOrder` asc then `name` asc, `limit` = page size, first page
/// `position: 0`, later pages `anchor` = previous last id with
/// `anchorOffset: 1`, each page followed by a `Mailbox/get` of its ids,
/// stopping on an empty ids page. Every continuation must exclude
/// the previous anchor.
#[tokio::test]
async fn mailbox_query_serves_sorted_inventory_walk_across_pages() {
    let app = router_with_lua_scenario(MAILBOX_QUERY_SCENARIO);
    let sort = json!([
        {"property": "sortOrder", "isAscending": true},
        {"property": "name", "isAscending": true},
    ]);
    let mut anchor: Option<String> = None;
    let mut walked: Vec<String> = Vec::new();
    let mut pages = Vec::new();
    loop {
        let mut query = json!({"accountId": "acct", "sort": sort, "limit": 3});
        match &anchor {
            Some(a) => {
                query["anchor"] = json!(a);
                query["anchorOffset"] = json!(1);
            }
            None => query["position"] = json!(0),
        }
        let body = post_jmap(
            app.clone(),
            json!({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                "methodCalls": [["Mailbox/query", query, "q"]],
            }),
        )
        .await;
        let resp = &body["methodResponses"][0];
        assert_eq!(resp[0], "Mailbox/query", "{resp}");
        assert_eq!(resp[1]["accountId"], "acct");
        assert_eq!(resp[1]["canCalculateChanges"], false);
        assert!(resp[1]["queryState"].is_string());
        let ids = ids_of(resp);
        pages.push(ids.len());
        if ids.is_empty() {
            break;
        }
        if let Some(a) = &anchor {
            assert!(!ids.contains(a), "page re-served anchor {a}: {ids:?}");
        }
        let get = post_jmap(
            app.clone(),
            json!({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                "methodCalls": [["Mailbox/get", {"accountId": "acct", "ids": ids}, "g"]],
            }),
        )
        .await;
        let got: Vec<&str> = get["methodResponses"][0][1]["list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(got, ids.iter().map(String::as_str).collect::<Vec<_>>());
        anchor = ids.last().cloned();
        walked.extend(ids);
        assert!(pages.len() < 10, "walk did not terminate");
    }
    assert_eq!(pages, vec![3, 3, 1, 0]);
    assert_eq!(walked, FLAT_ORDER);
}

#[tokio::test]
async fn mailbox_query_anchor_continuation_reports_resolved_position() {
    let resp = mailbox_query_call(json!({
        "sort": [{"property": "sortOrder"}, {"property": "name"}],
        "anchor": "inbox", "anchorOffset": 1, "limit": 2, "position": 0,
    }))
    .await;
    assert_eq!(ids_of(&resp), ["drafts", "sent"]);
    assert_eq!(resp[1]["position"], 3);
}

#[tokio::test]
async fn mailbox_query_clamps_extreme_anchor_offsets() {
    let initial = mailbox_query_call(json!({})).await;
    let ids = initial[1]["ids"].as_array().unwrap();
    assert!(ids.len() > 1);
    for (offset, want_position, want_ids) in [
        ((1_i64 << 53) - 1, ids.len(), json!([])),
        (-((1_i64 << 53) - 1), 0, json!([ids[0]])),
    ] {
        let result = mailbox_query_call(json!({
            "anchor": ids[1],
            "anchorOffset": offset,
            "limit": 1
        }))
        .await;
        assert_eq!(result[1]["position"], want_position);
        assert_eq!(result[1]["ids"], want_ids);
    }
}

#[tokio::test]
async fn mailbox_query_rejects_integers_outside_the_jmap_range() {
    for (key, value) in [
        ("position", json!(1_i64 << 53)),
        ("anchorOffset", json!(-(1_i64 << 53))),
        ("limit", json!(1_u64 << 53)),
    ] {
        let result = mailbox_query_call(json!({(key): value})).await;
        assert_eq!(result[1]["type"], "invalidArguments", "{key}: {result}");
    }
}

#[tokio::test]
async fn mailbox_query_unknown_anchor_is_anchor_not_found() {
    let resp = mailbox_query_call(json!({"anchor": "no-such", "anchorOffset": 1})).await;
    assert_eq!(resp[0], "error");
    assert_eq!(resp[1]["type"], "anchorNotFound");
}

#[tokio::test]
async fn mailbox_query_negative_position_counts_from_the_end() {
    let resp = mailbox_query_call(json!({
        "sort": [{"property": "sortOrder"}, {"property": "name"}],
        "position": -2, "calculateTotal": true,
    }))
    .await;
    assert_eq!(ids_of(&resp), ["zeta", "work"]);
    assert_eq!(resp[1]["position"], 5);
    assert_eq!(resp[1]["total"], 7);
}

#[tokio::test]
async fn mailbox_query_total_only_when_asked() {
    let resp = mailbox_query_call(json!({})).await;
    assert!(resp[1].get("total").is_none());
    assert_eq!(ids_of(&resp).len(), 7);
}

#[tokio::test]
async fn mailbox_query_filter_conditions() {
    let sort = json!([{"property": "sortOrder"}, {"property": "name"}]);
    let cases = [
        (
            json!({"parentId": null}),
            vec!["inbox", "drafts", "sent", "zeta", "work"],
        ),
        (json!({"parentId": "work"}), vec!["proj-a", "proj-b"]),
        (
            json!({"role": null}),
            vec!["proj-a", "proj-b", "zeta", "work"],
        ),
        (json!({"role": "sent"}), vec!["sent"]),
        (json!({"hasAnyRole": true}), vec!["inbox", "drafts", "sent"]),
        (json!({"isSubscribed": false}), vec!["proj-b"]),
        (
            json!({"name": "A"}),
            vec!["proj-a", "proj-b", "drafts", "zeta"],
        ),
        (
            json!({"operator": "OR", "conditions": [{"role": "inbox"}, {"parentId": "work"}]}),
            vec!["proj-a", "proj-b", "inbox"],
        ),
        (
            json!({"operator": "NOT", "conditions": [{"hasAnyRole": true}]}),
            vec!["proj-a", "proj-b", "zeta", "work"],
        ),
        (
            json!({"operator": "AND", "conditions": [{"parentId": null}, {"hasAnyRole": false}]}),
            vec!["zeta", "work"],
        ),
    ];
    for (filter, want) in cases {
        let resp = mailbox_query_call(json!({"filter": filter, "sort": sort})).await;
        assert_eq!(ids_of(&resp), want, "filter {filter}");
    }
}

#[tokio::test]
async fn mailbox_query_distinguishes_malformed_and_unsupported_filters() {
    for (filter, error) in [
        (json!(false), "invalidArguments"),
        (
            json!({"operator": "XOR", "conditions": []}),
            "invalidArguments",
        ),
        (
            json!({"operator": "AND", "conditions": null}),
            "invalidArguments",
        ),
        (
            json!({"operator": "AND", "conditions": [], "name": "Inbox"}),
            "invalidArguments",
        ),
        (json!({"conditions": []}), "invalidArguments"),
        (
            json!({"operator": "NOT", "conditions": [null]}),
            "invalidArguments",
        ),
        (json!({"parentId": false}), "invalidArguments"),
        (json!({"role": []}), "invalidArguments"),
        (json!({"name": null}), "invalidArguments"),
        (json!({"hasAnyRole": "true"}), "invalidArguments"),
        (json!({"isSubscribed": 1}), "invalidArguments"),
        (
            json!({"operator": "OR", "conditions": [{}, {"name": false}]}),
            "invalidArguments",
        ),
        (
            json!({"operator": "OR", "conditions": [{}, {"myRights": true}]}),
            "unsupportedFilter",
        ),
    ] {
        let response = mailbox_query_call(json!({"filter": filter})).await;
        assert_eq!(response[0], "error", "filter {filter}");
        assert_eq!(response[1]["type"], error, "filter {filter}");
    }
}

#[tokio::test]
async fn mailbox_query_filter_as_tree_drops_descendants_of_non_matches() {
    let resp = mailbox_query_call(json!({
        "filter": {"name": "a"},
        "filterAsTree": true,
        "sort": [{"property": "sortOrder"}, {"property": "name"}],
    }))
    .await;
    assert_eq!(ids_of(&resp), ["drafts", "zeta"]);
}

#[tokio::test]
async fn mailbox_query_sort_as_tree_places_children_after_parent() {
    let resp = mailbox_query_call(json!({
        "sortAsTree": true,
        "sort": [{"property": "sortOrder"}, {"property": "name"}],
    }))
    .await;
    assert_eq!(
        ids_of(&resp),
        [
            "inbox", "drafts", "sent", "zeta", "work", "proj-a", "proj-b"
        ]
    );
}

#[tokio::test]
async fn mailbox_query_descending_and_unknown_sort() {
    let resp = mailbox_query_call(json!({
        "sort": [{"property": "sortOrder", "isAscending": false}, {"property": "name"}],
        "limit": 2,
    }))
    .await;
    assert_eq!(ids_of(&resp), ["zeta", "work"]);

    let resp = mailbox_query_call(json!({"sort": [{"property": "totalEmails"}]})).await;
    assert_eq!(resp[0], "error");
    assert_eq!(resp[1]["type"], "unsupportedSort");

    let resp = mailbox_query_call(json!({"filter": {"myRights": true}})).await;
    assert_eq!(resp[0], "error");
    assert_eq!(resp[1]["type"], "unsupportedFilter");
}

#[tokio::test]
async fn mailbox_query_changes_cannot_calculate_and_unknown_account_errors() {
    let body = post_jmap(
        router_with_lua_scenario(MAILBOX_QUERY_SCENARIO),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [
                ["Mailbox/queryChanges", {"accountId": "acct", "sinceQueryState": "x"}, "a"],
                ["Mailbox/query", {"accountId": "nobody"}, "b"],
            ],
        }),
    )
    .await;
    assert_eq!(
        body["methodResponses"][0][1]["type"],
        "cannotCalculateChanges"
    );
    assert_eq!(body["methodResponses"][1][1]["type"], "accountNotFound");
}

// ── /set patch classification (RFC 8620 §5.3) ───────────────────────
//
// `invalidPatch` is a malformed PatchObject; `invalidProperties` is a
// well-formed patch whose result is not a valid record. The mock must
// tell the two apart rather than answering everything with one.

async fn email_update_error(app: &saehrimnir::web::Router, patch: Value) -> Value {
    let v = jmap_call_on(
        app,
        "Email/set",
        json!({ "accountId": "account-1", "update": { "email-001": patch } }),
        "u",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["updated"].is_null(), "{body:?}");
    body["notUpdated"]["email-001"].clone()
}

#[tokio::test]
async fn email_set_malformed_patch_is_invalid_patch() {
    let app = router();
    for patch in [
        json!("not an object"),
        json!({ "keywords": {}, "keywords/$seen": true }),
        json!({ "bogus/x": true }),
        json!({ "keywords/$seen/x": true }),
        json!({ "mailboxIds/mbx-inbox/x": true }),
        json!({ "keywords/a~2b": true }),
        json!({ "keywords/": true }),
    ] {
        let err = email_update_error(&app, patch.clone()).await;
        assert_eq!(err["type"], "invalidPatch", "patch {patch:?} -> {err:?}");
        assert!(err.get("properties").is_none(), "{err:?}");
    }
}

#[tokio::test]
async fn email_set_invalid_record_is_invalid_properties_naming_them() {
    let app = router();
    let err = email_update_error(&app, json!({ "subject": "x", "bogus": 1 })).await;
    assert_eq!(err["type"], "invalidProperties", "{err:?}");
    assert_eq!(err["properties"], json!(["bogus", "subject"]));

    // A pointer below an immutable but KNOWN property is reachable, so
    // it is the record (not the patch) that is wrong.
    let err = email_update_error(&app, json!({ "from/0": "x" })).await;
    assert_eq!(err["type"], "invalidProperties", "{err:?}");

    let err = email_update_error(&app, json!({ "keywords/$seen": "yes" })).await;
    assert_eq!(err["type"], "invalidProperties", "{err:?}");
}

/// RFC 6901: `~1` in a patch key is a `/` inside the keyword.
#[tokio::test]
async fn email_set_patch_keys_are_json_pointer_unescaped() {
    let app = router();
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "keywords/work~1urgent": true, "keywords/a~0b": true } }
        }),
        "u",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["updated"],
        json!({ "email-001": null })
    );
    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["email-001"], "properties": ["keywords"] }),
        "g",
    )
    .await;
    let kw = &v["methodResponses"][0][1]["list"][0]["keywords"];
    assert_eq!(kw["work/urgent"], true, "{kw:?}");
    assert_eq!(kw["a~b"], true, "{kw:?}");
}

async fn mailbox_update(app: &saehrimnir::web::Router, patch: Value) -> Value {
    let v = jmap_call_on(
        app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "update": { "mbx-archive": patch } }),
        "m",
    )
    .await;
    v["methodResponses"][0][1].clone()
}

#[tokio::test]
async fn mailbox_create_refuses_unsupported_and_mistyped_fields_per_item() {
    let app = router();
    let mut creates = serde_json::Map::new();
    let invalid = [
        ("role", json!(false)),
        ("isSubscribed", json!("false")),
        ("isSubscribed", Value::Null),
        ("sortOrder", json!("5")),
        ("sortOrder", json!(1.5)),
        ("sortOrder", json!(-1)),
        ("sortOrder", json!(1_u64 << 53)),
        ("sortOrder", Value::Null),
        ("shareWith", json!({"u1": {"mayReadItems": true}})),
        ("shareWith", Value::Null),
        ("totalEmails", json!(0)),
        ("unknown", json!(true)),
    ];
    for (i, (key, value)) in invalid.iter().enumerate() {
        creates.insert(
            i.to_string(),
            json!({"name": format!("Bad {i}"), (*key): value}),
        );
    }
    creates.insert(
        "good".into(),
        json!({
            "name": "Filed", "role": "sent", "parentId": null, "sortOrder": 5, "isSubscribed": false
        }),
    );
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({"accountId": "account-1", "create": creates}),
        "m",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    for (i, (key, _)) in invalid.iter().enumerate() {
        let err = &body["notCreated"][i.to_string()];
        assert_eq!(err["type"], "invalidProperties", "{body}");
        assert_eq!(err["properties"], json!([key]));
    }
    assert_eq!(body["created"]["good"]["id"], "mock-mailbox-3");
    let v = jmap_call_on(&app, "Mailbox/get", json!({"accountId": "account-1"}), "g").await;
    let list = v["methodResponses"][0][1]["list"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[2]["role"], "sent");
    assert_eq!(list[2]["sortOrder"], 5);
    assert_eq!(list[2]["isSubscribed"], false);
}

#[tokio::test]
async fn mailbox_sort_order_accepts_unsigned_jmap_integers_and_resets_on_update() {
    let app = router();
    let max = (1_u64 << 53) - 1;
    for n in [json!(-1), json!(max + 1)] {
        let body = mailbox_update(&app, json!({"sortOrder": n})).await;
        let err = &body["notUpdated"]["mbx-archive"];
        assert_eq!(err["type"], "invalidProperties");
        assert_eq!(err["properties"], json!(["sortOrder"]));
        assert_eq!(body["oldState"], body["newState"]);
    }
    for (value, expected) in [(json!(max), max), (Value::Null, 0)] {
        let body = mailbox_update(&app, json!({"sortOrder": value})).await;
        assert_eq!(body["updated"], json!({"mbx-archive": null}));
        let v = jmap_call_on(
            &app,
            "Mailbox/get",
            json!({"accountId": "account-1", "ids": ["mbx-archive"]}),
            "g",
        )
        .await;
        assert_eq!(v["methodResponses"][0][1]["list"][0]["sortOrder"], expected);
    }
}

#[tokio::test]
async fn mailbox_set_rejects_sharing_and_unknown_properties() {
    let app = router();
    for (path, value) in [
        ("shareWith", Value::Null),
        ("shareWith", json!({ "u1": { "mayReadItems": true } })),
        ("shareWith/u1", json!({ "mayReadItems": true })),
        ("shareWith/u1/mayReadItems", json!(false)),
    ] {
        let body = mailbox_update(&app, json!({ (path): value, "name": "Renamed" })).await;
        let err = &body["notUpdated"]["mbx-archive"];
        assert_eq!(err["type"], "invalidProperties", "{body}");
        assert_eq!(err["properties"], json!([path]));
        assert_eq!(body["oldState"], body["newState"]);
    }

    let body = mailbox_update(&app, json!({ "bogusB": 1, "bogusA": 2, "name": "X" })).await;
    let err = &body["notUpdated"]["mbx-archive"];
    assert_eq!(err["type"], "invalidProperties", "{body:?}");
    assert_eq!(err["properties"], json!(["bogusA", "bogusB"]));

    let body = mailbox_update(&app, json!({ "totalEmails": 3 })).await;
    let err = &body["notUpdated"]["mbx-archive"];
    assert_eq!(err["type"], "invalidProperties", "{body:?}");
    assert_eq!(err["properties"], json!(["totalEmails"]));

    for patch in [
        json!({ "name/x": "y" }),
        json!({ "shareWith/u1/mayReadItems/x": true }),
        json!({ "shareWith": {}, "shareWith/u1": {} }),
        json!(["not", "an", "object"]),
    ] {
        let body = mailbox_update(&app, patch.clone()).await;
        assert_eq!(
            body["notUpdated"]["mbx-archive"]["type"], "invalidPatch",
            "patch {patch:?} -> {body:?}"
        );
    }

    // No rename in a refused patch took effect.
    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1", "ids": ["mbx-archive"] }),
        "g",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["list"][0]["name"], "Archive");
}

// ── ContactCard/set account scoping ─────────────────────────────────

/// Create already refused another account's address book; update now
/// does too, and a card in another account is `notFound` to update and
/// destroy just as it is to `ContactCard/get`.
#[tokio::test]
async fn contact_card_set_update_refuses_another_accounts_address_book() {
    let app = multi_account_router();
    let v = jmap_call_on(
        &app,
        "ContactCard/set",
        json!({
            "accountId": "account-primary",
            "update": {
                "contact-primary-001": {
                    "addressBookIds/cf-primary": null,
                    "addressBookIds/cf-secondary": true
                },
                "contact-secondary-001": { "name": { "full": "Hijacked" } }
            },
            "destroy": ["contact-secondary-001"]
        }),
        "c",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["updated"].is_null(), "{body:?}");
    let err = &body["notUpdated"]["contact-primary-001"];
    assert_eq!(err["type"], "invalidProperties", "{body:?}");
    assert_eq!(err["properties"], json!(["addressBookIds"]));
    assert_eq!(
        body["notUpdated"]["contact-secondary-001"]["type"],
        "notFound"
    );
    assert!(body["destroyed"].is_null(), "{body:?}");
    assert_eq!(
        body["notDestroyed"]["contact-secondary-001"]["type"],
        "notFound"
    );

    let v = jmap_call_on(
        &app,
        "ContactCard/get",
        json!({ "accountId": "account-primary", "ids": ["contact-primary-001"] }),
        "g",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["addressBookIds"],
        json!({ "cf-primary": true })
    );
}

/// A client moves a card with member paths, never a whole-object value.
#[tokio::test]
async fn contact_card_set_moves_via_address_book_member_paths() {
    let app = contacts_router();
    let v = jmap_call_on(
        &app,
        "ContactCard/set",
        json!({
            "accountId": "account-1",
            "update": {
                "contact-001": {
                    "addressBookIds/cf-default": null,
                    "addressBookIds/cf-vendors": true
                }
            }
        }),
        "c",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["updated"],
        json!({ "contact-001": null }),
        "{v:?}"
    );
    let v = jmap_call_on(
        &app,
        "ContactCard/get",
        json!({ "accountId": "account-1", "ids": ["contact-001"] }),
        "g",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["addressBookIds"],
        json!({ "cf-vendors": true })
    );

    let v = jmap_call_on(
        &app,
        "ContactCard/set",
        json!({
            "accountId": "account-1",
            "update": {
                "contact-001": { "addressBookIds/cf-vendors/x": true },
                "contact-002": { "addressBookIds/cf-default": null }
            }
        }),
        "c2",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(body["notUpdated"]["contact-001"]["type"], "invalidPatch");
    assert_eq!(
        body["notUpdated"]["contact-002"]["type"], "invalidProperties",
        "a card must stay in an address book: {body:?}"
    );
}

const EMAIL_SEARCH_SCENARIO: &str = r#"
fixture { name = "email-search" }
account { id = "acct", name = "search@example.com", primary = true }
account { id = "other", name = "other@example.com" }
mailbox { id = "inbox", name = "Inbox", account_id = "acct" }
mailbox { id = "other-inbox", name = "Inbox", account_id = "other" }
email { id = "quiet", mailbox_ids = {"inbox"}, thread_id = "t1",
  received_at = "2026-01-15T15:00:00Z", body_text = "Unrelated" }
email { id = "cc", mailbox_ids = {"inbox"}, thread_id = "t1", cc = {"Case@example.com"},
  from = {name = "Sender Name", email = "sender@example.com"}, subject = "Quarterly report",
  keywords = {"$Flagged"}, has_attachment = true,
  received_at = "2026-01-15T14:00:00Z", body_html = "<p class='secret'>Budget &amp; costs</p>" }
email { id = "to", mailbox_ids = {"inbox"}, thread_id = "t1", to = {"Case@example.com"},
  received_at = "2026-01-15T13:00:00Z", body_text = "Second match" }
email { id = "bcc", mailbox_ids = {"inbox"}, thread_id = "t2", bcc = {"Case@example.com"},
  received_at = "2026-01-15T12:00:00Z", body_text = "Third match" }
email { id = "deleted", mailbox_ids = {"inbox"}, to = {"Case@example.com"}, keywords = {"$deleted"},
  received_at = "2026-01-15T16:00:00Z", body_text = "Invisible" }
email { id = "foreign", mailbox_ids = {"other-inbox"}, thread_id = "t1", to = {"Case@example.com"},
  received_at = "2026-01-15T17:00:00Z", body_text = "Other account" }
"#;

#[tokio::test]
async fn email_query_search_collapses_sorted_matches_before_paging() {
    let app = router_with_lua_scenario(EMAIL_SEARCH_SCENARIO);
    let mut args = json!({
        "accountId": "acct", "collapseThreads": true, "calculateTotal": true,
        "sort": [{"property": "receivedAt", "isAscending": false}],
        "position": 0, "limit": 1,
        "filter": {"operator": "AND", "conditions": [
            {"inMailbox": "inbox", "after": "2026-01-15T12:00:00Z"},
            {"operator": "OR", "conditions": [
                {"to": "case@example.com"}, {"cc": "case@example.com"}, {"bcc": "case@example.com"}
            ]}
        ]}
    });
    let first = jmap_call_on(&app, "Email/query", args.clone(), "first").await;
    let first = &first["methodResponses"][0][1];
    assert_eq!(first["ids"], json!(["cc"]));
    assert_eq!(first["total"], 2);
    assert_eq!(first["position"], 0);

    args["position"] = json!(1);
    let second = jmap_call_on(&app, "Email/query", args.clone(), "second").await;
    let second = &second["methodResponses"][0][1];
    assert_eq!(second["ids"], json!(["bcc"]));
    assert_eq!(second["total"], 2);
    assert_eq!(second["position"], 1);
    assert_eq!(second["queryState"], first["queryState"]);

    args["anchor"] = json!("to");
    let missing = jmap_call_on(&app, "Email/query", args.clone(), "anchor").await;
    assert_eq!(missing["methodResponses"][0][1]["type"], "anchorNotFound");

    args["anchor"] = Value::Null;
    args["position"] = json!(0);
    args["limit"] = json!(10);
    args["collapseThreads"] = json!(false);
    // Remove the mailbox predicate so visibility and account scoping
    // are each exercised independently of the filter.
    args["filter"] = args["filter"]["conditions"][1].clone();
    let all = jmap_call_on(&app, "Email/query", args, "all").await;
    let all = &all["methodResponses"][0][1];
    assert_eq!(all["ids"], json!(["cc", "to", "bcc"]));
    assert_eq!(all["total"], 3);
}

#[tokio::test]
async fn email_query_search_matches_fields_and_validates_the_entire_tree() {
    let app = router_with_lua_scenario(EMAIL_SEARCH_SCENARIO);
    for (filter, ids) in [
        (
            json!({"from": "SENDER NAME <sender@example.com>", "subject": "QUARTERLY",
                "body": "BUDGET & COSTS", "hasKeyword": "$flagged", "hasAttachment": true}),
            json!(["cc"]),
        ),
        (
            json!({"text": "case@example.com"}),
            json!(["cc", "to", "bcc"]),
        ),
        (json!({"body": "secret"}), json!([])),
        (
            json!({"operator": "NOT", "conditions": [{"hasAttachment": true}, {"subject": "report"}]}),
            json!(["quiet", "to", "bcc"]),
        ),
        (
            json!({"operator": "NOT", "conditions": [{"body": "unrelated"}, {"hasAttachment": false}]}),
            json!(["cc"]),
        ),
        (json!({"operator": "OR", "conditions": []}), json!([])),
    ] {
        let got = jmap_call_on(
            &app,
            "Email/query",
            json!({"accountId": "acct", "filter": filter}),
            "q",
        )
        .await;
        assert_eq!(got["methodResponses"][0][1]["ids"], ids, "{got}");
    }
    for (filter, want) in [
        (
            json!({"operator": "OR", "conditions": [{}, {"hasAttachment": "true"}]}),
            "invalidArguments",
        ),
        (
            json!({"operator": "AND", "conditions": [], "subject": "report"}),
            "invalidArguments",
        ),
        (
            json!({"operator": "NOT", "conditions": [{"sentAfter": "2026-01-15T00:00:00Z"}]}),
            "unsupportedFilter",
        ),
    ] {
        let got = jmap_call_on(
            &app,
            "Email/query",
            json!({"accountId": "acct", "filter": filter}),
            "q",
        )
        .await;
        assert_eq!(got["methodResponses"][0][1]["type"], want, "{got}");
    }
    let got = jmap_call_on(
        &app,
        "Email/query",
        json!({"accountId": "acct", "collapseThreads": "true"}),
        "q",
    )
    .await;
    assert_eq!(got["methodResponses"][0][1]["type"], "invalidArguments");
}

#[tokio::test]
async fn email_query_stalwart_sent_dates_require_both_opt_ins() {
    const CAP: &str = "urn:stalwart:jmap";
    const SCENARIO: &str = r#"
fixture({ name = "sent-date" })
account({ id = "acct", name = "test@example.com" })
mailbox({ id = "in", name = "Inbox", role = "inbox" })
email({ id = "lo", mailbox_ids = {"in"}, body_text = "sent", sent_at = "1969-12-31T23:59:58Z", received_at = "2026-01-01T00:00:00Z" })
email({ id = "hit", mailbox_ids = {"in"}, body_text = "sent", sent_at = "1969-12-31T23:59:59Z", received_at = "2026-01-01T00:00:00Z" })
email({ id = "hi", mailbox_ids = {"in"}, body_text = "sent", sent_at = "1970-01-01T00:00:00Z", received_at = "2026-01-01T00:00:00Z" })
"#;
    let disabled = router_with_lua_scenario(SCENARIO);
    let enabled =
        router_with_lua_scenario(&format!("{SCENARIO}\njmap({{ stalwart_jmap = true }})"));
    let session = |app: saehrimnir::web::Router| async move {
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/jmap/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await
    };
    let off = session(disabled.clone()).await;
    let on = session(enabled.clone()).await;
    assert!(off["capabilities"][CAP].is_null());
    assert_eq!(on["capabilities"][CAP], json!({}));
    assert_ne!(off["state"], on["state"]);

    let mut request = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", CAP],
        "methodCalls": [["Email/query", {
            "accountId": "acct",
            "filter": {"operator": "AND", "conditions": [
                {"sentAfter": "1969-12-31T23:59:58.5Z"},
                {"sentBefore": "1970-01-01T00:00:00.5Z"}
            ]}
        }, "q"]]
    });
    let response = post_jmap_response(disabled, request.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await["type"],
        "urn:ietf:params:jmap:error:unknownCapability"
    );

    let result = post_jmap(enabled.clone(), request.clone()).await;
    assert_eq!(result["methodResponses"][0][1]["ids"], json!(["hit"]));

    request["using"].as_array_mut().unwrap().pop();
    let result = post_jmap(enabled, request).await;
    assert_eq!(result["methodResponses"][0][1]["type"], "unsupportedFilter");
}

// ── Email/query sort (RFC 8621 §4.4.2) ──────────────────────────────

// `size` is the assembled message's octet count, so the bodies set it:
// e-b < e-c = e-d < e-a. e-c and e-d differ only in the five bytes
// "Fwd: " of the subject, which e-d's five extra body bytes make up, so
// they tie on size and exercise the id tiebreak.
const EMAIL_SORT_SCENARIO_TEMPLATE: &str = r#"
fixture({ name = "email-sort" })
account({ id = "acct", name = "me@example.com" })
mailbox({ id = "mbx", name = "Inbox", role = "inbox" })
email({ id = "e-a", mailbox_ids = {"mbx"}, thread_id = "t1", from = "zed@example.com",
  to = {"amy@example.com"}, subject = "Re: banana", keywords = {"$flagged"},
  received_at = "2026-01-15T10:00:00Z", sent_at = "2026-01-15T09:00:00Z", body_text = "BODY_A" })
email({ id = "e-b", mailbox_ids = {"mbx"}, thread_id = "t1", from = "Bob@example.com",
  to = {"cat@example.com"}, subject = "apple",
  received_at = "2026-01-15T11:00:00Z", sent_at = "2026-01-15T08:00:00Z", body_text = "BODY_B" })
email({ id = "e-c", mailbox_ids = {"mbx"}, thread_id = "t2", from = "amy@example.com",
  to = {"bob@example.com"}, subject = "Fwd: cherry", keywords = {"$flagged"},
  received_at = "2026-01-15T09:00:00Z", sent_at = "2026-01-15T10:00:00Z", body_text = "BODY_C" })
email({ id = "e-d", mailbox_ids = {"mbx"}, thread_id = "t3", from = "amy@example.com",
  to = {"bob@example.com"}, subject = "cherry",
  received_at = "2026-01-15T09:00:00Z", sent_at = "2026-01-15T07:00:00Z", body_text = "BODY_D" })
"#;

fn email_sort_scenario() -> String {
    EMAIL_SORT_SCENARIO_TEMPLATE
        .replace("BODY_A", &"a".repeat(300))
        .replace("BODY_B", &"b".repeat(100))
        .replace("BODY_C", &"c".repeat(200))
        .replace("BODY_D", &"d".repeat(205))
}

async fn sorted_email_ids(app: &saehrimnir::web::Router, sort: Option<Value>) -> Value {
    let mut args = json!({ "accountId": "acct" });
    if let Some(sort) = sort {
        args["sort"] = sort;
    }
    let v = jmap_call_on(app, "Email/query", args, "q").await;
    let body = &v["methodResponses"][0][1];
    if body.get("ids").is_none() {
        return body.clone();
    }
    body["ids"].clone()
}

#[tokio::test]
async fn email_query_honours_sort_comparators_with_id_tiebreak() {
    let app = router_with_lua_scenario(&email_sort_scenario());
    let cases = [
        // No sort: unchanged default, receivedAt desc then id asc.
        (None, json!(["e-b", "e-a", "e-c", "e-d"])),
        (
            Some(json!([{ "property": "receivedAt", "isAscending": false }])),
            json!(["e-b", "e-a", "e-c", "e-d"]),
        ),
        (
            Some(json!([{ "property": "receivedAt" }])),
            json!(["e-c", "e-d", "e-a", "e-b"]),
        ),
        (
            Some(json!([{ "property": "receivedAt", "collation": "unimplemented" }])),
            json!(["e-c", "e-d", "e-a", "e-b"]),
        ),
        (
            Some(json!([{ "property": "sentAt", "isAscending": true }])),
            json!(["e-d", "e-b", "e-a", "e-c"]),
        ),
        (
            Some(json!([{ "property": "size", "isAscending": true }])),
            json!(["e-b", "e-c", "e-d", "e-a"]),
        ),
        // The id tiebreak stays ascending under a descending comparator.
        (
            Some(json!([{ "property": "size", "isAscending": false }])),
            json!(["e-a", "e-c", "e-d", "e-b"]),
        ),
        (
            Some(json!([{ "property": "from", "isAscending": true }])),
            json!(["e-c", "e-d", "e-b", "e-a"]),
        ),
        (
            Some(json!([{ "property": "from", "isAscending": true, "collation": "i;octet" }])),
            json!(["e-b", "e-c", "e-d", "e-a"]),
        ),
        (
            Some(json!([{ "property": "to", "isAscending": true }])),
            json!(["e-a", "e-c", "e-d", "e-b"]),
        ),
        // Base subject: "Re: " / "Fwd: " stripped.
        (
            Some(json!([{ "property": "subject", "isAscending": true }])),
            json!(["e-b", "e-a", "e-c", "e-d"]),
        ),
        (
            Some(json!([
                { "property": "hasKeyword", "keyword": "$flagged", "isAscending": false },
                { "property": "receivedAt", "isAscending": true }
            ])),
            json!(["e-c", "e-a", "e-d", "e-b"]),
        ),
        (
            Some(json!([
                { "property": "someInThreadHaveKeyword", "keyword": "$flagged", "isAscending": false }
            ])),
            json!(["e-a", "e-b", "e-c", "e-d"]),
        ),
        (
            Some(json!([
                { "property": "allInThreadHaveKeyword", "keyword": "$flagged", "isAscending": false }
            ])),
            json!(["e-c", "e-a", "e-b", "e-d"]),
        ),
    ];
    for (sort, expected) in cases {
        let got = sorted_email_ids(&app, sort.clone()).await;
        assert_eq!(got, expected, "sort {sort:?}");
    }
}

#[tokio::test]
async fn email_query_sorts_with_the_registered_unicode_casemap() {
    let scenario = email_sort_scenario()
        .replace("Re: banana", "Re: \u{00e9}clair")
        .replace("apple", "e\u{0301}clair")
        .replace("Fwd: cherry", "Fwd: Zebra")
        .replace("cherry", "\u{ff26}ish");
    let app = router_with_lua_scenario(&scenario);
    let ids = sorted_email_ids(
        &app,
        Some(json!([{ "property": "subject", "collation": "I;UNICODE-CASEMAP" }])),
    )
    .await;
    assert_eq!(ids, json!(["e-a", "e-b", "e-d", "e-c"]));
}

#[tokio::test]
async fn email_query_rejects_unsupported_sort() {
    let app = router_with_lua_scenario(&email_sort_scenario());
    for sort in [
        json!([{ "property": "preview" }]),
        json!([{ "property": "subject", "collation": "i;basic" }]),
    ] {
        let v = jmap_call_on(
            &app,
            "Email/query",
            json!({ "accountId": "acct", "sort": sort }),
            "q",
        )
        .await;
        assert_eq!(v["methodResponses"][0][0], "error", "{v:?}");
        assert_eq!(v["methodResponses"][0][1]["type"], "unsupportedSort");
    }
    let v = jmap_call_on(
        &app,
        "Email/query",
        json!({ "accountId": "acct", "sort": [{ "property": "hasKeyword" }] }),
        "q",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["type"], "invalidArguments");
}

// ── Principal/get state is per account ──────────────────────────────

/// RFC 8620 §5.1: `state` belongs to the requested account. A write on
/// the secondary must not leak into what the primary is told, and the
/// secondary must see its own advanced token.
#[tokio::test]
async fn principal_get_reports_the_requesting_accounts_state() {
    let v = post_jmap_to(
        multi_account_router(),
        json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:ietf:params:jmap:principals"
            ],
            "methodCalls": [
                ["Mailbox/set", {
                    "accountId": "account-secondary",
                    "create": { "n": { "name": "Fresh" } }
                }, "s"],
                ["Principal/get", { "accountId": "account-primary", "ids": [] }, "p1"],
                ["Principal/get", { "accountId": "account-secondary", "ids": [] }, "p2"],
                ["Mailbox/get", { "accountId": "account-primary", "ids": [] }, "g1"],
            ],
        }),
    )
    .await;
    let mr = &v["methodResponses"];
    let secondary_new = mr[0][1]["newState"].as_str().unwrap();
    assert_ne!(mr[0][1]["oldState"], mr[0][1]["newState"], "{v:?}");
    assert_eq!(mr[1][1]["state"], mr[3][1]["state"], "{v:?}");
    assert_ne!(mr[1][1]["state"], secondary_new, "{v:?}");
    assert_eq!(mr[2][1]["state"], secondary_new, "{v:?}");
}

// ── /set account scoping and creation references ────────────────────

/// RFC 8620 §5.3 scopes every `/set` id to `accountId`: another
/// account's email is `notFound` to update and destroy, and a mailbox of
/// another account (or no mailbox at all) cannot become a membership on
/// create or update.
#[tokio::test]
async fn email_set_is_scoped_to_the_request_account() {
    let app = multi_account_router();
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-primary",
            "create": {
                "foreign": { "mailboxIds": { "mbx-secondary-inbox": true } },
                "straddle": {
                    "mailboxIds": { "mbx-primary-inbox": true, "mbx-secondary-inbox": true }
                }
            },
            "update": {
                "email-secondary-001": { "keywords/$seen": true },
                "email-primary-001": { "mailboxIds/mbx-secondary-inbox": true }
            },
            "destroy": ["email-secondary-001"]
        }),
        "c",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["created"].is_null(), "{body:?}");
    assert!(body["updated"].is_null(), "{body:?}");
    assert!(body["destroyed"].is_null(), "{body:?}");
    for key in ["foreign", "straddle"] {
        assert_eq!(
            body["notCreated"][key]["type"], "invalidProperties",
            "{body:?}"
        );
        assert_eq!(body["notCreated"][key]["properties"], json!(["mailboxIds"]));
    }
    assert_eq!(
        body["notUpdated"]["email-secondary-001"]["type"],
        "notFound"
    );
    assert_eq!(
        body["notUpdated"]["email-primary-001"]["properties"],
        json!(["mailboxIds"])
    );
    assert_eq!(
        body["notDestroyed"]["email-secondary-001"]["type"],
        "notFound"
    );
    assert_eq!(body["oldState"], body["newState"], "nothing may have moved");

    // An unknown mailbox is refused the same way on update.
    let v = jmap_call(
        "Email/set",
        json!({
            "accountId": "account-1",
            "update": { "email-001": { "mailboxIds/mbx-phantom": true } }
        }),
        "u",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["notUpdated"]["email-001"]["type"], "invalidProperties",
        "{body:?}"
    );
}

#[tokio::test]
async fn malformed_arguments_refuse_the_entire_set_call() {
    let app = multi_account_router();
    for (kind, id, patch) in [
        (
            "Email",
            "email-primary-001",
            json!({ "keywords/test": true }),
        ),
        ("Mailbox", "mbx-primary-inbox", json!({ "name": "Renamed" })),
        (
            "CalendarEvent",
            "ev-primary-001",
            json!({ "title": "Renamed" }),
        ),
        (
            "ContactCard",
            "contact-primary-001",
            json!({ "name": { "full": "Renamed" } }),
        ),
    ] {
        let get = format!("{kind}/get");
        let set = format!("{kind}/set");
        let get_args = json!({ "accountId": "account-primary", "ids": [id] });
        let before = jmap_call_on(&app, &get, get_args.clone(), "get").await;
        assert_eq!(before["methodResponses"][0][1]["list"][0]["id"], id);
        for (key, bad) in [
            ("create", json!([])),
            ("update", json!(false)),
            ("ifInState", json!(0)),
            ("destroy", json!(id)),
            ("destroy", json!([id, 7])),
        ] {
            let mut args = json!({
                "accountId": "account-primary",
                "update": { (id): patch },
            });
            if key == "update" {
                args["destroy"] = json!([id]);
            }
            args[key] = bad;
            let response = jmap_call_on(&app, &set, args, "set").await;
            let reply = &response["methodResponses"][0];
            assert_eq!(reply[0], "error", "{kind}: {reply}");
            assert_eq!(reply[1]["type"], "invalidArguments", "{kind}: {reply}");
            assert_eq!(
                jmap_call_on(&app, &get, get_args.clone(), "get").await,
                before
            );
        }
        let empty = jmap_call_on(
            &app,
            &set,
            json!({
                "accountId": "account-primary", "create": null, "update": null,
                "destroy": null, "ifInState": null
            }),
            "empty",
        )
        .await;
        let reply = &empty["methodResponses"][0];
        assert_eq!(reply[0], set);
        assert_eq!(reply[1]["oldState"], reply[1]["newState"]);
    }
}

#[tokio::test]
async fn email_import_requires_an_emails_object_and_a_valid_state_guard() {
    let app = router();
    for mut args in [
        json!({}),
        json!({"emails": null}),
        json!({"emails": []}),
        json!({"emails": {}, "ifInState": false}),
    ] {
        args["accountId"] = json!("account-1");
        let response = jmap_call_on(&app, "Email/import", args, "import").await;
        let reply = &response["methodResponses"][0];
        assert_eq!(reply[0], "error", "{reply}");
        assert_eq!(reply[1]["type"], "invalidArguments", "{reply}");
    }
    let response = jmap_call_on(
        &app,
        "Email/import",
        json!({"accountId": "account-1", "emails": {}, "ifInState": null}),
        "import",
    )
    .await;
    let reply = &response["methodResponses"][0];
    assert_eq!(reply[0], "Email/import");
    assert_eq!(reply[1]["oldState"], reply[1]["newState"]);
}

#[tokio::test]
async fn mailbox_and_event_set_are_scoped_to_the_request_account() {
    let app = multi_account_router();
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-primary",
            "update": {
                "mbx-secondary-inbox": { "name": "Hijacked" },
                "mbx-primary-inbox": { "parentId": "mbx-secondary-inbox" }
            },
            "destroy": ["mbx-secondary-inbox"]
        }),
        "m",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["notUpdated"]["mbx-secondary-inbox"]["type"], "notFound",
        "{body:?}"
    );
    assert_eq!(
        body["notUpdated"]["mbx-primary-inbox"]["properties"],
        json!(["parentId"])
    );
    assert_eq!(
        body["notDestroyed"]["mbx-secondary-inbox"]["type"],
        "notFound"
    );

    let v = jmap_call_on(
        &app,
        "CalendarEvent/set",
        json!({
            "accountId": "account-primary",
            "create": {
                "e": {
                    "calendarIds": { "cal-secondary": true },
                    "title": "x",
                    "start": "2026-03-01T10:00:00"
                }
            },
            "update": {
                "ev-secondary-001": { "title": "Hijacked" },
                "ev-primary-001": { "calendarIds": { "cal-secondary": true } }
            },
            "destroy": ["ev-secondary-001"]
        }),
        "e",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert_eq!(
        body["notCreated"]["e"]["properties"],
        json!(["calendarIds"]),
        "{body:?}"
    );
    assert_eq!(body["notUpdated"]["ev-secondary-001"]["type"], "notFound");
    assert_eq!(
        body["notUpdated"]["ev-primary-001"]["properties"],
        json!(["calendarIds"])
    );
    assert_eq!(body["notDestroyed"]["ev-secondary-001"]["type"], "notFound");
}

/// RFC 8620 §3.3 / §5.3 creation references. A child create may name a
/// parent created in the same call regardless of map order, later calls
/// resolve `#id` in create bodies and patch paths, and the response
/// echoes the request's `createdIds` grown by every create.
#[tokio::test]
async fn creation_references_resolve_across_the_request() {
    let v = post_jmap_to(
        router(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "createdIds": { "seeded": "mbx-archive" },
            "methodCalls": [
                ["Mailbox/set", {
                    "accountId": "account-1",
                    // "a-child" sorts before "z-parent", so a single
                    // in-order pass would see the reference unresolved.
                    "create": {
                        "a-child": { "name": "Child", "parentId": "#z-parent" },
                        "z-parent": { "name": "Parent", "parentId": "#seeded" }
                    }
                }, "m"],
                ["Email/set", {
                    "accountId": "account-1",
                    "create": { "msg": { "mailboxIds": { "#z-parent": true } } },
                    "update": { "email-001": { "mailboxIds/#a-child": true } }
                }, "e"],
                ["Email/set", {
                    "accountId": "account-1",
                    "update": { "#msg": { "keywords/$seen": true } },
                    "destroy": ["#nobody"]
                }, "f"],
                ["Mailbox/get", { "accountId": "account-1", "ids": null }, "g"],
            ],
        }),
    )
    .await;
    let mr = &v["methodResponses"];
    let parent = mr[0][1]["created"]["z-parent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let child = mr[0][1]["created"]["a-child"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let msg = mr[1][1]["created"]["msg"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(mr[1][1]["notUpdated"].is_null(), "{v:?}");
    assert_eq!(mr[2][1]["updated"], json!({ msg.clone(): null }), "{v:?}");
    assert_eq!(mr[2][1]["notDestroyed"]["#nobody"]["type"], "notFound");

    let list = mr[3][1]["list"].as_array().unwrap();
    let parent_of = |id: &str| {
        list.iter()
            .find(|m| m["id"] == id)
            .map(|m| m["parentId"].clone())
            .unwrap()
    };
    assert_eq!(parent_of(&child), json!(parent));
    assert_eq!(parent_of(&parent), json!("mbx-archive"));

    assert_eq!(
        v["createdIds"],
        json!({
            "seeded": "mbx-archive",
            "a-child": child,
            "z-parent": parent,
            "msg": msg,
        })
    );

    // Without a request `createdIds` the response omits the field.
    let v = jmap_call("Mailbox/get", json!({ "accountId": "account-1" }), "g").await;
    assert!(v.get("createdIds").is_none(), "{v:?}");
}

/// A failed update addressed by `#x` reports the server id; a whole
/// `mailboxIds` map holding `null` is malformed; a `calendarIds` map
/// naming a second (foreign) calendar is refused rather than dropped.
#[tokio::test]
async fn set_edge_shapes_are_refused_not_dropped() {
    let v = post_jmap_to(
        router(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [
                ["Email/set", {
                    "accountId": "account-1",
                    "create": { "m": { "mailboxIds": { "mbx-inbox": true } } }
                }, "c"],
                ["Email/set", {
                    "accountId": "account-1",
                    "update": {
                        "#m": { "mailboxIds/mbx-phantom": true },
                        "email-001": { "mailboxIds": { "mbx-inbox": true, "mbx-archive": null } }
                    }
                }, "u"],
            ],
        }),
    )
    .await;
    let mr = &v["methodResponses"];
    let m = mr[0][1]["created"]["m"]["id"].as_str().unwrap();
    let not_updated = &mr[1][1]["notUpdated"];
    assert_eq!(not_updated[m]["type"], "invalidProperties", "{v:?}");
    assert!(not_updated.get("#m").is_none(), "{v:?}");
    assert_eq!(
        not_updated["email-001"]["properties"],
        json!(["mailboxIds"])
    );

    let v = jmap_call_on(
        &multi_account_router(),
        "CalendarEvent/set",
        json!({
            "accountId": "account-primary",
            "update": {
                "ev-primary-001": {
                    "calendarIds": { "cal-primary": true, "cal-secondary": true }
                }
            }
        }),
        "e",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["notUpdated"]["ev-primary-001"]["properties"],
        json!(["calendarIds"])
    );
}

/// Creates that reference each other can never resolve.
#[tokio::test]
async fn mailbox_create_reference_cycle_is_refused() {
    let v = jmap_call(
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "create": {
                "a": { "name": "A", "parentId": "#b" },
                "b": { "name": "B", "parentId": "#a" }
            }
        }),
        "m",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["created"].is_null(), "{body:?}");
    for key in ["a", "b"] {
        assert_eq!(body["notCreated"][key]["properties"], json!(["parentId"]));
    }
}

/// A parent cycle is judged on the forest the WHOLE call leaves behind:
/// a swap that is only transiently cyclic succeeds, a real cycle is
/// refused without moving anything.
#[tokio::test]
async fn mailbox_parent_cycles_are_judged_on_the_final_forest() {
    let app = router();
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "update": {
                "mbx-archive": { "parentId": "mbx-inbox" },
                "mbx-inbox": { "parentId": "mbx-archive" }
            }
        }),
        "cycle",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["updated"].is_null(), "{body:?}");
    assert_eq!(
        body["notUpdated"]["mbx-archive"]["properties"],
        json!(["parentId"])
    );
    assert_eq!(
        body["notUpdated"]["mbx-inbox"]["properties"],
        json!(["parentId"])
    );

    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "update": { "mbx-archive": { "parentId": "mbx-archive" } }
        }),
        "self",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["notUpdated"]["mbx-archive"]["properties"],
        json!(["parentId"])
    );

    // archive under inbox, then swap in one call: inbox under archive.
    jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "update": { "mbx-archive": { "parentId": "mbx-inbox" } }
        }),
        "nest",
    )
    .await;
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "update": {
                "mbx-archive": { "parentId": null },
                "mbx-inbox": { "parentId": "mbx-archive" }
            }
        }),
        "swap",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["notUpdated"].is_null(), "{body:?}");
    assert_eq!(
        body["updated"],
        json!({ "mbx-archive": null, "mbx-inbox": null })
    );
}

/// RFC 8621 §2.5 `mailboxHasChild`: a parent outlives a child that is not
/// actually destroyed, so no `parentId` is ever left dangling.
#[tokio::test]
async fn mailbox_destroy_refuses_a_parent_until_its_children_are_gone() {
    let app = router();
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({
            "accountId": "account-1",
            "create": {
                "p": { "name": "P" },
                "c": { "name": "C", "parentId": "#p" }
            }
        }),
        "mk",
    )
    .await;
    let created = &v["methodResponses"][0][1]["created"];
    let p = created["p"]["id"].as_str().unwrap().to_string();
    let c = created["c"]["id"].as_str().unwrap().to_string();

    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "destroy": [p.clone()] }),
        "alone",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["notDestroyed"][&p]["type"],
        "mailboxHasChild"
    );

    // Child and parent together, child listed last: both go.
    let v = jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "destroy": [p.clone(), c.clone()] }),
        "both",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["notDestroyed"].is_null(), "{body:?}");
    assert_eq!(body["destroyed"], json!([c, p]));
}

/// The create a read-receipt send makes: a `header:*` field, the
/// threading ids, `sentAt` and `sender` used to be dropped silently. Each
/// now reaches the assembled message, so `Email/get` reads it back in the
/// form it was written and the blob carries the same bytes.
#[tokio::test]
async fn email_set_create_keeps_header_properties_and_compose_fields() {
    let app = send_router();
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({
            "accountId": "account-1",
            "create": { "c": {
                "mailboxIds": { "mbx-drafts": true },
                "from": [
                    { "name": null, "email": "test@example.com" },
                    { "name": "Baker, Bea", "email": "bea@example.com" }
                ],
                "to": [{ "name": "Builder, Bob", "email": "bob@example.com" }],
                "subject": "Receipt please",
                "sentAt": "2026-03-01T09:30:00+01:00",
                "inReplyTo": ["orig@example.com"],
                "references": ["root@example.com", "orig@example.com"],
                "sender": [{ "name": "Ann, Assistant", "email": "ann@example.com" }],
                "header:Disposition-Notification-To:asAddresses":
                    [{ "name": null, "email": "test@example.com" }],
                "header:X-Trace": "  raw\r\n folded",
                "bodyStructure": { "type": "text/plain", "partId": "1" },
                "bodyValues": { "1": { "value": "Body." } }
            } }
        }),
        "create",
    )
    .await;
    let body = &v["methodResponses"][0][1];
    assert!(body["notCreated"].is_null(), "{body:?}");
    let id = body["created"]["c"]["id"].as_str().unwrap().to_string();

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({
            "accountId": "account-1",
            "ids": [id],
            "properties": [
                "header:Disposition-Notification-To:asAddresses",
                "header:X-Trace",
                "header:Date:asDate",
            ],
        }),
        "get",
    )
    .await;
    let e = &v["methodResponses"][0][1]["list"][0];
    assert_eq!(
        e["header:Disposition-Notification-To:asAddresses"],
        json!([{ "name": null, "email": "test@example.com" }]),
        "{e:?}"
    );
    assert_eq!(e["header:X-Trace"], "  raw\r\n folded");
    assert_eq!(e["header:Date:asDate"], "2026-03-01T08:30:00Z");
    assert_eq!(e["sentAt"], "2026-03-01T08:30:00Z");
    assert_eq!(
        e["sender"],
        json!([{ "name": "Ann, Assistant", "email": "ann@example.com" }])
    );
    assert_eq!(
        e["from"],
        json!([
            { "name": null, "email": "test@example.com" },
            { "name": "Baker, Bea", "email": "bea@example.com" }
        ])
    );
    assert_eq!(e["inReplyTo"], json!(["orig@example.com"]));
    assert_eq!(
        e["references"],
        json!(["root@example.com", "orig@example.com"])
    );

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/jmap/download/account-1/blob-{id}/m.eml"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw = resp.into_body().bytes().await.unwrap();
    let raw = String::from_utf8(raw.to_vec()).unwrap();
    assert!(
        raw.contains("Disposition-Notification-To: test@example.com\r\n"),
        "{raw}"
    );
    assert!(
        raw.contains("From: <test@example.com>, \"Baker, Bea\" <bea@example.com>\r\n"),
        "{raw}"
    );
    assert!(raw.contains("X-Trace:  raw\r\n folded\r\n"), "{raw}");
    assert!(raw.contains("In-Reply-To: <orig@example.com>\r\n"), "{raw}");
    assert!(
        raw.contains("To: \"Builder, Bob\" <bob@example.com>\r\n"),
        "{raw}"
    );
}

/// What an `Email/set` create cannot hold is refused with
/// `invalidProperties` naming it, never dropped.
#[tokio::test]
async fn email_set_create_refuses_what_it_cannot_store() {
    let app = send_router();
    let cases: Vec<(Value, &str)> = vec![
        (json!({ "id": "x" }), "id"),
        (json!({ "flavour": "x" }), "flavour"),
        (json!({ "headers": [] }), "headers"),
        (
            json!({ "header:From:asAddresses": [] }),
            "header:From:asAddresses",
        ),
        (
            json!({ "header:content-type": " text/html" }),
            "header:content-type",
        ),
        (
            json!({ "header:MIME-Version": " 1.0" }),
            "header:MIME-Version",
        ),
        (
            json!({ "header:X-Bad": " a\r\nX-Injected: b" }),
            "header:X-Bad",
        ),
        (json!({ "header:X-Bad": " a\nb" }), "header:X-Bad"),
        (
            json!({ "header:List-Post:asText": "x" }),
            "header:List-Post:asText",
        ),
        (json!({ "subject": "a\r\nBcc: x@example.com" }), "subject"),
        (json!({ "keywords": [] }), "keywords"),
        (json!({ "keywords": null }), "keywords"),
        (json!({ "keywords": { "$Deleted": true } }), "keywords"),
        (json!({ "sentAt": "yesterday" }), "sentAt"),
    ];
    for (extra, prop) in cases {
        let mut create = json!({ "mailboxIds": { "mbx-drafts": true } });
        for (k, val) in extra.as_object().unwrap() {
            create[k] = val.clone();
        }
        let v = jmap_call_on(
            &app,
            "Email/set",
            json!({ "accountId": "account-1", "create": { "c": create } }),
            "c",
        )
        .await;
        let err = &v["methodResponses"][0][1]["notCreated"]["c"];
        assert_eq!(err["type"], "invalidProperties", "{prop}: {v:?}");
        assert_eq!(err["properties"], json!([prop]), "{prop}: {v:?}");
    }
    // One header named by two properties.
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "create": { "c": {
            "mailboxIds": { "mbx-drafts": true },
            "header:X-A": " 1",
            "header:x-a:asText": "2",
        } } }),
        "dup",
    )
    .await;
    let err = &v["methodResponses"][0][1]["notCreated"]["c"];
    assert_eq!(err["type"], "invalidProperties", "{v:?}");
}

fn submission(email_id: &str, envelope: Option<Value>) -> Value {
    let mut sub = json!({
        "emailId": email_id,
        "identityId": "identity-account-1-test_example_com",
    });
    if let Some(env) = envelope {
        sub["envelope"] = env;
    }
    json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": [
            ["EmailSubmission/set", {
                "accountId": "account-1",
                "create": { "s": sub }
            }, "c0"]
        ]
    })
}

/// RFC 8621 sections 7.5 and 9.6: a submission naming an identity is
/// refused `forbiddenFrom` when the message From is not that identity's
/// address and `forbiddenMailFrom` when an explicit envelope MAIL FROM
/// is not; an omitted envelope and the empty reverse-path pass.
#[tokio::test]
async fn email_submission_checks_from_and_mail_from_against_the_identity() {
    let app = send_router();
    let rcpt = json!([{ "email": "bob@example.com" }]);
    let outcome = |v: &Value| v["methodResponses"][0][1].clone();

    // email-001 is From alice@example.com, not the identity's address.
    let v = post_jmap(app.clone(), submission("email-001", None)).await;
    assert_eq!(
        outcome(&v)["notCreated"]["s"]["type"],
        "forbiddenFrom",
        "{v:?}"
    );

    let v = post_jmap(
        app.clone(),
        submission(
            "draft-001",
            Some(json!({ "mailFrom": { "email": "other@example.com" }, "rcptTo": rcpt })),
        ),
    )
    .await;
    assert_eq!(
        outcome(&v)["notCreated"]["s"]["type"],
        "forbiddenMailFrom",
        "{v:?}"
    );

    let v = post_jmap(
        app.clone(),
        submission("draft-001", Some(json!({ "mailFrom": { "email": 7 } }))),
    )
    .await;
    assert_eq!(
        outcome(&v)["notCreated"]["s"]["properties"],
        json!(["envelope"])
    );

    for (n, env) in [
        None,
        Some(json!({ "mailFrom": { "email": "test@example.com" }, "rcptTo": rcpt })),
        Some(json!({ "mailFrom": { "email": "" }, "rcptTo": rcpt })),
    ]
    .into_iter()
    .enumerate()
    {
        let v = post_jmap(app.clone(), submission("draft-001", env.clone())).await;
        assert_eq!(
            outcome(&v)["created"]["s"]["id"],
            format!("submission-{}", n + 1),
            "{env:?}: {v:?}"
        );
    }
}

/// RFC 8621 section 4.1.1: a message carrying IMAP `\Deleted` MUST NOT be
/// visible over JMAP. It drops out of reads and counts, leaves the change
/// feed as a destroy and comes back as a create, and a JMAP write cannot
/// set the keyword.
#[tokio::test]
async fn imap_deleted_messages_are_invisible_to_jmap() {
    let fix = fixture::load(std::path::Path::new("fixtures/send-small.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = routes::router(routes::AppState::for_test(handles));
    let set_deleted = |on: bool| {
        handle.write().unwrap().mutate(|f| {
            let e = f.emails.iter_mut().find(|e| e.id == "email-001").unwrap();
            if on {
                e.keywords.push("$deleted".into());
            } else {
                e.keywords.retain(|k| k != "$deleted");
            }
            fixture::MutationDiff {
                email_updated: vec!["email-001".into()],
                ..Default::default()
            }
        })
    };
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    set_deleted(true);
    let s1 = handle.read().unwrap().state_for("account-1").to_string();

    let v = jmap_call_on(
        &app,
        "Email/get",
        json!({ "accountId": "account-1", "ids": ["email-001"] }),
        "g",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["notFound"], json!(["email-001"]));
    let v = jmap_call_on(
        &app,
        "Email/query",
        json!({ "accountId": "account-1" }),
        "q",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["ids"], json!(["draft-001"]));
    let v = jmap_call_on(
        &app,
        "Mailbox/get",
        json!({ "accountId": "account-1", "ids": ["mbx-inbox"] }),
        "m",
    )
    .await;
    assert_eq!(v["methodResponses"][0][1]["list"][0]["totalEmails"], 0);

    let changes = |method: &'static str, since: String| {
        let app = app.clone();
        async move {
            let v = jmap_call_on(
                &app,
                method,
                json!({ "accountId": "account-1", "sinceState": since }),
                "ch",
            )
            .await;
            v["methodResponses"][0][1].clone()
        }
    };
    let ch = changes("Email/changes", s0.clone()).await;
    assert_eq!(ch["destroyed"], json!(["email-001"]), "{ch:?}");
    assert_eq!(ch["updated"], json!([]), "{ch:?}");
    let ch = changes("Thread/changes", s0.clone()).await;
    assert_eq!(ch["destroyed"], json!(["email-001"]), "{ch:?}");

    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "update": { "email-001": { "keywords/$seen": true } } }),
        "u",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["notUpdated"]["email-001"]["type"],
        "notFound"
    );
    let v = jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "update": { "draft-001": { "keywords/$deleted": true } } }),
        "u2",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["notUpdated"]["draft-001"]["properties"],
        json!(["keywords"])
    );

    set_deleted(false);
    let ch = changes("Email/changes", s1).await;
    assert_eq!(ch["created"], json!(["email-001"]), "{ch:?}");
    let ch = changes("Email/changes", s0).await;
    assert_eq!(ch["updated"], json!(["email-001"]), "{ch:?}");
    assert_eq!(ch["created"], json!([]), "{ch:?}");
}

async fn mailbox_changes_on(app: &saehrimnir::web::Router, since: &str) -> Value {
    let v = jmap_call_on(
        app,
        "Mailbox/changes",
        json!({ "accountId": "account-1", "sinceState": since }),
        "mc",
    )
    .await;
    v["methodResponses"][0][1].clone()
}

async fn inbox_counts(app: &saehrimnir::web::Router) -> Value {
    let v = jmap_call_on(
        app,
        "Mailbox/get",
        json!({ "accountId": "account-1", "ids": ["mbx-inbox"] }),
        "mg",
    )
    .await;
    let m = &v["methodResponses"][0][1]["list"][0];
    json!([
        m["totalEmails"],
        m["unreadEmails"],
        m["totalThreads"],
        m["unreadThreads"]
    ])
}

/// RFC 8621 section 2.2: a change that only moves a mailbox's counts
/// reports the mailbox as updated, with the count names as
/// `updatedProperties`; a window that also carries a real mailbox
/// update reports `null`. Section 2.1: `$draft` is not unread.
#[tokio::test]
async fn mailbox_changes_report_count_only_moves() {
    let app = router();
    assert_eq!(inbox_counts(&app).await, json!([2, 2, 2, 2]));

    jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "update": { "email-001": { "keywords/$seen": true } } }),
        "u",
    )
    .await;
    assert_eq!(inbox_counts(&app).await, json!([2, 1, 2, 1]));
    let ch = mailbox_changes_on(&app, "fixture-state").await;
    assert_eq!(ch["updated"], json!(["mbx-inbox"]), "{ch:?}");
    assert_eq!(
        ch["updatedProperties"],
        json!([
            "totalEmails",
            "unreadEmails",
            "totalThreads",
            "unreadThreads"
        ])
    );

    // A body-only-shaped write that moves no count records no mailbox.
    let state = ch["newState"].as_str().unwrap().to_string();
    jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "update": { "email-001": { "keywords/$flagged": true } } }),
        "f",
    )
    .await;
    let ch = mailbox_changes_on(&app, &state).await;
    assert_eq!(ch["updated"], json!([]), "{ch:?}");
    assert_eq!(ch["updatedProperties"], Value::Null);

    jmap_call_on(
        &app,
        "Email/set",
        json!({ "accountId": "account-1", "update": { "email-002": { "keywords/$draft": true } } }),
        "d",
    )
    .await;
    assert_eq!(inbox_counts(&app).await, json!([2, 0, 2, 0]));

    jmap_call_on(
        &app,
        "Mailbox/set",
        json!({ "accountId": "account-1", "update": { "mbx-archive": { "name": "Old" } } }),
        "r",
    )
    .await;
    let ch = mailbox_changes_on(&app, "fixture-state").await;
    assert_eq!(ch["updated"], json!(["mbx-inbox", "mbx-archive"]), "{ch:?}");
    assert_eq!(ch["updatedProperties"], Value::Null);
}

/// RFC 8621 section 2.1 `unreadThreads`: a thread is unread for a
/// mailbox when ANY of its emails is unread, wherever filed - except an
/// email only in Trash, which counts only for Trash.
#[test]
fn unread_threads_follow_the_whole_thread_and_the_trash_rules() {
    let mut fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    fix.mutate(|f| {
        for e in &mut f.emails {
            e.thread_id = "t".into();
        }
        f.emails[0].keywords.push("$seen".into());
        f.emails[1].mailbox_ids = vec!["mbx-archive".into()];
        fixture::MutationDiff {
            email_updated: vec!["email-001".into(), "email-002".into()],
            ..Default::default()
        }
    });
    // email-002 (unread) sits in Archive; email-001 (read) in Inbox. One
    // thread, unread for Inbox through its Archive member.
    let counts = fix.jmap_mailbox_counts("account-1");
    assert_eq!(counts["mbx-inbox"].unread_threads, 1);
    assert_eq!(counts["mbx-inbox"].unread_emails, 0);

    // Make Archive the Trash: the unread email is now only in Trash and
    // stops making the Inbox thread unread - with no email touched.
    fix.mutate(|f| {
        f.mailboxes[1].role = Some(fixture::Role::Trash);
        fixture::MutationDiff {
            mailbox_updated: vec!["mbx-archive".into()],
            ..Default::default()
        }
    });
    let counts = fix.jmap_mailbox_counts("account-1");
    assert_eq!(counts["mbx-inbox"].unread_threads, 0);
    assert_eq!(counts["mbx-archive"].unread_threads, 1);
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
    assert!(
        delta.updated.iter().any(|id| id == "mbx-inbox"),
        "{delta:?}"
    );
    assert!(!counts_only, "the role change is a producer update");
    // The role change also relabels the member it touched no field of.
    let fixture::GmailHistory::Delta { records, .. } = fix.gmail_history_since("account-1", 2)
    else {
        panic!("known history");
    };
    assert_eq!(
        records[0].labels_added,
        vec![("email-002".to_string(), vec!["TRASH".to_string()])]
    );
}

/// A created reply joins the thread its `inReplyTo` names when the
/// subjects match after reply-prefix stripping; a changed subject keeps
/// it a thread of its own.
#[tokio::test]
async fn email_set_create_reply_joins_the_thread_it_answers() {
    let app = router();
    let create = |subject: &'static str| {
        let app = app.clone();
        async move {
            let v = jmap_call_on(
                &app,
                "Email/set",
                json!({ "accountId": "account-1", "create": { "r": {
                    "mailboxIds": { "mbx-inbox": true },
                    "subject": subject,
                    "inReplyTo": ["email-001@example.com"],
                    "references": ["email-001@example.com"],
                    "bodyStructure": { "type": "text/plain", "partId": "1" },
                    "bodyValues": { "1": { "value": "x" } }
                } } }),
                "c",
            )
            .await;
            v["methodResponses"][0][1]["created"]["r"].clone()
        }
    };
    let joined = create("RE: [list]  hello").await;
    assert_eq!(joined["threadId"], "email-001", "{joined:?}");
    let own = create("Something else").await;
    assert_eq!(own["threadId"], own["id"], "{own:?}");

    let v = jmap_call_on(
        &app,
        "Thread/get",
        json!({ "accountId": "account-1", "ids": ["email-001"] }),
        "t",
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["emailIds"],
        json!(["email-001", joined["id"]])
    );
}

/// `Email/import` reads the reply headers off the raw message, so an
/// imported reply threads like a created one.
#[test]
fn imported_reply_headers_are_projected_and_thread() {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-small.toml")).unwrap();
    let raw = "From: bob@example.com\r\nSubject: Re: Hello\r\n\
               Message-ID: <r1@example.com>\r\n\
               In-Reply-To: <email-001@example.com>\r\n\
               References: <root@example.com> <email-001@example.com>\r\n\r\nhi\r\n";
    let email = fixture::Email::from_raw_rfc822(
        "imp".into(),
        "account-1".into(),
        None,
        vec!["mbx-inbox".into()],
        vec![],
        fix.delivery_anchor(),
        raw.as_bytes(),
    );
    assert_eq!(email.in_reply_to, vec!["<email-001@example.com>"]);
    assert_eq!(
        email.references,
        vec!["<root@example.com>", "<email-001@example.com>"]
    );
    assert_eq!(fix.reply_thread(&email).as_deref(), Some("email-001"));
}

#[tokio::test]
async fn jmap_header_only_draft_replacement_keeps_the_upload_identity() {
    let app = send_router();
    let get_draft = |id: &str| {
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/get", {"accountId": "account-1", "ids": [id]}, "get"]],
        })
    };
    let old = post_jmap(app.clone(), get_draft("draft-001")).await;
    let old = &old["methodResponses"][0][1];
    let old_blob = old["list"][0]["blobId"].as_str().unwrap();
    let download = |blob| {
        Request::builder()
            .uri(format!("/jmap/download/account-1/{blob}/draft.eml"))
            .body(Body::empty())
            .unwrap()
    };
    let raw = app.clone().oneshot(download(old_blob)).await.unwrap();
    let raw = raw.into_body().bytes().await.unwrap();
    let mut spliced = std::str::from_utf8(&raw)
        .unwrap()
        .replace("Subject: Draft subject\r\n", "Subject: Spliced subject\r\n")
        .into_bytes();
    spliced.extend_from_slice(b"\xff\r\n");
    let upload = app
        .clone()
        .oneshot(
            Request::post("/jmap/upload/account-1")
                .header(header::CONTENT_TYPE, "message/rfc822")
                .body(Body::from(spliced.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload.status(), StatusCode::CREATED);
    let upload = body_json(upload).await;
    let blob = upload["blobId"].as_str().unwrap();

    let import = |state: &Value, received_at: &str| {
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/import", {
                "accountId": "account-1", "ifInState": state,
                "emails": {"replacement": {
                    "blobId": blob, "mailboxIds": {"mbx-drafts": true}, "keywords": {"$draft": true},
                    "receivedAt": received_at
                }}
            }, "import"]]
        })
    };
    let saved_at = "2026-02-01T12:30:00Z";
    let stale = post_jmap(app.clone(), import(&json!("stale"), saved_at)).await;
    assert_eq!(stale["methodResponses"][0][1]["type"], "stateMismatch");
    let mistyped = post_jmap(app.clone(), import(&json!(false), saved_at)).await;
    assert_eq!(
        mistyped["methodResponses"][0][1]["type"],
        "invalidArguments"
    );
    for (property, value) in [("keywords", json!([])), ("subject", json!("New subject"))] {
        let mut request = import(&old["state"], saved_at);
        request["methodCalls"][0][1]["emails"]["replacement"][property] = value;
        let refused = post_jmap(app.clone(), request).await;
        let result = &refused["methodResponses"][0][1];
        let err = &result["notCreated"]["replacement"];
        assert_eq!(err["type"], "invalidProperties", "{result}");
        assert_eq!(err["properties"], json!([property]));
        assert_eq!(result["newState"], old["state"]);
    }
    let bad = post_jmap(app.clone(), import(&old["state"], "not a date")).await;
    assert_eq!(
        bad["methodResponses"][0][1]["notCreated"]["replacement"]["type"],
        "invalidProperties"
    );
    let result = post_jmap(app.clone(), import(&old["state"], saved_at)).await;
    let result = &result["methodResponses"][0][1];
    let created = &result["created"]["replacement"];
    assert_eq!(created["blobId"], blob);
    let id = created["id"].as_str().unwrap();

    let destroy = post_jmap(
        app.clone(),
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/set", {
                "accountId": "account-1", "ifInState": result["newState"],
                "destroy": ["draft-001"]
            }, "destroy"]]
        }),
    )
    .await;
    assert_eq!(
        destroy["methodResponses"][0][1]["destroyed"],
        json!(["draft-001"])
    );
    let get = post_jmap(app.clone(), get_draft(id)).await;
    let draft = &get["methodResponses"][0][1]["list"][0];
    assert_eq!(draft["blobId"], blob);
    assert_eq!(draft["receivedAt"], saved_at);
    assert_eq!(draft["subject"], "Spliced subject");
    let resp = app.oneshot(download(blob)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.into_body().bytes().await.unwrap(), spliced.as_slice());
}

#[tokio::test]
async fn jmap_raw_mime_has_matching_body_structure_values_and_blobs() {
    let fix = fixture::load(std::path::Path::new("fixtures/body-raw.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let got = post_jmap(app.clone(), json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [["Email/get", {
            "accountId": "account-1", "ids": ["raw-message"],
            "properties": ["bodyStructure", "textBody", "htmlBody", "bodyValues", "attachments", "hasAttachment"],
            "fetchAllBodyValues": true
        }, "get"]]
    })).await;
    let message = &got["methodResponses"][0][1]["list"][0];
    assert_eq!(message["hasAttachment"], true);
    assert_eq!(message["from"][0]["email"], "alice@example.com");
    assert_eq!(message["from"][1]["name"], "Baker, Bea");
    assert_eq!(message["to"][0]["email"], "test@example.com");
    assert_eq!(message["to"][1]["email"], "second@example.com");
    assert_eq!(message["to"][2]["email"], "third@example.com");
    let root = &message["bodyStructure"];
    assert_eq!(root["type"], "multipart/mixed");
    assert_eq!(root["subParts"][0]["type"], "multipart/alternative");
    for (slot, index, value) in [
        ("textBody", 0, "plain body"),
        ("htmlBody", 1, "<p>HTML body</p>"),
    ] {
        let part = &message[slot][0];
        let id = part["partId"].as_str().unwrap();
        assert_eq!(root["subParts"][0]["subParts"][index]["partId"], id);
        assert_eq!(message["bodyValues"][id]["value"], value);
    }
    let attachment = &message["attachments"][0];
    assert_eq!(attachment["name"], "file.bin");
    assert_eq!(root["subParts"][1]["blobId"], attachment["blobId"]);
    for (part, expected) in [
        (&message["textBody"][0], b"plain body".as_slice()),
        (attachment, &[0, 1, 255]),
    ] {
        let blob = part["blobId"].as_str().unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("/jmap/download/account-1/{blob}/part"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.into_body().bytes().await.unwrap(), expected);
    }
}

#[tokio::test]
async fn email_query_search_reads_parsed_mime_and_opaque_body_slices() {
    let fix = fixture::load(std::path::Path::new("fixtures/body-raw.toml")).unwrap();
    let parsed = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    let opaque = router_with_lua_scenario(
        r#"
        fixture { name = "opaque-search" }
        account { id = "account-1", name = "search@example.com" }
        mailbox { id = "inbox", name = "Inbox" }
        email { id = "opaque", mailbox_ids = {"inbox"}, received_at = "2026-01-15T12:00:00Z",
          from = "author@example.com", body_text = "fixture fallback",
          body_raw_bytes = "From: Wire Sender <wire@example.com>\r\n\r\nWire body" }
    "#,
    );
    for (app, filter, ids) in [
        (
            &parsed,
            json!({"from": "BAKER, BEA", "body": "HTML BODY"}),
            json!(["raw-message"]),
        ),
        (&parsed, json!({"text": "file.bin"}), json!([])),
        (
            &opaque,
            json!({"from": "wire sender", "body": "WIRE BODY"}),
            json!(["opaque"]),
        ),
        (&opaque, json!({"body": "wire@example.com"}), json!([])),
    ] {
        let got = jmap_call_on(
            app,
            "Email/query",
            json!({"accountId": "account-1", "filter": filter}),
            "q",
        )
        .await;
        assert_eq!(got["methodResponses"][0][1]["ids"], ids, "{got}");
    }
}

#[test]
fn lua_body_path_loads_relative_to_the_fixture_directory() {
    let source = r#"
        fixture { name = "raw-lua" }
        account { id = "account-1", name = "test@example.com" }
        mailbox { id = "mbx-inbox", name = "Inbox", role = "inbox" }
        email {
            id = "raw-message",
            mailbox_ids = { "mbx-inbox" },
            received_at = "2026-01-15T10:00:00Z",
            body_path = "body-raw.eml",
        }
    "#;
    let fixture =
        lua::load_source_with_dir(source, "@raw.lua", std::path::Path::new("fixtures")).unwrap();
    let email = &fixture.emails[0];
    assert_eq!(
        email.raw_bytes.as_deref(),
        Some(include_bytes!("../fixtures/body-raw.eml").as_slice())
    );
    assert_eq!(email.subject.as_deref(), Some("Multipart delivery"));
    assert_eq!(email.attachments[0].data, [0, 1, 255]);
}
