#![allow(clippy::unwrap_used)]

//! EWS `MoveItem` between the public tree and a mailbox, Graph
//! `translateExchangeIds`, and staged Autodiscover redirects, against
//! `fixtures/ews-mixed-moves.toml`. Request bodies are spelled the way
//! a client builds them.
//!
//! Covers per-input `translateExchangeIds` verdicts and account scope (a
//! mailbox and a message sharing a REST id), the lossless round trip of
//! a mailbox message through a public folder and back (Cc, Message-ID,
//! HTML body and attachment kept; `$draft` and the owner reaction
//! dropped; attachment ids re-minted), an authored public item landing
//! in another account, the refusals that change nothing, and the staged
//! Autodiscover redirect chain (SOAP address then URL redirect then
//! settings at the target, POX, a loop, unserved paths).

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::ews;
use saehrimnir::graph::exchange_ids::{decode, encode};
use saehrimnir::shared::SharedHandles;

fn handle() -> SharedHandles {
    SharedHandles::for_test(
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap(),
    )
}

/// Graph with EWS co-mounted, as `main.rs` serves it.
fn app(h: &SharedHandles) -> axum::Router {
    saehrimnir::graph::router(saehrimnir::graph::AppState::for_test(h.clone()))
        .merge(ews::router(ews::AppState::for_test(h.clone())))
}

