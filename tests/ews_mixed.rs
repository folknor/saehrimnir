#![allow(clippy::unwrap_used)]

//! EWS `MoveItem` between the public tree and a mailbox, Graph
//! `translateExchangeIds`, and staged Autodiscover redirects, against
//! `fixtures/ews-mixed-moves.toml`. Request bodies are spelled the way
//! a client builds them.
//!
//! Covers per-input `translateExchangeIds` verdicts and account scope (a
//! mailbox and a message sharing a REST id), queued move handles across
//! Graph moves and a draft edit, stale item refusals, the lossless round trip of
//! a mailbox message through a public folder and back (Cc, Message-ID,
//! HTML body and attachment kept; `$draft` and the owner reaction
//! dropped; attachment ids re-minted), an authored public item landing
//! in another account, the refusals that change nothing, and the staged
//! Autodiscover redirect chain (SOAP address then URL redirect then
//! settings at the target, POX, a loop, unserved paths).

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};

use saehrimnir::ews;
use saehrimnir::graph::exchange_ids::{decode, encode};
use saehrimnir::shared::SharedHandles;

fn handle() -> SharedHandles {
    SharedHandles::for_test(
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap(),
    )
}

/// Graph with EWS co-mounted, as `main.rs` serves it.
fn app(h: &SharedHandles) -> saehrimnir::web::Router {
    saehrimnir::graph::router(saehrimnir::graph::AppState::for_test(h.clone()))
        .merge(ews::router(ews::AppState::for_test(h.clone())))
}

