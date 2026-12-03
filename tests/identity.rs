#![allow(clippy::unwrap_used)]

//! JMAP Identity surface (RFC 8621 §6) projected from the fixture's
//! sending identities (`[[send_as]]`), plus its cross-protocol link to
//! Gmail `settings/sendAs`.

use axum::{
    body::Body,
    http::{Request, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, gmail, routes};

fn handle(path: &str) -> SharedHandles {
    SharedHandles::for_test(fixture::load(std::path::Path::new(path)).unwrap())
}

fn jmap(h: &SharedHandles) -> axum::Router {
    routes::router(routes::AppState::for_test(h.clone()))
}

async fn call(app: axum::Router, calls: Value) -> Value {
    let envelope = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": calls,
    });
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
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// An account with no authored rows still has its own address as an
/// identity, so bifrost's identity listing (and a send through that
/// account) has a concrete row to pick.
#[tokio::test]
async fn identity_get_lists_the_implicit_primary() {
    let h = handle("fixtures/jmap-small.toml");
    let v = call(
        jmap(&h),
        json!([["Identity/get", { "accountId": "account-1" }, "i"]]),
    )
    .await;
    let mr = &v["methodResponses"][0];
    assert_eq!(mr[0], "Identity/get", "{v:?}");
    assert_eq!(mr[1]["notFound"], json!([]));
    assert_eq!(
        mr[1]["list"],
        json!([{
            "id": "identity-account-1-test_example_com",
            "name": "",
            "email": "test@example.com",
            "replyTo": null,
            "bcc": null,
            "textSignature": "",
            "htmlSignature": "",
            "mayDelete": false,
        }])
    );
}

/// bifrost's shared-account send issues `Identity/get` with the FOREIGN
/// account's id. Each account sees exactly its own rows, and an id from
/// another account is `notFound`.
#[tokio::test]
async fn identity_get_is_scoped_to_the_request_account() {
    let h = handle("fixtures/multi-account-small.toml");
    let v = call(
        jmap(&h),
        json!([
            ["Identity/get", {
                "accountId": "account-secondary",
                "properties": ["name", "email", "htmlSignature"],
            }, "a"],
            ["Identity/get", {
                "accountId": "account-primary",
                "ids": ["identity-account-secondary-secondary_example_com"],
            }, "b"],
        ]),
    )
    .await;
    let a = &v["methodResponses"][0][1];
    assert_eq!(
        a["list"],
        json!([{
            "id": "identity-account-secondary-secondary_example_com",
            "name": "Secondary User",
            "email": "secondary@example.com",
            "htmlSignature": "<p>Sent from secondary</p>",
        }]),
        "{v:?}"
    );
    let b = &v["methodResponses"][1][1];
    assert_eq!(b["list"], json!([]));
    assert_eq!(
        b["notFound"],
        json!(["identity-account-secondary-secondary_example_com"])
    );
}

