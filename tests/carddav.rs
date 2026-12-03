#![allow(clippy::unwrap_used)]

//! CardDAV relocation and identity tests, driven via
//! `tower::ServiceExt::oneshot` against `fixtures/graph-contacts-small.toml`
//! (`contact-001` in `cf-default`, `contact-100` in `cf-vendors`).
//! Pins that a card moves between address books by `MOVE` as one record,
//! and that a PUT can never make a second live record under one id.

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use tower::ServiceExt;

use saehrimnir::{carddav, fixture};

fn shared_router() -> (axum::Router, saehrimnir::shared::FixtureHandle) {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    let handle = saehrimnir::shared::handle(fix);
    (router(&handle), handle)
}

fn router(handle: &saehrimnir::shared::FixtureHandle) -> axum::Router {
    carddav::router(carddav::AppState {
        shared: saehrimnir::shared::SharedHandles::for_test(std::sync::Arc::clone(handle)),
    })
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> StatusCode {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8080");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    app.clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
        .status()
}

fn vcard(uid: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:Someone\r\nEND:VCARD\r\n")
}

#[tokio::test]
async fn principal_discovery_reports_the_requested_accounts_name() {
    let fix = fixture::load(std::path::Path::new("fixtures/multi-account-small.toml")).unwrap();
    let app = router(&saehrimnir::shared::handle(fix));
    let props = r#"<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
        <D:prop><D:displayname/><C:addressbook-home-set/></D:prop>
    </D:propfind>"#;

    for (id, name) in [
        ("account-primary", "primary@example.com"),
        ("account-secondary", "secondary@example.com"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PROPFIND")
                    .uri(format!("/principals/{id}/"))
                    .header("Depth", "0")
                    .body(Body::from(props))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::MULTI_STATUS);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert!(body.contains(&format!("<D:displayname>{name}</D:displayname>")));
        assert!(body.contains(&format!(
            "<C:addressbook-home-set><D:href>/addressbooks/{id}/</D:href></C:addressbook-home-set>"
        )));
    }
}

#[tokio::test]
async fn conditional_card_writes_require_strong_tags() {
    let (app, handle) = shared_router();
    let initial_state = handle.read().unwrap().state_for("account-1").to_string();
    let src = "/addressbooks/account-1/cf-default/contact-001.vcf";
    let dst = "/addressbooks/account-1/cf-vendors/contact-001.vcf";
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(src).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = resp.headers().get(header::ETAG).unwrap().to_str().unwrap();
    let weak = format!("W/{etag}");
    let card = vcard("contact-001");

    for (method, body) in [("PUT", card.as_str()), ("DELETE", ""), ("MOVE", "")] {
        let status = call(
            &app,
            method,
            src,
            &[("If-Match", weak.as_str()), ("Destination", dst)],
            body,
        )
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{method}");
    }
    assert_eq!(handle.read().unwrap().state_for("account-1"), initial_state);

    let mixed = format!("{weak}, {etag}");
    assert_eq!(
        call(
            &app,
            "MOVE",
            src,
            &[("If-Match", mixed.as_str()), ("Destination", dst)],
            "",
        )
        .await,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn move_relocates_a_card_between_address_books() {
    let (app, handle) = shared_router();
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    let src = "/addressbooks/account-1/cf-default/contact-001.vcf";
    let dst = "/addressbooks/account-1/cf-vendors/contact-001.vcf";
    let status = call(
        &app,
        "MOVE",
        src,
        &[
            (
                "Destination",
                "http://127.0.0.1:8080/addressbooks/account-1/cf-vendors/contact-001.vcf",
            ),
            ("Overwrite", "F"),
        ],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(call(&app, "GET", src, &[], "").await, StatusCode::NOT_FOUND);
    assert_eq!(call(&app, "GET", dst, &[], "").await, StatusCode::OK);
    let f = handle.read().unwrap();
    assert_eq!(
        f.contacts.iter().filter(|c| c.id == "contact-001").count(),
        1
    );
    let any = f.contact_delta_since_any(&s0, "account-1").unwrap();
    assert_eq!(any.updated, vec!["contact-001"]);
    assert!(any.created.is_empty() && any.destroyed.is_empty());
    assert_eq!(
        f.contact_delta_since(&s0, "cf-default").unwrap().destroyed,
        vec!["contact-001"]
    );
    assert_eq!(
        f.contact_delta_since(&s0, "cf-vendors").unwrap().created,
        vec!["contact-001"]
    );
}

#[tokio::test]
async fn move_refusals_leave_the_card_in_place() {
    let (app, handle) = shared_router();
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    let src = "/addressbooks/account-1/cf-default/contact-001.vcf";
    let cases: &[(&str, StatusCode)] = &[
        (
            "http://elsewhere:9/addressbooks/account-1/cf-vendors/contact-001.vcf",
            StatusCode::BAD_GATEWAY,
        ),
        (
            "/addressbooks/account-1/cf-vendors/renamed.vcf",
            StatusCode::FORBIDDEN,
        ),
        (src, StatusCode::FORBIDDEN),
        (
            "/addressbooks/account-1/cf-missing/contact-001.vcf",
            StatusCode::CONFLICT,
        ),
    ];
    for (dest, want) in cases {
        assert_eq!(
            call(&app, "MOVE", src, &[("Destination", dest)], "").await,
            *want,
            "{dest}"
        );
    }
    assert_eq!(handle.read().unwrap().state_for("account-1"), s0);
}

/// A percent-encoded Destination resolves like the plain one, as on the
/// CalDAV listener.
#[tokio::test]
async fn move_destination_is_percent_decoded() {
    let (app, _handle) = shared_router();
    let status = call(
        &app,
        "MOVE",
        "/addressbooks/account-1/cf-default/contact-001.vcf",
        &[(
            "Destination",
            "/addressbooks/account-1/cf%2Dvendors/contact%2D001.vcf",
        )],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn put_of_an_id_live_in_another_address_book_is_refused() {
    let (app, handle) = shared_router();
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    let other = "/addressbooks/account-1/cf-vendors/contact-001.vcf";
    assert_eq!(
        call(&app, "PUT", other, &[], &vcard("contact-001")).await,
        StatusCode::CONFLICT
    );
    let f = handle.read().unwrap();
    assert_eq!(
        f.contacts.iter().filter(|c| c.id == "contact-001").count(),
        1
    );
    assert_eq!(f.state_for("account-1"), s0);
}

/// The resource name is the contact id, so a body UID naming another is
/// refused rather than silently rewritten.
#[tokio::test]
async fn put_with_body_uid_mismatch_returns_400() {
    let (app, _handle) = shared_router();
    let href = "/addressbooks/account-1/cf-default/contact-new.vcf";
    assert_eq!(
        call(&app, "PUT", href, &[], &vcard("someone-else")).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, "PUT", href, &[], &vcard("contact-new")).await,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn unmodelled_verb_answers_405_with_allow() {
    let (app, _handle) = shared_router();
    assert_eq!(
        call(
            &app,
            "COPY",
            "/addressbooks/account-1/cf-default/contact-001.vcf",
            &[],
            ""
        )
        .await,
        StatusCode::METHOD_NOT_ALLOWED
    );
}
