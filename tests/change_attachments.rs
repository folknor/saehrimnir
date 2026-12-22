#![allow(clippy::unwrap_used)]

//! A change-script `email_create` op carrying an attachment: it loads
//! (it used to be refused at load) and the delivered message serves the
//! attachment through the same projection as a baseline one.

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, routes};

async fn post(app: &saehrimnir::web::Router, uri: &str, body: Value) -> Value {
    let resp = app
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
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn change_script_email_create_delivers_its_attachment() {
    let fix = fixture::load(std::path::Path::new("fixtures/change-attachment.toml")).unwrap();
    let app = routes::router(routes::AppState::for_test(SharedHandles::for_test(fix)));
    post(&app, "/test/fixture/step", json!({ "expect": "attached" })).await;
    let got = post(
        &app,
        "/jmap/api",
        json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [["Email/get", { "accountId": "account-1", "ids": ["email-att"] }, "g"]],
        }),
    )
    .await;
    let email = &got["methodResponses"][0][1]["list"][0];
    assert_eq!(
        email["attachments"][0]["blobId"], "blob-change-att",
        "{got:?}"
    );
    assert_eq!(email["attachments"][0]["name"], "sample.txt");
}
