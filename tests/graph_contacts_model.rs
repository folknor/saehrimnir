#![allow(clippy::unwrap_used)]
//! Graph contact projection of the canonical contact model
//! (`fixtures/graph-contacts-model.toml`): emails, phone buckets,
//! `organizations[0]` as companyName / jobTitle / department, the three
//! address slots, and the carry rule for every part Graph cannot see.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, graph, shared::FixtureHandle};

fn app() -> (axum::Router, FixtureHandle) {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-model.toml")).unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = graph::router(graph::AppState::for_test(handles));
    (app, handle)
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:9999")
        .header(header::AUTHORIZATION, "Bearer doesnt-matter");
    let body = match body {
        Some(b) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

fn stored(handle: &FixtureHandle, id: &str) -> fixture::Contact {
    handle
        .read()
        .unwrap()
        .contacts
        .iter()
        .find(|c| c.id == id)
        .cloned()
        .unwrap()
}

fn state(handle: &FixtureHandle) -> String {
    handle.read().unwrap().state_for("account-1").to_string()
}

#[tokio::test]
async fn read_projects_first_org_address_slots_and_phone_buckets() {
    let (app, _) = app();
    let (status, v) = send(&app, "GET", "/v1.0/me/contacts/contact-rich", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["companyName"], "Analytical Engines");
    assert_eq!(v["jobTitle"], "Programmer");
    assert_eq!(v["department"], "Research");
    assert_eq!(v["mobilePhone"], "+1000");
    assert_eq!(v["businessPhones"], json!(["+2000"]));
    assert_eq!(v["homePhones"], json!(["+3000"]));
    assert_eq!(
        v["homeAddress"],
        json!({
            "street": "1 Example St\nUnit 2",
            "city": "London",
            "postalCode": "N1",
            "countryOrRegion": "UK",
        })
    );
    assert_eq!(
        v["businessAddress"],
        json!({ "street": "9 Office Rd", "city": "Leeds" })
    );
    assert!(v.get("otherAddress").is_none());
    assert_eq!(
        v["emailAddresses"],
        json!([
            { "address": "ada@work.example", "name": "Ada" },
            { "address": "ada@home.example" },
        ])
    );
    assert_eq!(v["personalNotes"], "Met at the salon.");
}

#[tokio::test]
async fn email_rewrite_carries_label_and_primary_by_address() {
    let (app, handle) = app();
    let before = state(&handle);
    // Reordered, one renamed, one new: label / primary follow the
    // address, the new one gets none.
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "emailAddresses": [
            { "address": "ada@home.example", "name": "home" },
            { "address": "ada@new.example" },
            { "address": "ada@work.example", "name": "Ada L" },
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_ne!(state(&handle), before, "the write records a transition");
    let c = stored(&handle, "contact-rich");
    assert_eq!(c.emails.len(), 3);
    assert_eq!(c.emails[0].address, "ada@home.example");
    assert_eq!(c.emails[0].name.as_deref(), Some("home"));
    assert_eq!(c.emails[0].label.as_deref(), Some("home"));
    assert!(c.emails[0].primary);
    assert_eq!(c.emails[1].label, None);
    assert!(!c.emails[1].primary);
    assert_eq!(c.emails[2].label.as_deref(), Some("work"));
    assert_eq!(c.emails[2].name.as_deref(), Some("Ada L"));
}

#[tokio::test]
async fn email_entry_without_address_or_with_unknown_key_is_refused() {
    let (app, handle) = app();
    let before = stored(&handle, "contact-rich");
    for body in [
        json!({ "emailAddresses": [{ "name": "x" }] }),
        json!({ "emailAddresses": [{ "address": "a@b", "type": "work" }] }),
    ] {
        let (status, v) = send(&app, "PATCH", "/v1.0/me/contacts/contact-rich", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    }
    assert_eq!(stored(&handle, "contact-rich"), before);
}

#[tokio::test]
async fn phone_bucket_write_replaces_only_that_bucket_and_carries_primary() {
    let (app, handle) = app();
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "businessPhones": ["+4000", "+2000"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let c = stored(&handle, "contact-rich");
    let numbers: Vec<&str> = c.phones.iter().map(|p| p.number.as_str()).collect();
    assert_eq!(numbers, ["+1000", "+3000", "+4000", "+2000"]);
    let kept = c.phones.iter().find(|p| p.number == "+2000").unwrap();
    assert!(kept.primary, "primary carried by number");
    let fax = c.phones.iter().find(|p| p.number == "+3000").unwrap();
    assert_eq!(fax.kind.as_deref(), Some("fax"), "untouched bucket kept");
    assert_eq!(v["mobilePhone"], "+1000");

    // Re-sending the fax through homePhones keeps its kind.
    let (status, _) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "homePhones": ["+3000"], "mobilePhone": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let c = stored(&handle, "contact-rich");
    let fax = c.phones.iter().find(|p| p.number == "+3000").unwrap();
    assert_eq!(fax.kind.as_deref(), Some("fax"));
    assert!(
        c.phones.iter().all(|p| p.number != "+1000"),
        "mobile cleared"
    );
}

#[tokio::test]
async fn org_fields_edit_only_the_first_organization() {
    let (app, handle) = app();
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "jobTitle": "Countess", "department": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let c = stored(&handle, "contact-rich");
    assert_eq!(c.organizations.len(), 2);
    assert_eq!(
        c.organizations[0].name.as_deref(),
        Some("Analytical Engines")
    );
    assert_eq!(c.organizations[0].title.as_deref(), Some("Countess"));
    assert_eq!(c.organizations[0].department, None);
    assert_eq!(c.organizations[1].name.as_deref(), Some("Royal Society"));
    assert!(v.get("department").is_none());

    // A clear: companyName + jobTitle null. organizations[0]
    // empties and goes; the second becomes the first.
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "companyName": null, "jobTitle": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let c = stored(&handle, "contact-rich");
    assert_eq!(c.organizations.len(), 1);
    assert_eq!(v["companyName"], "Royal Society");
}

#[tokio::test]
async fn org_write_creates_the_first_organization_when_absent() {
    let (app, handle) = app();
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-bare",
        Some(json!({ "companyName": "Acme", "department": "Sales" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let c = stored(&handle, "contact-bare");
    assert_eq!(c.organizations.len(), 1);
    assert_eq!(c.organizations[0].name.as_deref(), Some("Acme"));
    assert_eq!(c.organizations[0].department.as_deref(), Some("Sales"));
    assert_eq!(v["department"], "Sales");
}

#[tokio::test]
async fn address_slot_write_keeps_label_primary_and_formatted_only_while_unchanged() {
    let (app, handle) = app();
    // Same structure re-sent: formatted survives.
    let same = json!({
        "street": "1 Example St\nUnit 2", "city": "London",
        "postalCode": "N1", "countryOrRegion": "UK",
    });
    let (status, _) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "homeAddress": same })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let c = stored(&handle, "contact-rich");
    assert!(c.addresses[0].formatted.is_some());

    // Changed structure: formatted cleared, label and primary kept.
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(
            json!({ "homeAddress": { "street": "2 New St", "city": "Bath", "state": "Somerset" } }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let c = stored(&handle, "contact-rich");
    let a = &c.addresses[0];
    assert_eq!(a.label.as_deref(), Some("home"));
    assert!(a.primary);
    assert_eq!(a.formatted, None);
    assert_eq!(a.street.as_deref(), Some("2 New St"));
    assert_eq!(a.region.as_deref(), Some("Somerset"));
    assert_eq!(a.postal_code, None);
    assert_eq!(v["homeAddress"]["state"], "Somerset");
}

#[tokio::test]
async fn address_slot_appends_removes_and_refuses() {
    let (app, handle) = app();
    // Append into the empty other slot; null the business slot; a null
    // on an empty slot is a no-op (all three are sent).
    let (status, v) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({
            "otherAddress": { "street": "3 Other Ln" },
            "businessAddress": null,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let c = stored(&handle, "contact-rich");
    assert_eq!(c.addresses.len(), 2);
    assert_eq!(c.addresses[1].label.as_deref(), Some("other"));
    assert!(v.get("businessAddress").is_none());
    assert_eq!(v["otherAddress"]["street"], "3 Other Ln");

    // Unknown physicalAddress key with a value: refused, nothing moves.
    let before = stored(&handle, "contact-rich");
    let (status, _) = send(
        &app,
        "PATCH",
        "/v1.0/me/contacts/contact-rich",
        Some(json!({ "homeAddress": { "street": "x", "poBox": "12" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(stored(&handle, "contact-rich"), before);

    // Ambiguous slot: two stored candidates, written or nulled.
    for v in [json!({ "street": "z" }), Value::Null] {
        let (status, body) = send(
            &app,
            "PATCH",
            "/v1.0/me/contacts/contact-two-other",
            Some(json!({ "otherAddress": v })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(stored(&handle, "contact-two-other").addresses.len(), 2);
}

#[tokio::test]
async fn create_stores_every_graph_field_and_refuses_unknown_properties() {
    let (app, handle) = app();
    let (status, v) = send(
        &app,
        "POST",
        "/v1.0/me/contacts",
        Some(json!({
            "displayName": "New Person",
            "emailAddresses": [{ "name": "work", "address": "np@example.com" }],
            "businessPhones": ["+5"],
            "mobilePhone": "+6",
            "companyName": "Co",
            "jobTitle": "Boss",
            "businessAddress": { "street": "1 Road", "city": "Oslo" },
            "personalNotes": "hi",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let c = stored(&handle, &id);
    assert_eq!(c.emails[0].name.as_deref(), Some("work"));
    assert_eq!(c.organizations[0].title.as_deref(), Some("Boss"));
    assert_eq!(c.addresses[0].label.as_deref(), Some("work"));
    assert_eq!(c.addresses[0].locality.as_deref(), Some("Oslo"));
    let (_, read) = send(&app, "GET", &format!("/v1.0/me/contacts/{id}"), None).await;
    assert_eq!(read, v, "create echo equals the read projection");

    let count = handle.read().unwrap().contacts.len();
    let (status, _) = send(
        &app,
        "POST",
        "/v1.0/me/contacts",
        Some(json!({ "displayName": "X", "givenName": "X" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        handle.read().unwrap().contacts.len(),
        count,
        "nothing minted"
    );
}

fn ids(v: &Value) -> Vec<String> {
    v["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect()
}

/// The contact list `$filter` is exactly the exact-address shape,
/// OData-unescaped (a doubled `'` is one); any other filter is refused,
/// never answered as the full list or a prefix match. The filter holds
/// across pages.
#[tokio::test]
async fn contact_filter_is_the_exact_address_shape_or_refused() {
    let (app, handle) = app();
    {
        let mut f = handle.write().unwrap();
        for c in &mut f.contacts {
            if c.id != "contact-rich" {
                c.emails = vec![fixture::ContactEmail {
                    address: "o'hara+x@example.test".into(),
                    ..Default::default()
                }];
            }
        }
    }
    // As encoded on the wire: quote doubled, then percent-encoded.
    let filter =
        "emailAddresses%2Fany%28a%3Aa%2Faddress%20eq%20%27O%27%27Hara%2Bx%40example.test%27%29";
    for base in [
        "/v1.0/me/contacts",
        "/v1.0/me/contactFolders/cf-default/contacts",
    ] {
        let (status, page1) = send(
            &app,
            "GET",
            &format!("{base}?$top=1&$filter={filter}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page1}");
        let next = page1["@odata.nextLink"].as_str().expect("a second page");
        let next = &next[next.find("/v1.0").unwrap()..];
        let (status, page2) = send(&app, "GET", next, None).await;
        assert_eq!(status, StatusCode::OK, "{page2}");
        let mut all = ids(&page1);
        all.extend(ids(&page2));
        all.sort();
        assert_eq!(all, ["contact-bare", "contact-two-other"], "{base}");
        assert!(page2.get("@odata.nextLink").is_none());

        // The truncation the old first-quote scan read is not a match.
        let (_, v) = send(
            &app,
            "GET",
            &format!("{base}?$filter=emailAddresses/any(a:a/address%20eq%20%27o%27)"),
            None,
        )
        .await;
        assert_eq!(ids(&v), Vec::<String>::new());

        for bad in [
            "startswith(displayName,%27Ada%27)",
            "emailAddresses/any(a:b/address%20eq%20%27x%27)",
            "emailAddresses/any(a:a/address%20eq%20%27x%27)%20or%20true",
            "emailAddresses/any(a:a/address%20eq%20%27x)",
            "",
        ] {
            let (status, v) = send(&app, "GET", &format!("{base}?$filter={bad}"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_eq!(v["error"]["code"], "BadRequest");
        }
        let twice = format!("{base}?$filter={filter}&$filter={filter}");
        assert_eq!(
            send(&app, "GET", &twice, None).await.0,
            StatusCode::BAD_REQUEST
        );
    }
}

async fn put_photo(
    app: &axum::Router,
    uri: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(uri)
                .header(header::HOST, "127.0.0.1:9999")
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v)
}

#[tokio::test]
async fn contact_photo_read_reports_uri_only_photo_as_missing() {
    let (app, handle) = app();
    let photo = fixture::ContactPhoto::Uri("https://example.test/contact.jpg".into());
    handle
        .write()
        .unwrap()
        .contacts
        .iter_mut()
        .find(|contact| contact.id == "contact-bare")
        .unwrap()
        .photo = Some(photo.clone());

    for uri in [
        "/v1.0/me/contacts/contact-bare/photo/$value",
        "/v1.0/users/account-1/contacts/contact-bare/photo/$value",
    ] {
        let (status, body) = send(&app, "GET", uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(body["error"]["code"], "ImageNotFound", "{uri}");
    }
    assert_eq!(stored(&handle, "contact-bare").photo, Some(photo));
}

#[tokio::test]
async fn uppercase_fixture_photo_reads_canonically_and_replays_without_change() {
    let fix = fixture::load(std::path::Path::new(
        "fixtures/jmap-contacts-sparse-patch.toml",
    ))
    .unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = graph::router(graph::AppState::for_test(handles));
    let png_uri = "/v1.0/me/contacts/uppercase-photo/photo/$value";
    let response = app
        .clone()
        .oneshot(Request::get(png_uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");

    let jpeg_uri = "/v1.0/me/contacts/uppercase-jpeg/photo/$value";
    let before = state(&handle);
    assert_eq!(
        put_photo(&app, jpeg_uri, "image/jpeg", vec![0xff, 0xd8, 0xff])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(state(&handle), before);
}

/// A contact photo upload: `PUT .../contacts/{id}/photo/$value`
/// with JPEG bytes stores the photo every other protocol reads; a repeat
/// of the same bytes is a no-op; what Graph would reject is refused with
/// the photo untouched; the bytes read back from `$value`.
#[tokio::test]
async fn contact_photo_upload_stores_reads_back_and_refuses() {
    let (app, handle) = app();
    let uri = "/v1.0/me/contacts/contact-bare/photo/$value";
    let (status, v) = send(&app, "GET", uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "ImageNotFound");

    let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3];
    let s0 = state(&handle);
    assert_eq!(
        put_photo(&app, uri, "image/jpeg", jpeg.clone()).await.0,
        StatusCode::OK
    );
    let s1 = state(&handle);
    assert_ne!(s0, s1, "an upload is a contact update");
    assert_eq!(
        stored(&handle, "contact-bare").photo,
        Some(fixture::ContactPhoto::inline(jpeg.clone(), "image/jpeg").unwrap())
    );
    // Replaying the same bytes leaves the same photo and records nothing.
    assert_eq!(
        put_photo(&app, uri, "image/jpeg", jpeg.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(state(&handle), s1);

    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/jpeg");
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.to_vec(), jpeg);

    // The /users/{id} form addresses the same contact.
    let png_signature = b"\x89PNG\r\n\x1a\n".to_vec();
    for (ct, body) in [
        ("image/png", jpeg.clone()),
        ("image/jpeg", png_signature),
        ("image/jpeg", Vec::new()),
        ("image/jpeg", {
            let mut big = jpeg.clone();
            big.resize(4 * 1024 * 1024 + 1, 0);
            big
        }),
    ] {
        let (status, v) = put_photo(
            &app,
            "/v1.0/users/account-1/contacts/contact-bare/photo/$value",
            ct,
            body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ct}");
        assert_eq!(v["error"]["code"], "ErrorInvalidImage");
    }
    assert_eq!(state(&handle), s1, "refusals leave the photo untouched");

    // The full 4 MB is accepted (no smaller extractor limit in the
    // way), through the /users/{id} form, on that account's contact.
    let mut max = jpeg.clone();
    max.resize(4 * 1024 * 1024, 7);
    assert_eq!(
        put_photo(
            &app,
            "/v1.0/users/account-1/contacts/contact-rich/photo/$value",
            "image/jpeg; charset=binary",
            max.clone(),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(matches!(
        stored(&handle, "contact-rich").photo,
        Some(fixture::ContactPhoto::Inline(ref inline)) if inline.data() == max
    ));
    assert_eq!(
        put_photo(
            &app,
            "/v1.0/users/no-such-user/contacts/contact-rich/photo/$value",
            "image/jpeg",
            jpeg.clone(),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let (status, _) = put_photo(
        &app,
        "/v1.0/me/contacts/no-such-contact/photo/$value",
        "image/jpeg",
        jpeg,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