async fn send(
    app: &saehrimnir::web::Router,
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
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn ews_op(app: &saehrimnir::web::Router, inner: &str) -> String {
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
    app: &saehrimnir::web::Router,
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

async fn move_rich(app: &saehrimnir::web::Router, folder: &str) {
    let (status, out) = send(
        app,
        "POST",
        "/v1.0/me/messages/m-rich/move",
        "application/json",
        json!({"destinationId": folder}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["id"], "m-rich");
}

async fn rich_handle(app: &saehrimnir::web::Router) -> String {
    let (_, v) = translate(app, "me", &["m-rich"], "restId", "ewsId").await;
    v["value"][0]["targetId"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn queued_moves_keep_each_handle_through_draft_replacement_and_deletion() {
    let h = handle();
    let app = app(&h);
    // The fixture starts with two memberships. Narrowing to one is
    // not a single-folder move.
    move_rich(&app, "inbox").await;
    let first = rich_handle(&app).await;
    assert_eq!(first, encode("m-rich"));
    let sub = ews_op(
        &app,
        r#"<m:Subscribe><m:StreamingSubscriptionRequest SubscribeToAllFolders="true">
<t:EventTypes><t:EventType>MovedEvent</t:EventType><t:EventType>ModifiedEvent</t:EventType>
<t:EventType>DeletedEvent</t:EventType></t:EventTypes>
</m:StreamingSubscriptionRequest></m:Subscribe>"#,
    )
    .await;
    let sub_id = ews::xml::element_text(&sub, "SubscriptionId").unwrap();

    move_rich(&app, "archive").await;
    let second = rich_handle(&app).await;
    assert_ne!(first, second);
    let (status, out) = send(
        &app,
        "PATCH",
        "/v1.0/me/messages/m-rich",
        "application/json",
        json!({"subject": "Edited draft"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(rich_handle(&app).await, second);
    move_rich(&app, "inbox").await;
    let third = rich_handle(&app).await;
    assert_ne!(third, first);
    assert_ne!(third, second);

    let future = format!("{first}.3");
    let malformed = format!("{first}.02");
    let (_, v) = translate(
        &app,
        "me",
        &[&first, &second, &future, &malformed, &third],
        "ewsId",
        "restId",
    )
    .await;
    for i in 0..4 {
        assert_eq!(
            v["value"][i]["errorDetails"]["code"],
            "ErrorInvalidIdMalformed"
        );
    }
    assert_eq!(v["value"][4]["targetId"], "m-rich");
    let (_, v) = translate(
        &app,
        "users/shared%40example.com",
        &[&third],
        "ewsId",
        "restId",
    )
    .await;
    assert!(v["value"][0].get("errorDetails").is_some());
    for stale in [&first, &second, &future, &malformed] {
        let out = ews_op(&app, &move_body(stale, "pf-mail")).await;
        assert_eq!(code(&out), "ErrorItemNotFound", "{out}");
    }
    let out = ews_op(&app, &move_body(&third, "pf-mail")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    assert_eq!(
        h.fixture
            .read()
            .unwrap()
            .public_item(&new_item_id(&out))
            .unwrap()
            .subject,
        "Edited draft"
    );

    // Drain after the mailbox item is gone. Each event must keep the
    // handle that was current at its own transition.
    let poll = format!(
        "<m:GetStreamingEvents><m:SubscriptionIds><t:SubscriptionId>{sub_id}</t:SubscriptionId></m:SubscriptionIds></m:GetStreamingEvents>"
    );
    let out = ews_op(&app, &poll).await;
    assert_eq!(
        ews::xml::all_element_attr(&out, "OldItemId", "Id"),
        [first.as_str(), second.as_str()]
    );
    assert_eq!(
        ews::xml::all_element_attr(&out, "ItemId", "Id"),
        [
            second.as_str(),
            second.as_str(),
            third.as_str(),
            third.as_str()
        ]
    );
}

#[tokio::test]
async fn stable_move_ids_keep_graph_translation_in_sync_with_ews() {
    let mut fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap();
    fixture.quirks.ews.stable_move_ids = true;
    let app = app(&SharedHandles::for_test(fixture));
    let base = encode("m-rich");
    for folder in ["archive", "inbox"] {
        move_rich(&app, folder).await;
        assert_eq!(rich_handle(&app).await, base);
        let (_, v) = translate(
            &app,
            "me",
            &[&base, &format!("{base}.1")],
            "ewsId",
            "restId",
        )
        .await;
        assert_eq!(v["value"][0]["targetId"], "m-rich");
        assert!(v["value"][1].get("errorDetails").is_some());
    }
}

#[tokio::test]
async fn moves_without_subscribers_replay_after_reset() {
    let h = handle();
    let app = app(&h);
    let admin = saehrimnir::routes::router(saehrimnir::routes::AppState::for_test(h));
    let base = encode("m-rich");
    move_rich(&app, "inbox").await;
    move_rich(&app, "archive").await;
    let moved = rich_handle(&app).await;
    assert_ne!(moved, base);
    move_rich(&app, "archive").await;
    let (status, _) = send(
        &app,
        "POST",
        "/v1.0/me/messages/m-rich/move",
        "application/json",
        json!({"destinationId": "shared-inbox"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rich_handle(&app).await, moved);
    let (status, _) = send(
        &admin,
        "POST",
        "/test/fixture/reset",
        "application/json",
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(rich_handle(&app).await, base);
    let (_, v) = translate(&app, "me", &[&moved], "ewsId", "restId").await;
    assert!(v["value"][0].get("errorDetails").is_some());
    move_rich(&app, "inbox").await;
    move_rich(&app, "archive").await;
    assert_eq!(rich_handle(&app).await, moved);
}

#[tokio::test]
async fn a_move_retires_only_the_item_when_a_folder_shares_its_id() {
    let mut fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap();
    fixture.mailboxes.push(saehrimnir::fixture::Mailbox {
        id: "m-rich".into(),
        name: "Same id".into(),
        role: None,
        ..fixture.mailboxes[0].clone()
    });
    fixture.observe_all();
    let app = app(&SharedHandles::for_test(fixture));
    move_rich(&app, "inbox").await;
    let folder = rich_handle(&app).await;
    move_rich(&app, "archive").await;
    let item = rich_handle(&app).await;
    assert_ne!(item, folder);
    let (_, v) = translate(&app, "me", &[&folder, &item], "ewsId", "restId").await;
    assert_eq!(v["value"][0]["targetId"], "m-rich");
    assert_eq!(v["value"][1]["targetId"], "m-rich");

    let out = ews_op(&app, &move_body(&folder, "pf-mail")).await;
    assert_eq!(code(&out), "ErrorItemNotFound", "{out}");
    let out = ews_op(&app, &move_body("pi-1", &item)).await;
    assert_eq!(code(&out), "ErrorFolderNotFound", "{out}");
    let out = ews_op(&app, &move_body("pi-1", &folder)).await;
    assert_eq!(code(&out), "NoError", "{out}");
}

#[tokio::test]
async fn mailbox_to_public_preserves_mixed_case_system_flags() {
    let mut fixture =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap();
    let i = fixture
        .graph_email_index("account-primary", "m-rich")
        .unwrap();
    fixture.emails[i].keywords = vec!["$Seen".into(), "$FLAGGED".into(), "Red".into()];
    let h = SharedHandles::for_test(fixture);
    let out = ews_op(&app(&h), &move_body(&encode("m-rich"), "pf-mail")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let f = h.fixture.read().unwrap();
    let item = f.public_item(&new_item_id(&out)).unwrap();
    assert!(item.is_read);
    assert!(item.flagged);
    assert_eq!(item.categories, ["Red"]);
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
async fn carried_attachment_bytes_only_conflict_in_the_destination_account() {
    let mut fix =
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap();
    let rich = fix.emails.iter().find(|e| e.id == "m-rich").unwrap();
    let original = rich.attachments[0].clone();
    let shared = fix.emails.iter_mut().find(|e| e.id == "inbox").unwrap();
    let mut other = original.clone();
    other.data[0] ^= 1;
    shared.attachments.push(other);
    shared.has_attachment = true;
    let h = SharedHandles::for_test(fix);
    let app = app(&h);

    let out = ews_op(&app, &move_body(&encode("m-rich"), "pf-mail")).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let public = new_item_id(&out);
    let out = ews_op(&app, &move_body(&public, &encode("shared-inbox"))).await;
    assert_eq!(code(&out), "ErrorInvalidOperation", "{out}");
    let out = ews_op(&app, &move_body(&public, &encode("archive"))).await;
    assert_eq!(code(&out), "NoError", "{out}");
    let restored = decode(&new_item_id(&out)).unwrap();
    let fix = h.fixture.read().unwrap();
    let email = fix.emails.iter().find(|e| e.id == restored).unwrap();
    assert_eq!(email.attachments[0].blob_id, original.blob_id);
    assert_eq!(email.attachments[0].data, original.data);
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
