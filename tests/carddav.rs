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

use saehrimnir::shared::SharedHandles;
use saehrimnir::{carddav, fixture};

fn shared_router() -> (axum::Router, SharedHandles) {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    let handle = SharedHandles::for_test(fix);
    (router(&handle), handle)
}

fn router(handle: &SharedHandles) -> axum::Router {
    carddav::router(carddav::AppState {
        shared: handle.clone(),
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
    let app = router(&SharedHandles::for_test(fix));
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
    let initial_state = handle
        .fixture
        .read()
        .unwrap()
        .state_for("account-1")
        .to_string();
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
        for rejected in [weak.as_str(), r#""*""#, etag.trim_matches('"')] {
            let status = call(
                &app,
                method,
                src,
                &[("If-Match", rejected), ("Destination", dst)],
                body,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::PRECONDITION_FAILED,
                "{method}: {rejected}"
            );
        }
    }
    assert_eq!(
        handle.fixture.read().unwrap().state_for("account-1"),
        initial_state
    );

    assert_eq!(
        call(
            &app,
            "MOVE",
            src,
            &[
                ("If-Match", &weak),
                ("If-Match", etag),
                ("Destination", dst)
            ],
            "",
        )
        .await,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn move_relocates_a_card_between_address_books() {
    let (app, handle) = shared_router();
    let s0 = handle
        .fixture
        .read()
        .unwrap()
        .state_for("account-1")
        .to_string();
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
    let f = handle.fixture.read().unwrap();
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
    let s0 = handle
        .fixture
        .read()
        .unwrap()
        .state_for("account-1")
        .to_string();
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
    assert_eq!(handle.fixture.read().unwrap().state_for("account-1"), s0);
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
    let s0 = handle
        .fixture
        .read()
        .unwrap()
        .state_for("account-1")
        .to_string();
    let other = "/addressbooks/account-1/cf-vendors/contact-001.vcf";
    assert_eq!(
        call(&app, "PUT", other, &[], &vcard("contact-001")).await,
        StatusCode::CONFLICT
    );
    let f = handle.fixture.read().unwrap();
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

#[tokio::test]
async fn uppercase_fixture_photo_uses_binary_vcard_form() {
    let fix = fixture::load(std::path::Path::new(
        "fixtures/jmap-contacts-sparse-patch.toml",
    ))
    .unwrap();
    let app = router(&SharedHandles::for_test(fix));
    let (status, _, body) = get(
        &app,
        "/addressbooks/account-1/cf-default/uppercase-photo.vcf",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("PHOTO;ENCODING=b;TYPE=PNG:YQ==\r\n"),
        "{body}"
    );
}

const C1: &str = "/addressbooks/account-1/cf-default/contact-001.vcf";

/// A vCard 3.0 PUT (repeated TYPE params, `TYPE=PREF`,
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
        let f = handle.fixture.read().unwrap();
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
            Some(fixture::ContactPhoto::Inline(inline)) if inline.media_type() == "image/png"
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
    let f = handle.fixture.read().unwrap();
    let c = f.contacts.iter().find(|c| c.id == "contact-001").unwrap();
    assert!(c.photo.is_none() && c.organizations.is_empty() && c.emails.is_empty());
}

#[tokio::test]
async fn photo_round_trip_preserves_non_image_media_type() {
    let (app, handle) = shared_router();
    let card = vcard("contact-001").replace("END:VCARD", "PHOTO;ENCODING=b:AAEC\r\nEND:VCARD");
    assert_eq!(put(&app, C1, &card).await.0, StatusCode::NO_CONTENT);
    let (status, _, body) = get(&app, C1).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("PHOTO;VALUE=uri:data:application/octet-stream;base64,AAEC\r\n"),
        "{body}"
    );
    let (status, etag) = put(&app, C1, &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(etag.is_some());
    let fixture = handle.fixture.read().unwrap();
    let contact = fixture
        .contacts
        .iter()
        .find(|c| c.id == "contact-001")
        .unwrap();
    assert_eq!(
        contact.photo,
        Some(fixture::ContactPhoto::inline(vec![0, 1, 2], "application/octet-stream").unwrap())
    );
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
            .fixture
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
        let mut f = handle.fixture.write().unwrap();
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
    let f = handle.fixture.read().unwrap();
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
    let s0 = handle
        .fixture
        .read()
        .unwrap()
        .state_for("account-1")
        .to_string();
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
    assert_eq!(handle.fixture.read().unwrap().state_for("account-1"), s0);
}

/// A stored formatted-only primary address is kept across a PUT, so a
/// card that also marks a structured address preferred would leave two
/// primaries: refused rather than silently demoting either.
#[tokio::test]
async fn put_refuses_a_merge_with_two_preferred_addresses() {
    let (app, handle) = shared_router();
    handle
        .fixture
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
    let baseline = handle.fixture.read().unwrap().clone();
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
        let mut f = handle.fixture.write().unwrap();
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

async fn put(app: &axum::Router, uri: &str, body: &str) -> (StatusCode, Option<String>) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(uri)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let etag = resp
        .headers()
        .get(header::ETAG)
        .map(|v| v.to_str().unwrap().to_string());
    (resp.status(), etag)
}

fn stored(handle: &SharedHandles) -> fixture::Contact {
    handle
        .fixture
        .read()
        .unwrap()
        .contacts
        .iter()
        .find(|c| c.id == "contact-001")
        .unwrap()
        .clone()
}

/// Properties the model has no slot for are kept and served back, an
/// all-unmodelled group stays together under a group name of its own,
/// and an Apple label on an EMAIL becomes that address's label. Every
/// other protocol carries the residue; the next PUT replaces it.
#[tokio::test]
async fn put_keeps_unmodelled_properties_and_reads_apple_labels() {
    let (app, handle) = shared_router();
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:Ada\r\n\
        BDAY:18151210\r\nX-CUSTOM;X-P=1:value\\, kept\r\n\
        item1.EMAIL;TYPE=INTERNET:ada@example.test\r\n\
        item1.X-ABLabel:_$!<Work>!$_\r\n\
        ORG:A\r\nitem2.ORG:B\r\n\
        item7.URL:https://example.test\r\nITEM7.X-ABLabel:Homepage\r\n\
        REV:20260102T030405,5+0200\r\nEND:VCARD\r\n";
    let (status, etag) = put(&app, C1, card).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // The served card is not the body sent: no strong ETag on the PUT.
    assert_eq!(etag, None);
    let c = stored(&handle);
    assert_eq!(c.emails[0].label.as_deref(), Some("work"));
    assert_eq!(c.vcard.lines.len(), 4);

    let (_, get_etag, body) = get(&app, C1).await;
    for line in [
        "EMAIL;TYPE=work:ada@example.test\r\n",
        "item1.ORG:A\r\n",
        "item2.ORG:B\r\n",
        "BDAY:18151210\r\n",
        "X-CUSTOM;X-P=1:value\\, kept\r\n",
        "item3.URL:https://example.test\r\n",
        "item3.X-ABLabel:Homepage\r\n",
        "REV:2026-01-02T01:04:05.5Z\r\n",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body}");
    }
    assert!(!body.contains("_$!<Work>"), "{body}");

    // Sending back exactly what GET served is stored octet for octet:
    // the PUT may then return the strong ETag, and it is the new one.
    let (status, etag) = put(&app, C1, &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let etag = etag.expect("a byte-identical PUT returns its ETag");
    assert_ne!(Some(&etag), get_etag.as_ref());
    let (_, after, again) = get(&app, C1).await;
    assert_eq!(after.as_ref(), Some(&etag));
    assert_eq!(again, body);

    // A foreign write (a note through Graph's own PATCH) keeps it all.
    assert_eq!(
        graph_patch(&handle, serde_json::json!({ "personalNotes": "via Graph" })).await,
        StatusCode::OK
    );
    let (_, _, body) = get(&app, C1).await;
    assert!(
        body.contains("BDAY:18151210\r\n")
            && body.contains("item3.URL:https://example.test\r\n")
            && body.contains("NOTE:via Graph\r\n"),
        "{body}"
    );

    // The next PUT is the full representation: residue it omits is gone.
    assert_eq!(
        put(&app, C1, &vcard("contact-001")).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(stored(&handle).vcard, fixture::VCardResidue::default());
}

/// A structured N the canonical one would lose is kept while the name it
/// came with stands; a rename elsewhere retires it, a rename echoing the
/// served N does not bind it, and an explicit empty FN clears the name.
#[tokio::test]
async fn structured_name_follows_its_display_name() {
    let (app, handle) = shared_router();
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\n\
        N:Lovelace;Ada;;Countess;\r\nEND:VCARD\r\n";
    assert_eq!(put(&app, C1, card).await.0, StatusCode::NO_CONTENT);
    // No FN: the display name is composed from the structured name.
    assert_eq!(
        stored(&handle).display_name.as_deref(),
        Some("Countess Ada Lovelace")
    );
    let (_, _, body) = get(&app, C1).await;
    assert!(body.contains("FN:Countess Ada Lovelace\r\n"), "{body}");
    assert!(body.contains("N:Lovelace;Ada;;Countess;\r\n"), "{body}");

    // A rename: new FN, every other line (the served N) echoed.
    let renamed = body.replace("FN:Countess Ada Lovelace", "FN:Grace");
    assert_eq!(put(&app, C1, &renamed).await.0, StatusCode::NO_CONTENT);
    assert_eq!(stored(&handle).vcard.name, None);
    let (_, _, body) = get(&app, C1).await;
    assert!(body.contains("N:Grace;;;;\r\n"), "{body}");

    // A clear: empty FN with the old N echoed reads back as no name.
    assert_eq!(put(&app, C1, card).await.0, StatusCode::NO_CONTENT);
    let cleared = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:\r\n\
        N:Lovelace;Ada;;Countess;\r\nEND:VCARD\r\n";
    assert_eq!(put(&app, C1, cleared).await.0, StatusCode::NO_CONTENT);
    let c = stored(&handle);
    assert_eq!(c.display_name, None);
    assert_eq!(c.vcard.name, None);

    // A rename through Graph stops the stored N being served; renaming
    // back serves it again (it is source data bound to that name).
    assert_eq!(put(&app, C1, card).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        graph_patch(
            &handle,
            serde_json::json!({ "displayName": "Someone Else" })
        )
        .await,
        StatusCode::OK
    );
    let (_, _, body) = get(&app, C1).await;
    assert!(body.contains("N:Someone Else;;;;\r\n"), "{body}");
    assert_eq!(
        graph_patch(
            &handle,
            serde_json::json!({ "displayName": "Countess Ada Lovelace" })
        )
        .await,
        StatusCode::OK
    );
    let (_, _, body) = get(&app, C1).await;
    assert!(body.contains("N:Lovelace;Ada;;Countess;\r\n"), "{body}");
}

/// PATCH contact-001 through the Graph listener sharing the fixture.
async fn graph_patch(handle: &SharedHandles, body: serde_json::Value) -> StatusCode {
    let app = saehrimnir::graph::router(saehrimnir::graph::AppState::for_test(handle.clone()));
    app.oneshot(
        Request::builder()
            .method("PATCH")
            .uri("/v1.0/users/account-1/contacts/contact-001")
            .header(header::HOST, "127.0.0.1:9999")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
    .unwrap()
    .status()
}

#[tokio::test]
async fn put_refuses_combined_inline_and_url_photos() {
    let (app, handle) = shared_router();
    let url = "PHOTO;VALUE=URI:https://example.test/a.jpg\r\n";
    for (version, first, second) in [
        ("3.0", url, "PHOTO;ENCODING=b;TYPE=PNG:AQIDBA==\r\n"),
        ("4.0", "PHOTO:data:image/png;base64,AQIDBA==\r\n", url),
    ] {
        let card = |photos: &str| {
            format!(
                "BEGIN:VCARD\r\nVERSION:{version}\r\nUID:contact-001\r\nFN:A\r\n{photos}END:VCARD\r\n"
            )
        };
        for photo in [first, second] {
            assert_eq!(put(&app, C1, &card(photo)).await.0, StatusCode::NO_CONTENT);
        }
        let state = handle
            .fixture
            .read()
            .unwrap()
            .state_for("account-1")
            .to_string();
        assert_eq!(
            put(&app, C1, &card(&format!("{first}{second}"))).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(handle.fixture.read().unwrap().state_for("account-1"), state);
    }
}

#[tokio::test]
async fn put_refuses_what_neither_the_model_nor_the_residue_can_hold() {
    let (app, handle) = shared_router();
    let s0 = handle
        .fixture
        .read()
        .unwrap()
        .state_for("account-1")
        .to_string();
    let wrap = |extra: &str| {
        format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-001\r\nFN:A\r\n{extra}END:VCARD\r\n")
    };
    for card in [
        // A residue line bound by group to a modelled property.
        wrap("item1.EMAIL:a@example.test\r\nitem1.X-ABRelatedNames:B\r\n"),
        // Apple label and TYPE label disagree.
        wrap("item1.EMAIL;TYPE=home:a@example.test\r\nitem1.X-ABLabel:Work\r\n"),
        // Apple label on a property that produced no entry.
        wrap("item1.EMAIL:\r\nitem1.X-ABLabel:Work\r\n"),
        // A label that would read back differently.
        wrap("item1.TEL:+1\r\nitem1.X-ABLabel:pref\r\n"),
        // A parameter a modelled property has no slot for.
        wrap("EMAIL;X-META=1:a@example.test\r\n"),
        wrap("NOTE;LANGUAGE=en:hi\r\n"),
        // Photo encodings and hints the stored photo cannot keep.
        wrap("PHOTO;ENCODING=quoted-printable:abc\r\n"),
        wrap("PHOTO;VALUE=uri;TYPE=JPEG:https://example.test/a.jpg\r\n"),
        wrap("PHOTO;VALUE=uri;ENCODING=b:/9j/\r\n"),
        // Binary PHOTO accepts one hint, regardless of whether two hints agree.
        wrap("PHOTO;ENCODING=b;TYPE=PNG;MEDIATYPE=image/png:iVBORw0KGgoAAQ==\r\n"),
        wrap("PHOTO;ENCODING=b;TYPE=PNG;MEDIATYPE=image/jpeg:iVBORw0KGgoAAQ==\r\n"),
        // A comma inside one quoted TYPE token would read back as two.
        wrap("EMAIL;TYPE=\"work,PREF\":a@example.test\r\n"),
        // A parameter on a consumed Apple label would be lost with it.
        wrap("item1.EMAIL:a@example.test\r\nitem1.X-ABLabel;LANGUAGE=en:Work\r\n"),
        // VERSION is framing: no group, no parameter.
        "BEGIN:VCARD\r\nitem1.VERSION:3.0\r\nUID:contact-001\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
        // Two values for a single-valued property.
        wrap("FN:B\r\n"),
        // Framing.
        "BEGIN:VCARD\r\nUID:contact-001\r\nFN:A\r\n".to_string(),
        format!("{}BEGIN:VCARD\r\nFN:B\r\nEND:VCARD\r\n", wrap("")),
        "UID:contact-001\r\nFN:A\r\n".to_string(),
        "BEGIN:VCARD\r\nVERSION:2.1\r\nUID:contact-001\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
        // Unmodelled properties in a 4.0 card (served as 3.0).
        "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:contact-001\r\nFN:A\r\nBDAY:--1210\r\nEND:VCARD\r\n"
            .to_string(),
        // Characters no XML multistatus can embed.
        wrap("X-NOTE:a\u{1}b\r\n"),
    ] {
        assert_eq!(
            put(&app, C1, &card).await.0,
            StatusCode::BAD_REQUEST,
            "{card}"
        );
    }
    assert_eq!(handle.fixture.read().unwrap().state_for("account-1"), s0);

    // A 4.0 card of modelled properties is fine, with RFC 6868 escapes
    // decoded before the label is judged.
    let v4 = "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:contact-001\r\nFN:A\r\n\
        EMAIL;TYPE=work;PREF=1:a@example.test\r\nEND:VCARD\r\n";
    assert_eq!(put(&app, C1, v4).await.0, StatusCode::NO_CONTENT);
    let ctrl = v4.replace("TYPE=work", "TYPE=wo^nrk");
    assert_eq!(put(&app, C1, &ctrl).await.0, StatusCode::BAD_REQUEST);
    let photo = v4.replace(
        "EMAIL;TYPE=work;PREF=1:a@example.test",
        "PHOTO;ENCODING=b;TYPE=JP^nEG:/9j/",
    );
    assert_eq!(put(&app, C1, &photo).await.0, StatusCode::BAD_REQUEST);
}

async fn dav_xml(app: &axum::Router, method: &str, href: &str, body: &str) -> (StatusCode, String) {
    dav_xml_with_headers(app, method, href, &[], body).await
}

async fn dav_xml_with_headers(
    app: &axum::Router,
    method: &str,
    href: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(href)
        .header("Depth", "1");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

const BOOK: &str = "/addressbooks/account-1/cf-default/";

fn query_body(properties: &str, test: &str, filters: &str, limit: &str) -> String {
    format!(
        r#"<C:addressbook-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
      <D:prop>{properties}</D:prop><C:filter test="{test}">{filters}</C:filter>{limit}
    </C:addressbook-query>"#
    )
}

fn text_filter(name: &str, text: &str) -> String {
    format!(
        "<C:prop-filter name='{name}'><C:text-match match-type='contains'>{text}</C:text-match></C:prop-filter>"
    )
}

#[tokio::test]
async fn query_projects_metadata_and_decodes_xml_and_vcard_text() {
    let (app, _) = shared_router();
    let href = format!("{BOOK}escapes.vcf");
    assert_eq!(
        call(
            &app,
            "PUT",
            &href,
            &[],
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:AT&T\\, Labs\r\nEND:VCARD\r\n"
        )
        .await,
        StatusCode::CREATED
    );
    let body = query_body(
        "<D:resourcetype/><D:getetag/>",
        "anyof",
        &text_filter("FN", "at&amp;T&#44; <![CDATA[labs]]>"),
        "",
    );
    let (status, response) = dav_xml(&app, "REPORT", BOOK, &body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(response.matches("<D:response>").count(), 1, "{response}");
    assert!(
        response.contains(&href)
            && response.contains("<D:resourcetype/>")
            && response.contains("<D:getetag>"),
        "{response}"
    );
    assert!(!response.contains("address-data"), "{response}");

    for (filter, status, condition) in [
        (
            "<C:prop-filter name='FN'><C:param-filter name='TYPE'/></C:prop-filter>",
            StatusCode::FORBIDDEN,
            "supported-filter",
        ),
        (
            "<C:prop-filter name='FN'><C:text-match collation='unknown'>a</C:text-match></C:prop-filter>",
            StatusCode::FORBIDDEN,
            "supported-collation",
        ),
        (
            "<C:prop-filter name='FN'><C:text-match><D:prop/></C:text-match></C:prop-filter>",
            StatusCode::BAD_REQUEST,
            "",
        ),
    ] {
        let (actual, response) = dav_xml(
            &app,
            "REPORT",
            BOOK,
            &query_body("<D:getetag/>", "anyof", filter, ""),
        )
        .await;
        assert_eq!(actual, status, "{response}");
        if !condition.is_empty() {
            assert!(
                response.contains(&format!("<C:{condition}/>")),
                "{response}"
            );
            assert!(
                response.contains(r#"xmlns:C="urn:ietf:params:xml:ns:carddav""#),
                "{response}"
            );
        }
    }
}

#[tokio::test]
async fn query_directory_filter_matches_each_property_and_signals_truncation() {
    let (app, handles) = shared_router();
    for (id, fields) in [
        ("dir-a", "FN:needle\r\n"),
        ("dir-b", "FN:Email hit\r\nEMAIL:needle@example.test\r\n"),
        ("dir-c", "FN:Structured hit\r\nN:needle;Given;;;\r\n"),
        (
            "dir-d",
            "FN:Nickname hit\r\nitem1.NICKNAME:unrelated,needle\r\n",
        ),
    ] {
        let card = format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{fields}END:VCARD\r\n");
        assert_eq!(
            call(&app, "PUT", &format!("{BOOK}{id}.vcf"), &[], &card).await,
            StatusCode::CREATED
        );
    }
    let filters: String = ["FN", "EMAIL", "N", "NICKNAME"]
        .map(|name| text_filter(name, "needle"))
        .join("");
    for (limit, count, truncated) in [(0, 0, true), (3, 3, true), (4, 4, false)] {
        let body = query_body(
            "<D:resourcetype/><C:address-data/>",
            "anyof",
            &filters,
            &format!("<C:limit><C:nresults>{limit}</C:nresults></C:limit>"),
        );
        let (status, response) = dav_xml(&app, "REPORT", BOOK, &body).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert_eq!(
            response.matches("<C:address-data>").count(),
            count,
            "{response}"
        );
        assert_eq!(
            response.contains("507 Insufficient Storage"),
            truncated,
            "{response}"
        );
        assert!(!response.contains("<D:getetag>"), "{response}");
        for (index, id) in ["dir-a", "dir-b", "dir-c", "dir-d"].into_iter().enumerate() {
            assert_eq!(
                response.contains(&format!("{BOOK}{id}.vcf")),
                index < count,
                "{response}"
            );
        }
        if truncated {
            assert!(response.contains(&format!("<D:href>{BOOK}</D:href><D:status>HTTP/1.1 507")));
            assert!(response.contains("<D:number-of-matches-within-limits/>"));
        }
    }
    let filters = text_filter("NICKNAME", "needle") + &text_filter("FN", "hit");
    let body = query_body("<D:getetag/>", "allof", &filters, "");
    let (_, response) = dav_xml(&app, "REPORT", BOOK, &body).await;
    assert_eq!(response.matches("<D:response>").count(), 1, "{response}");
    assert!(response.contains("dir-d.vcf"));

    handles
        .fixture
        .write()
        .unwrap()
        .contacts
        .iter_mut()
        .find(|c| c.id == "dir-b")
        .unwrap()
        .malformed_vcard = true;
    let body = query_body(
        "<C:address-data/>",
        "anyof",
        &text_filter("EMAIL", "needle"),
        "",
    );
    let (_, response) = dav_xml(&app, "REPORT", BOOK, &body).await;
    assert!(
        response.contains("dir-b.vcf") && response.contains("unterminated"),
        "{response}"
    );
    for nresults in ["-1", "x", "1</C:nresults><C:nresults>2"] {
        let body = query_body(
            "<D:getetag/>",
            "anyof",
            &filters,
            &format!("<C:limit><C:nresults>{nresults}</C:nresults></C:limit>"),
        );
        assert_eq!(
            dav_xml(&app, "REPORT", BOOK, &body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn propfind_selectors_and_href_round_trips() {
    let mut fixture =
        fixture::load(std::path::Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    let user = "u/a &<>é";
    let book = "b/%?#";
    let id = "x/y &%?#";
    fixture.accounts[0].id = user.into();
    let folder = fixture
        .contact_folders
        .iter_mut()
        .find(|f| f.id == "cf-default")
        .unwrap();
    folder.id = book.into();
    folder.account_id = user.into();
    let contact = fixture
        .contacts
        .iter_mut()
        .find(|c| c.id == "contact-001")
        .unwrap();
    contact.id = id.into();
    contact.account_id = user.into();
    contact.folder_id = book.into();
    let app = router(&SharedHandles::for_test(fixture));
    let principal = "/principals/u%2Fa%20%26%3C%3E%C3%A9/";
    let home = "/addressbooks/u%2Fa%20%26%3C%3E%C3%A9/";
    let book = format!("{home}b%2F%25%3F%23/");
    let contact = format!("{book}x%2Fy%20%26%25%3F%23.vcf");
    let (status, body) = dav_xml(&app, "PROPFIND", "/", "").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains(&format!("<D:href>{principal}</D:href>")),
        "{body}"
    );
    let (status, body) = dav_xml(&app, "PROPFIND", principal,
        r#"<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><D:allprop/><D:include><C:addressbook-home-set/></D:include></D:propfind>"#).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        body.contains(&format!("<C:addressbook-home-set><D:href>{home}</D:href>")),
        "{body}"
    );
    let (_, body) = dav_xml(&app, "PROPFIND", home, "").await;
    assert!(body.contains(&format!("<D:href>{book}</D:href>")), "{body}");
    let (_, body) = dav_xml(
        &app,
        "PROPFIND",
        &book,
        r#"<propfind xmlns="DAV:"><propname/></propfind>"#,
    )
    .await;
    assert!(
        body.contains(&format!("<D:href>{contact}</D:href>")),
        "{body}"
    );
    assert!(body.contains(r#"<getetag xmlns="DAV:"/>"#), "{body}");
    assert!(!body.contains("<D:getetag>"), "{body}");
    let (_, body) = dav_xml(
        &app,
        "REPORT",
        &book,
        &query_body("<D:resourcetype/>", "anyof", "", ""),
    )
    .await;
    assert!(
        body.contains(&format!("<D:href>{contact}</D:href>")),
        "{body}"
    );
    assert_eq!(call(&app, "GET", &contact, &[], "").await, StatusCode::OK);
}

#[tokio::test]
async fn multiget_projects_selected_properties_and_preserves_each_href() {
    let (app, _) = shared_router();
    let absolute = format!("http://localhost{BOOK}contact-001.vcf");
    let outside = "/addressbooks/account-1/cf-vendors/contact-100.vcf";
    let foreign = format!("http://elsewhere{BOOK}contact-001.vcf");
    let body = format!(
        r#"<C:addressbook-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
          <D:prop><D:getcontenttype/><C:unavailable/></D:prop>
          <D:href>{absolute}</D:href><D:href>{outside}</D:href><D:href>{foreign}</D:href>
        </C:addressbook-multiget>"#
    );
    let (status, xml) =
        dav_xml_with_headers(&app, "REPORT", BOOK, &[("Host", "Localhost:80")], &body).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(
        xml.contains(&format!("<D:href>{absolute}</D:href><D:propstat>")),
        "{xml}"
    );
    assert!(
        xml.contains(&format!(
            "<D:href>{outside}</D:href><D:status>HTTP/1.1 404 Not Found"
        )),
        "{xml}"
    );
    assert!(
        xml.contains(&format!(
            "<D:href>{foreign}</D:href><D:status>HTTP/1.1 404 Not Found"
        )),
        "{xml}"
    );
    assert!(xml.contains("<D:getcontenttype>"), "{xml}");
    assert!(xml.contains("<unavailable xmlns="), "{xml}");
    assert!(
        !xml.contains("<D:getetag>") && !xml.contains("BEGIN:VCARD"),
        "{xml}"
    );

    let unsupported = body.replace(
        "<D:prop><D:getcontenttype/><C:unavailable/></D:prop>",
        r#"<D:allprop/><D:include><C:address-data><C:prop name="EMAIL"/></C:address-data></D:include>"#,
    );
    let (status, xml) = dav_xml(&app, "REPORT", BOOK, &unsupported).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(xml.contains("supported-address-data"), "{xml}");
}

#[tokio::test]
async fn directory_is_discovered_and_queried_under_the_requesting_account() {
    let fixture = fixture::load(std::path::Path::new("fixtures/carddav-directory.toml")).unwrap();
    let shared = SharedHandles::for_test(fixture);
    let app = router(&shared);
    let token = shared.token_store.mint("authorization_code", "second");
    let bearer = format!("Bearer {token}");
    let secondary = [("Authorization", bearer.as_str())];
    let discovery = r#"<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
      <D:prop><D:current-user-principal/><C:directory-gateway/></D:prop>
    </D:propfind>"#;
    let (_, xml) = dav_xml_with_headers(&app, "PROPFIND", "/", &secondary, discovery).await;
    assert!(
        xml.contains("<D:href>/principals/second/</D:href>"),
        "{xml}"
    );

    let gateway = "/directory/second/";
    let (_, xml) = dav_xml_with_headers(
        &app,
        "PROPFIND",
        "/principals/second/",
        &secondary,
        discovery,
    )
    .await;
    assert!(
        xml.contains(&format!("<C:directory-gateway><D:href>{gateway}")),
        "{xml}"
    );
    let (_, xml) = dav_xml_with_headers(&app, "PROPFIND", gateway, &secondary, "").await;
    assert!(xml.contains("<C:directory/>"), "{xml}");
    assert_eq!(xml.matches("<D:response>").count(), 1);

    let query = query_body(
        "<D:getetag/><C:address-data/>",
        "anyof",
        &text_filter("EMAIL", "corp.test"),
        "<C:limit><C:nresults>1</C:nresults></C:limit>",
    );
    let (status, xml) = dav_xml_with_headers(&app, "REPORT", gateway, &secondary, &query).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(xml.contains("/directory/second/people%2Fa.vcf"), "{xml}");
    assert!(
        xml.contains("UID:people/a") && xml.contains("EMAIL:one@corp.test"),
        "{xml}"
    );
    assert!(xml.contains("507 Insufficient Storage"), "{xml}");
    assert!(!xml.contains("people%2Fz"), "{xml}");
    assert_eq!(
        call(&app, "REPORT", gateway, &[], &query).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "PUT", gateway, &secondary, "").await,
        StatusCode::METHOD_NOT_ALLOWED
    );

    let (status, xml) = dav_xml(&app, "REPORT", "/directory/first/", &query).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(!xml.contains("<D:response"), "{xml}");
    let (_, xml) = dav_xml(&app, "PROPFIND", "/principals/refused/", discovery).await;
    assert!(!xml.contains("<C:directory-gateway>"), "{xml}");
}

#[tokio::test]
async fn put_refuses_empty_and_dot_contact_ids() {
    let (app, _) = shared_router();
    for name in [".vcf", "%2Evcf", "..vcf", "...vcf"] {
        let path = format!("{BOOK}{name}");
        assert_eq!(
            call(&app, "PUT", &path, &[], &vcard("")).await,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[tokio::test]
async fn addressbook_query_uses_the_registered_unicode_casemap() {
    let (app, _) = shared_router();
    let body = vcard("unicode").replace("Someone", "Caf\u{00E9}");
    let href = format!("{BOOK}unicode.vcf");
    assert_eq!(put(&app, &href, &body).await.0, StatusCode::CREATED);
    let query = query_body(
        "<D:getetag/>",
        "anyof",
        "<C:prop-filter name='FN'><C:text-match match-type='equals'>CAFE\u{0301}</C:text-match></C:prop-filter>",
        "",
    );
    let (status, response) = dav_xml(&app, "REPORT", BOOK, &query).await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert!(response.contains(&href), "{response}");
}

#[tokio::test]
async fn revision_round_trips_and_graph_content_edit_clears_it() {
    let (app, handle) = shared_router();
    let card = "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:contact-001\r\nFN:Ada\r\n\
        REV;VALUE=timestamp:20260102T030405+0200\r\nEND:VCARD\r\n";
    assert_eq!(put(&app, C1, card).await.0, StatusCode::NO_CONTENT);
    let (_, _, body) = get(&app, C1).await;
    assert!(body.contains("REV:2026-01-02T01:04:05Z\r\n"), "{body}");
    assert!(stored(&handle).vcard.lines.is_empty());
    assert!(put(&app, C1, &body).await.1.is_some());

    let graph = saehrimnir::graph::router(saehrimnir::graph::AppState::for_test(handle));
    let response = graph
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/v1.0/me/contacts/contact-001")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"displayName":"Changed","lastModifiedDateTime":"2026-01-02T01:04:05Z"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (_, _, body) = get(&app, C1).await;
    assert!(body.contains("FN:Changed\r\n"), "{body}");
    assert!(!body.contains("REV:"), "{body}");
}

#[tokio::test]
async fn put_request_log_records_vcard_text_under_the_serialized_cap() {
    use serde_json::json;

    let (app, shared) = shared_router();
    let path = "/addressbooks/account-1/cf-default/new-contact.vcf";
    let card = vcard("new-contact");
    // The CRLF escapes and JSON quotes push this card over the cap.
    let large = card.replace("Someone", &"A".repeat(4096 - card.len() + "Someone".len()));
    assert_eq!(large.len(), 4096);
    let size = json!(&large).to_string().len();
    for (body, expected) in [
        (card.clone(), json!({"body": card})),
        (large, json!({"body": {"truncated": true, "size": size}})),
    ] {
        shared.request_log.clear();
        assert!(call(&app, "PUT", path, &[], &body).await.is_success());
        let rows = shared.request_log.snapshot();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].command, format!("PUT {path}"));
        assert_eq!(rows[1].command, rows[0].command);
        assert_eq!(rows[0].detail, json!({"query": null}));
        assert_eq!(rows[1].detail, expected);
    }
}
