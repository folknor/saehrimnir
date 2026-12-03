#![allow(clippy::unwrap_used)]

//! CardDAV relocation and identity tests, driven via
//! `tower::ServiceExt::oneshot` against `fixtures/graph-contacts-small.toml`
//! (`contact-001` in `cf-default`, `contact-100` in `cf-vendors`).
//! Pins that a card moves between address books by `MOVE` as one record,
//! and that a PUT can never make a second live record under one id.
//! Also the vCard store-or-refuse contract (labels, preference,
//! organizations, addresses, photos) and that ETag / CTag never repeat.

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

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Option<String>, String) {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let etag = resp
        .headers()
        .get(header::ETAG)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, etag, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn ctag(app: &axum::Router, book: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PROPFIND")
                .uri(format!("/addressbooks/account-1/{book}/"))
                .header("Depth", "0")
                .body(Body::from(
                    r#"<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/"><D:prop><CS:getctag/></D:prop></D:propfind>"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = std::str::from_utf8(&bytes).unwrap();
    let start = body.find("<CS:getctag>").expect("ctag served") + "<CS:getctag>".len();
    let end = body[start..].find('<').unwrap();
    body[start..start + end].to_string()
}

const C1: &str = "/addressbooks/account-1/cf-default/contact-001.vcf";

/// What bifrost writes into a 3.0 card (repeated TYPE params, `TYPE=PREF`,
/// a `;`-structured ORG, a title-only organization under a group, a
/// two-line street, an inline photo) is stored and served back in the
/// mock's own shape.
#[tokio::test]
async fn put_stores_labels_preference_organizations_addresses_and_photo() {
    let (app, handle) = shared_router();
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:Alice Anderson\r\n\
        EMAIL;TYPE=INTERNET;TYPE=work;TYPE=PREF:alice@example.com\r\n\
        EMAIL;TYPE=home:alice.anderson@example.org\r\n\
        TEL;TYPE=cell;PREF=1:+1 555\r\n\
        ORG:Acme;Research\r\nTITLE:Chemist\r\nstandalone.TITLE:Author\r\n\
        ADR;TYPE=home;TYPE=PREF:;;1 Main St\\nFlat 2;Springfield;IL;62701;US\r\n\
        PHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgoAAQ==\r\nEND:VCARD\r\n";
    assert_eq!(
        call(&app, "PUT", C1, &[], card).await,
        StatusCode::NO_CONTENT
    );
    {
        let f = handle.read().unwrap();
        let c = f.contacts.iter().find(|c| c.id == "contact-001").unwrap();
        assert_eq!(c.emails[0].label.as_deref(), Some("work"));
        assert!(c.emails[0].primary);
        // The Graph display name vCard cannot carry is kept by address.
        assert_eq!(c.emails[0].name.as_deref(), Some("Alice Anderson"));
        assert_eq!(c.emails[1].label.as_deref(), Some("home"));
        assert!(!c.emails[1].primary);
        assert_eq!(c.phones[0].kind.as_deref(), Some("cell"));
        assert!(c.phones[0].primary);
        assert_eq!(c.organizations.len(), 2);
        assert_eq!(c.organizations[0].name.as_deref(), Some("Acme"));
        assert_eq!(c.organizations[0].department.as_deref(), Some("Research"));
        assert_eq!(c.organizations[0].title.as_deref(), Some("Chemist"));
        assert_eq!(c.organizations[1].name, None);
        assert_eq!(c.organizations[1].title.as_deref(), Some("Author"));
        assert_eq!(c.addresses[0].street.as_deref(), Some("1 Main St\nFlat 2"));
        assert_eq!(c.addresses[0].postal_code.as_deref(), Some("62701"));
        assert!(c.addresses[0].primary);
        assert!(matches!(
            &c.photo,
            Some(fixture::ContactPhoto::Inline { media_type, .. }) if media_type == "image/png"
        ));
    }
    let (status, _, body) = get(&app, C1).await;
    assert_eq!(status, StatusCode::OK);
    for line in [
        "EMAIL;TYPE=work,PREF:alice@example.com\r\n",
        "EMAIL;TYPE=home:alice.anderson@example.org\r\n",
        "TEL;TYPE=cell,PREF:+1 555\r\n",
        "item1.ORG:Acme;Research\r\n",
        "item1.TITLE:Chemist\r\n",
        "item2.TITLE:Author\r\n",
        "ADR;TYPE=home,PREF:;;1 Main St\\nFlat 2;Springfield;IL;62701;US\r\n",
        "PHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgoAAQ==\r\n",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body}");
    }

    // The card is a full representation: a PUT without PHOTO clears it.
    assert_eq!(
        call(&app, "PUT", C1, &[], &vcard("contact-001")).await,
        StatusCode::NO_CONTENT
    );
    let f = handle.read().unwrap();
    let c = f.contacts.iter().find(|c| c.id == "contact-001").unwrap();
    assert!(c.photo.is_none() && c.organizations.is_empty() && c.emails.is_empty());
}

#[tokio::test]
async fn put_serves_and_parses_a_photo_uri() {
    let (app, handle) = shared_router();
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:A\r\n\
        PHOTO;VALUE=URI:https://example.test/a.jpg\r\nEND:VCARD\r\n";
    assert_eq!(
        call(&app, "PUT", C1, &[], card).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        handle
            .read()
            .unwrap()
            .contacts
            .iter()
            .find(|c| c.id == "contact-001")
            .unwrap()
            .photo,
        Some(fixture::ContactPhoto::Uri(
            "https://example.test/a.jpg".into()
        ))
    );
    let (_, _, body) = get(&app, C1).await;
    assert!(
        body.contains("PHOTO;VALUE=uri:https://example.test/a.jpg\r\n"),
        "{body}"
    );
}

/// Formatted-only addresses are never served and survive a PUT; a
/// structured address keeps its `formatted` text only while its parts
/// are unchanged.
#[tokio::test]
async fn put_preserves_what_vcard_cannot_carry_on_addresses() {
    let (app, handle) = shared_router();
    {
        let mut f = handle.write().unwrap();
        let c = f
            .contacts
            .iter_mut()
            .find(|c| c.id == "contact-001")
            .unwrap();
        c.addresses = vec![
            fixture::ContactAddress {
                formatted: Some("Somewhere, vaguely".into()),
                ..Default::default()
            },
            fixture::ContactAddress {
                formatted: Some("1 Main St, Town".into()),
                street: Some("1 Main St".into()),
                locality: Some("Town".into()),
                ..Default::default()
            },
            fixture::ContactAddress {
                formatted: Some("2 Old Rd".into()),
                street: Some("2 Old Rd".into()),
                ..Default::default()
            },
        ];
    }
    let (_, _, body) = get(&app, C1).await;
    assert!(!body.contains("vaguely"), "{body}");
    assert!(body.contains("ADR:;;1 Main St;Town;;;\r\n"), "{body}");

    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:A\r\n\
        ADR;TYPE=work:;;1 Main St;Town;;;\r\nADR:;;3 New Rd;;;;\r\nEND:VCARD\r\n";
    assert_eq!(
        call(&app, "PUT", C1, &[], card).await,
        StatusCode::NO_CONTENT
    );
    let f = handle.read().unwrap();
    let a = &f
        .contacts
        .iter()
        .find(|c| c.id == "contact-001")
        .unwrap()
        .addresses;
    assert_eq!(a.len(), 3);
    assert_eq!(a[0].formatted.as_deref(), Some("1 Main St, Town"));
    assert_eq!(a[0].label.as_deref(), Some("work"));
    assert_eq!(a[1].street.as_deref(), Some("3 New Rd"));
    assert_eq!(a[1].formatted, None);
    assert!(a[2].is_formatted_only());
    assert_eq!(a[2].formatted.as_deref(), Some("Somewhere, vaguely"));
}

#[tokio::test]
async fn put_refuses_values_the_model_cannot_store() {
    let (app, handle) = shared_router();
    let s0 = handle.read().unwrap().state_for("account-1").to_string();
    for line in [
        "ADR:PO Box 1;;1 Main St;;;;",
        "ADR:;Suite 5;1 Main St;;;;",
        "ORG:Acme;Lab;Bench",
        "EMAIL;PREF=2:a@example.test",
        "EMAIL;TYPE=PREF:a@example.test\r\nEMAIL;PREF=1:b@example.test",
        "PHOTO;ENCODING=b;TYPE=JPEG:not*base64",
        "PHOTO;VALUE=uri:data:image/png;base64,***",
    ] {
        let card = format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:A\r\n{line}\r\nEND:VCARD\r\n"
        );
        assert_eq!(
            call(&app, "PUT", C1, &[], &card).await,
            StatusCode::BAD_REQUEST,
            "{line}"
        );
    }
    assert_eq!(handle.read().unwrap().state_for("account-1"), s0);
}

/// A stored formatted-only primary address is kept across a PUT, so a
/// card that also marks a structured address preferred would leave two
/// primaries: refused rather than silently demoting either.
#[tokio::test]
async fn put_refuses_a_merge_with_two_preferred_addresses() {
    let (app, handle) = shared_router();
    handle
        .write()
        .unwrap()
        .contacts
        .iter_mut()
        .find(|c| c.id == "contact-001")
        .unwrap()
        .addresses = vec![fixture::ContactAddress {
        formatted: Some("Elsewhere".into()),
        primary: true,
        ..Default::default()
    }];
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:A\r\n\
        ADR;TYPE=PREF:;;1 Main St;;;;\r\nEND:VCARD\r\n";
    assert_eq!(
        call(&app, "PUT", C1, &[], card).await,
        StatusCode::BAD_REQUEST
    );
}

/// ETag and CTag come from durable touch counters, so they never return
/// to an earlier value - not after the change log has evicted every
/// transition that touched the record (the ring holds 256), and not
/// across a fixture reset, which rewinds the state token itself.
#[tokio::test]
async fn etag_and_ctag_never_repeat_across_eviction_and_reset() {
    let (app, handle) = shared_router();
    let baseline = handle.read().unwrap().clone();
    let c100 = "/addressbooks/account-1/cf-vendors/contact-100.vcf";
    let mut etags = std::collections::HashSet::new();
    let mut ctags = std::collections::HashSet::new();
    let (_, e1, _) = get(&app, C1).await;
    etags.insert(e1.clone().unwrap());
    ctags.insert(ctag(&app, "cf-default").await);
    ctags.insert(ctag(&app, "cf-vendors").await);

    for i in 0..300 {
        let card = format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-100\r\nFN:Vendor {i}\r\nEND:VCARD\r\n"
        );
        assert_eq!(
            call(&app, "PUT", c100, &[], &card).await,
            StatusCode::NO_CONTENT
        );
        let (_, e, _) = get(&app, c100).await;
        assert!(etags.insert(e.unwrap()), "contact-100 etag repeated at {i}");
        assert!(
            ctags.insert(ctag(&app, "cf-vendors").await),
            "cf-vendors ctag repeated at {i}"
        );
    }
    // contact-001's last touch is long evicted; its tags are unmoved.
    assert_eq!(get(&app, C1).await.1, e1);
    let default_ctag = ctag(&app, "cf-default").await;
    assert!(!ctags.insert(default_ctag.clone()));

    // A write to it after eviction moves both to values never seen.
    assert_eq!(
        call(&app, "PUT", C1, &[], &vcard("contact-001")).await,
        StatusCode::NO_CONTENT
    );
    let c1_written = get(&app, C1).await.1.unwrap();
    assert!(etags.insert(c1_written.clone()));
    let default_written = ctag(&app, "cf-default").await;
    assert!(ctags.insert(default_written.clone()));

    // Evict that write from the ring: the card's bytes differ from load,
    // so its tags must hold the written values, not fall back to the
    // load-time ones (what a ring-derived tag did).
    for i in 0..300 {
        let card = format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-100\r\nFN:Again {i}\r\nEND:VCARD\r\n"
        );
        assert_eq!(
            call(&app, "PUT", c100, &[], &card).await,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(get(&app, C1).await.1.unwrap(), c1_written);
    assert_ne!(Some(c1_written), e1);
    assert_eq!(ctag(&app, "cf-default").await, default_written);

    // Reset, the way `POST /test/fixture/reset` rewinds: baseline image,
    // epoch moved. Every tag moves too, to a value never served.
    {
        let mut f = handle.write().unwrap();
        let epoch = f.reset_epoch + 1;
        *f = baseline;
        f.reset_epoch = epoch;
    }
    // A tag names no resource (it is only compared with the same
    // resource's), so two cards untouched since the reset share one:
    // judge each against its own history.
    let c1_after = get(&app, C1).await.1.unwrap();
    assert!(etags.insert(c1_after.clone()));
    let c100_after = get(&app, c100).await.1.unwrap();
    assert_eq!(c100_after, c1_after);
    let default_after = ctag(&app, "cf-default").await;
    assert!(ctags.insert(default_after.clone()));
    assert_eq!(ctag(&app, "cf-vendors").await, default_after);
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