async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    ct: &str,
    body: String,
) -> (StatusCode, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn ews_op(app: &axum::Router, inner: &str) -> String {
    let body = format!(
        "<?xml version=\"1.0\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" \
xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" \
xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\"><soap:Body>{inner}</soap:Body></soap:Envelope>"
    );
    let (status, out) = send(
        app,
        "POST",
        "/EWS/Exchange.asmx",
        "text/xml; charset=utf-8",
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    out
}

fn move_body(id: &str, to: &str) -> String {
    format!(
        "<m:MoveItem><m:ToFolderId><t:FolderId Id=\"{to}\"/></m:ToFolderId><m:ItemIds>\
<t:ItemId Id=\"{id}\"/></m:ItemIds><m:ReturnNewItemIds>true</m:ReturnNewItemIds></m:MoveItem>"
    )
}

fn code(out: &str) -> &str {
    out.split("<m:ResponseCode>")
        .nth(1)
        .unwrap()
        .split('<')
        .next()
        .unwrap()
}

fn new_item_id(out: &str) -> String {
    out.split("<t:ItemId Id=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string()
}

async fn translate(
    app: &axum::Router,
    prefix: &str,
    ids: &[&str],
    from: &str,
    to: &str,
) -> (StatusCode, Value) {
    let body = json!({ "inputIds": ids, "sourceIdType": from, "targetIdType": to }).to_string();
    let (status, out) = send(
        app,
        "POST",
        &format!("/v1.0/{prefix}/translateExchangeIds"),
        "application/json",
        body,
    )
    .await;
    (status, serde_json::from_str(&out).unwrap_or(Value::Null))
}

#[tokio::test]
async fn translate_exchange_ids_is_per_input_and_account_scoped() {
    let h = handle();
    let app = app(&h);
    let (status, v) = translate(
        &app,
        "me",
        &["m-rich", "inbox", "ghost", "shared-inbox"],
        "restId",
        "ewsId",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let value = v["value"].as_array().unwrap();
    assert_eq!(value.len(), 4);
    assert_eq!(value[0]["targetId"], encode("m-rich"));
    // `inbox` is a primary mailbox (and a secondary email): it converts.
    assert_eq!(value[1]["targetId"], encode("inbox"));
    assert_eq!(value[2]["errorDetails"]["code"], "ErrorInvalidIdMalformed");
    assert!(value[2].get("targetId").is_none());
    // Another account's mailbox is not this mailbox's id.
    assert!(value[3].get("errorDetails").is_some());

    let shared = encode("shared-inbox");
    let (_, v) = translate(
        &app,
        "users/shared%40example.com",
        &[&shared],
        "ewsId",
        "restId",
    )
    .await;
    assert_eq!(v["value"][0]["targetId"], "shared-inbox");
    let (_, v) = translate(&app, "me", &[&shared], "ewsId", "restId").await;
    assert!(v["value"][0].get("errorDetails").is_some());

    let (status, _) = translate(&app, "me", &["m-rich"], "restId", "restImmutableEntryId").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Out of a mailbox into a public folder and back: the message survives
/// whole, its first placement's flags do not, and the mailbox side is a
/// real transition.
#[tokio::test]
async fn a_round_trip_through_a_public_folder_is_lossless() {
    let h = handle();
    let app = app(&h);
    let before_state = h
        .fixture
        .read()
        .unwrap()
        .state_for("account-primary")
        .to_string();

    let out = ews_op(&app, &move_body(&encode("m-rich"), "pf-mail")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let pub_id = new_item_id(&out);
    assert!(pub_id.starts_with("pubitem-"), "{pub_id}");
    {
        let f = h.fixture.read().unwrap();
        assert!(f.emails.iter().all(|e| e.id != "m-rich"));
        assert_ne!(f.state_for("account-primary"), before_state);
        let item = f.public_item(&pub_id).unwrap();
        assert_eq!(item.subject, "Rich message");
        assert!(item.is_read);
        assert_eq!(item.categories, vec!["Project".to_string()]);
        // The moved attachment id never collides with pi-1's `att-pub`.
        assert_eq!(item.attachments[0].blob_id, format!("{pub_id}.att-pub"));
    }
    let (status, _) = send(
        &app,
        "GET",
        "/v1.0/me/messages/m-rich",
        "application/json",
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let att = ews_op(
        &app,
        "<m:GetAttachment><m:AttachmentIds><t:AttachmentId Id=\"att-pub\"/></m:AttachmentIds></m:GetAttachment>",
    )
    .await;
    assert!(att.contains("public.txt"), "{att}");

    // Back into another mailbox folder.
    let out = ews_op(&app, &move_body(&pub_id, &encode("archive"))).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let rest = decode(&new_item_id(&out)).unwrap();
    let f = h.fixture.read().unwrap();
    assert!(f.public_item(&pub_id).is_none());
    let e = f.emails.iter().find(|e| e.id == rest).unwrap();
    assert_eq!(e.account_id, "account-primary");
    assert_eq!(e.mailbox_ids, vec!["archive".to_string()]);
    assert_eq!(e.cc[0].email, "carol@example.com");
    assert_eq!(e.message_id, vec!["<m-rich@example.com>".to_string()]);
    assert_eq!(e.body.html.as_deref(), Some("<p>HTML body.</p>"));
    assert_eq!(e.attachments[0].blob_id, "att-pub");
    // `$draft` and the owner reaction belonged to the old placement.
    assert_eq!(e.keywords, vec!["$seen".to_string(), "Project".to_string()]);
    assert_eq!(e.reaction_type, None);
    assert_eq!(e.reaction_count, None);
}

#[tokio::test]
async fn carried_attachments_reserve_their_blob_ids() {
    use saehrimnir::fixture::{ChangeOp, ChangeStep};
    use saehrimnir::routes;

    let h = handle();
    let (candidate, blob_id) = {
        let mut fix = h.fixture.write().unwrap();
        let candidate = fix.clone().mint_email_id();
        let blob_id = format!("blob-{candidate}-text");
        let email = fix.emails.iter_mut().find(|e| e.id == "m-rich").unwrap();
        email.attachments[0].blob_id.clone_from(&blob_id);
        let mut alias = email.clone();
        alias.id.clone_from(&candidate);
        alias.attachments.clear();
        fix.change_script.push(ChangeStep {
            id: "alias".to_string(),
            ops: vec![ChangeOp::EmailCreate(Box::new(alias))],
        });
        (candidate, blob_id)
    };
    let app = app(&h).merge(routes::router(routes::AppState::for_test(h.clone())));
    let out = ews_op(&app, &move_body(&encode("m-rich"), "pf-mail")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let pub_id = new_item_id(&out);

    let (status, out) = send(
        &app,
        "POST",
        "/test/fixture/step",
        "application/json",
        "{}".into(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["kind"],
        "blobIdConflict"
    );

    let out = ews_op(&app, &move_body(&pub_id, &encode("archive"))).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let rest = decode(&new_item_id(&out)).unwrap();
    assert_ne!(rest, candidate);
    let f = h.fixture.read().unwrap();
    let email = f.emails.iter().find(|e| e.id == rest).unwrap();
    assert_eq!(email.attachments[0].blob_id, blob_id);
}

/// An authored public item lands in another account's mailbox, built
/// from its projection.
#[tokio::test]
async fn an_authored_public_item_lands_in_the_destination_account() {
    let h = handle();
    let app = app(&h);
    let out = ews_op(&app, &move_body("pi-1", &encode("shared-inbox"))).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let rest = decode(&new_item_id(&out)).unwrap();
    let f = h.fixture.read().unwrap();
    let e = f.emails.iter().find(|e| e.id == rest).unwrap();
    assert_eq!(e.account_id, "account-shared");
    assert_eq!(e.subject.as_deref(), Some("Public notice"));
    assert_eq!(e.keywords, vec!["$seen".to_string(), "Blue".to_string()]);
    assert_eq!(e.attachments[0].blob_id, format!("{rest}.att-pub"));
    assert!(f.public_item("pi-1").is_none());
}

/// Each refusal changes nothing.
#[tokio::test]
async fn mixed_moves_refuse_without_changing_anything() {
    let h = handle();
    let app = app(&h);
    let snapshot = || {
        let f = h.fixture.read().unwrap();
        (f.public_items.clone(), f.emails.clone())
    };
    let start = snapshot();
    // A `$` category would become a system keyword.
    let out = ews_op(&app, &move_body("pi-sys", &encode("inbox"))).await;
    assert_eq!(code(&out), "ErrorInvalidOperation", "{out}");
    // No Delete on the public source.
    let out = ews_op(&app, &move_body("pi-ro", &encode("inbox"))).await;
    assert_eq!(code(&out), "ErrorAccessDenied", "{out}");
    // No CreateContents on the public destination.
    let out = ews_op(&app, &move_body(&encode("m-rich"), "pf-ro")).await;
    assert_eq!(code(&out), "ErrorAccessDenied", "{out}");
    // Mailbox to mailbox is Graph's job.
    let out = ews_op(&app, &move_body(&encode("m-rich"), &encode("archive"))).await;
    assert_eq!(code(&out), "ErrorInvalidOperation", "{out}");
    // An unconverted REST folder id names nothing on the EWS side.
    let out = ews_op(&app, &move_body("pi-1", "archive")).await;
    assert_eq!(code(&out), "ErrorFolderNotFound", "{out}");
    assert_eq!(snapshot(), start);
}

fn soap_ask(mailbox: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" \
xmlns:a=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\"><soap:Body>\
<a:GetUserSettingsRequestMessage><a:Request><a:Users><a:User><a:Mailbox>{mailbox}</a:Mailbox>\
</a:User></a:Users><a:RequestedSettings><a:Setting>AutoDiscoverSMTPAddress</a:Setting>\
</a:RequestedSettings></a:Request></a:GetUserSettingsRequestMessage></soap:Body></soap:Envelope>"
    )
}

fn pox_ask(mailbox: &str) -> String {
    format!(
        "<Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\">\
<Request><EMailAddress>{mailbox}</EMailAddress><AcceptableResponseSchema>\
http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a\
</AcceptableResponseSchema></Request></Autodiscover>"
    )
}

/// The redirect chain: address redirect, URL redirect for the new address,
/// settings at the redirect target.
#[tokio::test]
async fn autodiscover_redirect_chain_reaches_settings() {
    let h = handle();
    let app = ews::router(ews::AppState::for_test(h));
    let ad = |path: &'static str, body: String| {
        let app = app.clone();
        async move { send(&app, "POST", path, "text/xml; charset=utf-8", body).await }
    };
    let (s, out) = ad(
        "/autodiscover/autodiscover.svc",
        soap_ask("Replica@Example.com"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        out.contains("<a:ErrorCode>RedirectAddress</a:ErrorCode>"),
        "{out}"
    );
    assert!(
        out.contains("<a:RedirectTarget>replica@tenant.example.com</a:RedirectTarget>"),
        "{out}"
    );
    assert!(
        out.contains("<a:ErrorCode>NoError</a:ErrorCode><a:ErrorMessage/><a:UserResponses>"),
        "{out}"
    );

    let (_, out) = ad(
        "/Autodiscover/Autodiscover.svc",
        soap_ask("replica@tenant.example.com"),
    )
    .await;
    assert!(
        out.contains("<a:ErrorCode>RedirectUrl</a:ErrorCode>"),
        "{out}"
    );
    assert!(
        out.contains("<a:RedirectTarget>http://127.0.0.1:0/autodiscover/tenant/autodiscover.svc</a:RedirectTarget>"),
        "{out}"
    );

    // At the target the same mailbox gets settings, not another hop.
    let (s, out) = ad(
        "/autodiscover/tenant/autodiscover.svc",
        soap_ask("replica@tenant.example.com"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(out.contains("<a:Name>ExternalEwsUrl</a:Name>"), "{out}");
    assert!(!out.contains("RedirectUrl"), "{out}");

    // POX: redirectUrl, then settings at the target.
    let (_, out) = ad("/autodiscover/autodiscover.xml", pox_ask("pox@example.com")).await;
    assert!(out.contains("<Action>redirectUrl</Action>"), "{out}");
    assert!(
        out.contains(
            "<RedirectUrl>http://127.0.0.1:0/autodiscover/tenant/autodiscover.xml</RedirectUrl>"
        ),
        "{out}"
    );
    let (s, out) = ad(
        "/autodiscover/tenant/autodiscover.xml",
        pox_ask("pox@example.com"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(out.contains("<Action>settings</Action>"), "{out}");

    // Serve the redirect loop as staged.
    let (_, out) = ad(
        "/autodiscover/autodiscover.svc",
        soap_ask("loop-a@example.com"),
    )
    .await;
    assert!(
        out.contains("<a:RedirectTarget>loop-b@example.com</a:RedirectTarget>"),
        "{out}"
    );
    let (_, out) = ad(
        "/autodiscover/autodiscover.svc",
        soap_ask("loop-b@example.com"),
    )
    .await;
    assert!(
        out.contains("<a:RedirectTarget>loop-a@example.com</a:RedirectTarget>"),
        "{out}"
    );

    // Unnamed paths are not served; a body selecting no dialect falls
    // back to the path's.
    let (s, _) = ad(
        "/autodiscover/other/autodiscover.svc",
        soap_ask("x@example.com"),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, out) = ad(
        "/autodiscover/tenant/autodiscover.xml",
        "<Wrong/>".to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(out.contains("<ErrorCode>600</ErrorCode>"), "{out}");
}