/// A real update advances the account state, is reported by
/// `Identity/changes`, and is visible on the Gmail projection of the
/// same row. A repeated identical update is confirmed without moving
/// the state.
#[tokio::test]
async fn identity_set_update_round_trips_across_protocols() {
    let h = handle("fixtures/multi-account-small.toml");
    let id = "identity-account-primary-primary_example_com";
    let v = call(
        jmap(&h),
        json!([
            ["Identity/set", {
                "accountId": "account-primary",
                "update": { id: {
                    "name": "Renamed",
                    "textSignature": "-- renamed",
                    "htmlSignature": "<p>renamed</p>",
                    "replyTo": [{ "name": "Desk", "email": "desk@example.com" }],
                    "id": id,
                    "mayDelete": false,
                }},
            }, "s"],
        ]),
    )
    .await;
    let set = &v["methodResponses"][0][1];
    assert_eq!(set["updated"], json!({ id: null }), "{v:?}");
    let old = set["oldState"].as_str().unwrap().to_string();
    let new = set["newState"].as_str().unwrap().to_string();
    assert_ne!(old, new);

    let v = call(
        jmap(&h),
        json!([
            ["Identity/changes", { "accountId": "account-primary", "sinceState": old }, "c"],
            ["Identity/get", { "accountId": "account-primary", "ids": [id] }, "g"],
            ["Identity/set", {
                "accountId": "account-primary",
                "update": { id: { "name": "Renamed" } },
            }, "again"],
        ]),
    )
    .await;
    let changes = &v["methodResponses"][0][1];
    assert_eq!(changes["updated"], json!([id]), "{v:?}");
    assert_eq!(changes["created"], json!([]));
    assert_eq!(changes["destroyed"], json!([]));
    assert_eq!(changes["newState"], new.as_str());
    let got = &v["methodResponses"][1][1]["list"][0];
    assert_eq!(got["name"], "Renamed");
    assert_eq!(got["textSignature"], "-- renamed");
    assert_eq!(
        got["replyTo"],
        json!([{ "name": "Desk", "email": "desk@example.com" }])
    );
    let again = &v["methodResponses"][2][1];
    assert_eq!(again["updated"], json!({ id: null }));
    assert_eq!(
        again["oldState"], again["newState"],
        "no-op must not advance"
    );

    let gmail_app = gmail::router(gmail::AppState::for_test(h.clone()));
    let get_send_as = || async {
        let resp = gmail_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/gmail/v1/users/me/settings/sendAs/primary@example.com")
                    .header(header::AUTHORIZATION, "Bearer x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let g = get_send_as().await;
    assert_eq!(g["displayName"], "Renamed");
    assert_eq!(g["signature"], "<p>renamed</p>");
    assert_eq!(g["replyToAddress"], "desk@example.com");

    let reset = jmap(&h)
        .oneshot(
            Request::post("/test/fixture/reset")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(reset.status().is_success());
    assert_eq!(get_send_as().await["signature"], "<p>Sent from primary</p>");
}

/// Rows are fixed by the fixture: create and destroy are refused per
/// item, a changed immutable property and an unknown property are
/// `invalidProperties`, a pointer inside a property is `invalidPatch`,
/// and another account's identity is `notFound`.
#[tokio::test]
async fn identity_set_refusals() {
    let h = handle("fixtures/multi-account-small.toml");
    let mine = "identity-account-primary-primary_example_com";
    let theirs = "identity-account-secondary-secondary_example_com";
    let v = call(
        jmap(&h),
        json!([["Identity/set", {
            "accountId": "account-primary",
            "create": { "n": { "email": "new@example.com" } },
            "destroy": [mine, "identity-nope"],
            "update": {
                theirs: { "name": "x" },
            },
        }, "s"]]),
    )
    .await;
    let r = &v["methodResponses"][0][1];
    assert_eq!(r["notCreated"]["n"]["type"], "forbidden", "{v:?}");
    assert_eq!(r["notDestroyed"][mine]["type"], "forbidden");
    assert_eq!(r["notDestroyed"]["identity-nope"]["type"], "notFound");
    assert_eq!(r["notUpdated"][theirs]["type"], "notFound");
    assert_eq!(r["oldState"], r["newState"]);

    for (patch, kind) in [
        (json!({ "email": "other@example.com" }), "invalidProperties"),
        (json!({ "colour": "red" }), "invalidProperties"),
        (
            json!({ "bcc": [{ "email": "b@example.com" }] }),
            "forbidden",
        ),
        (json!({ "name": null }), "invalidProperties"),
        (
            json!({ "replyTo/0": { "email": "a@example.com" } }),
            "invalidPatch",
        ),
    ] {
        let v = call(
            jmap(&h),
            json!([["Identity/set", {
                "accountId": "account-primary",
                "update": { mine: patch.clone() },
            }, "s"]]),
        )
        .await;
        assert_eq!(
            v["methodResponses"][0][1]["notUpdated"][mine]["type"], kind,
            "{patch}: {v:?}"
        );
    }

    // A wrongly-typed top-level argument is a method error, not an
    // empty success; a repeated get id is answered once.
    let v = call(
        jmap(&h),
        json!([
            ["Identity/set", { "accountId": "account-primary", "update": [] }, "u"],
            ["Identity/set", { "accountId": "account-primary", "destroy": [1] }, "d"],
            ["Identity/get", { "accountId": "account-primary", "ids": [mine, mine, "x", "x"] }, "g"],
        ]),
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["type"], "invalidArguments",
        "{v:?}"
    );
    assert_eq!(v["methodResponses"][1][1]["type"], "invalidArguments");
    assert_eq!(
        v["methodResponses"][2][1]["list"].as_array().unwrap().len(),
        1
    );
    assert_eq!(v["methodResponses"][2][1]["notFound"], json!(["x"]));
}

async fn gmail_patch(h: &SharedHandles, body: Value) {
    let resp = gmail::router(gmail::AppState::for_test(h.clone()))
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/gmail/v1/users/me/settings/sendAs/primary@example.com")
                .header(header::AUTHORIZATION, "Bearer x")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

/// A wrongly-typed Gmail sendAs PATCH field is refused, not read as a
/// clear of the shared identity.
#[tokio::test]
async fn gmail_patch_refuses_wrong_field_types() {
    let h = handle("fixtures/multi-account-small.toml");
    for body in [
        json!({ "signature": false }),
        json!({ "replyToAddress": 42 }),
        json!([]),
    ] {
        let resp = gmail::router(gmail::AppState::for_test(h.clone()))
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/gmail/v1/users/me/settings/sendAs/primary@example.com")
                    .header(header::AUTHORIZATION, "Bearer x")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400, "{body}");
    }
    let v = call(
        jmap(&h),
        json!([["Identity/get", {
            "accountId": "account-primary",
            "ids": ["identity-account-primary-primary_example_com"],
        }, "g"]]),
    )
    .await;
    assert_eq!(
        v["methodResponses"][0][1]["list"][0]["htmlSignature"],
        "<p>Sent from primary</p>"
    );
}

/// Gmail sees only the first JMAP reply-to. Echoing it back through a
/// Gmail PATCH keeps the rest of the list (and moves no state); a new
/// address replaces the list with that one, and advances the state.
#[tokio::test]
async fn gmail_patch_keeps_a_jmap_reply_to_list_it_cannot_see() {
    let h = handle("fixtures/multi-account-small.toml");
    let id = "identity-account-primary-primary_example_com";
    let both = json!([
        { "name": null, "email": "a@example.com" },
        { "name": "B", "email": "b@example.com" },
    ]);
    call(
        jmap(&h),
        json!([["Identity/set", {
            "accountId": "account-primary",
            "update": { id: { "replyTo": both.clone() } },
        }, "s"]]),
    )
    .await;
    let get = json!([["Identity/get", { "accountId": "account-primary", "ids": [id] }, "g"]]);
    let before = call(jmap(&h), get.clone()).await;

    gmail_patch(&h, json!({ "replyToAddress": "a@example.com" })).await;
    let after = call(jmap(&h), get.clone()).await;
    assert_eq!(after["methodResponses"][0][1]["list"][0]["replyTo"], both);
    assert_eq!(
        after["methodResponses"][0][1]["state"],
        before["methodResponses"][0][1]["state"]
    );

    gmail_patch(&h, json!({ "replyToAddress": "c@example.com" })).await;
    let after = call(jmap(&h), get).await;
    assert_eq!(
        after["methodResponses"][0][1]["list"][0]["replyTo"],
        json!([{ "name": null, "email": "c@example.com" }])
    );
    assert_ne!(
        after["methodResponses"][0][1]["state"],
        before["methodResponses"][0][1]["state"]
    );
}
