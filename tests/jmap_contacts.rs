#![allow(clippy::unwrap_used)]
//! JMAP contacts (RFC 9610 over RFC 9553 JSContact): the projection of
//! every stored contact field and the `ContactCard/set` store-or-refuse
//! rule, against `fixtures/jmap-contacts-model.toml`.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::fixture::{ContactPhoto, Fixture};
use saehrimnir::shared::FixtureHandle;
use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, people, routes};

const ACCOUNT: &str = "account-1";

fn handles() -> SharedHandles {
    let fix = fixture::load(std::path::Path::new("fixtures/jmap-contacts-model.toml")).unwrap();
    SharedHandles::for_test(fix)
}

fn app() -> (axum::Router, FixtureHandle) {
    let handles = handles();
    let handle = std::sync::Arc::clone(&handles.fixture);
    let router = routes::router(routes::AppState::for_test(handles));
    (router, handle)
}

async fn call(router: &axum::Router, method: &str, args: Value) -> Value {
    let req_body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:contacts"],
        "methodCalls": [[method, args, "c"]],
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
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let r = v["methodResponses"][0].clone();
    assert_eq!(r[0], method, "method-level error: {r}");
    r[1].clone()
}

async fn card(router: &axum::Router, id: &str) -> Value {
    let r = call(
        router,
        "ContactCard/get",
        json!({ "accountId": ACCOUNT, "ids": [id] }),
    )
    .await;
    r["list"][0].clone()
}

async fn update(router: &axum::Router, id: &str, patch: Value) -> Value {
    call(
        router,
        "ContactCard/set",
        json!({ "accountId": ACCOUNT, "update": { id: patch } }),
    )
    .await
}

async fn create(router: &axum::Router, body: Value) -> Value {
    call(
        router,
        "ContactCard/set",
        json!({ "accountId": ACCOUNT, "create": { "k": body } }),
    )
    .await
}

fn stored(handle: &FixtureHandle, id: &str) -> saehrimnir::fixture::Contact {
    let fix: std::sync::RwLockReadGuard<'_, Fixture> = handle.read().unwrap();
    fix.contacts.iter().find(|c| c.id == id).unwrap().clone()
}

/// Asserts a refused update names `prop` and changed nothing.
async fn assert_update_refused(
    router: &axum::Router,
    handle: &FixtureHandle,
    id: &str,
    patch: Value,
    prop: &str,
) {
    let before = stored(handle, id);
    let r = update(router, id, patch.clone()).await;
    let err = &r["notUpdated"][id];
    assert_eq!(err["type"], "invalidProperties", "patch {patch}: {r}");
    assert_eq!(err["properties"], json!([prop]), "patch {patch}: {r}");
    assert_eq!(stored(handle, id), before, "refused patch {patch} wrote");
}

#[tokio::test]
async fn card_projects_every_stored_field() {
    let (app, _) = app();
    let c = card(&app, "contact-full").await;
    assert_eq!(c["created"], "2025-12-01T10:00:00Z");
    assert_eq!(c["updated"], "2025-12-02T10:00:00Z");

    assert_eq!(
        c["emails"],
        json!({
            "e1": { "@type": "EmailAddress", "address": "ada@work.example",
                    "contexts": { "work": true }, "pref": 1 },
            "e2": { "@type": "EmailAddress", "address": "ada@home.example",
                    "contexts": { "private": true } },
            "e3": { "@type": "EmailAddress", "address": "ada@club.example",
                    "label": "chess club" },
        })
    );
    assert_eq!(
        c["phones"],
        json!({
            "p1": { "@type": "Phone", "number": "+1111", "features": { "mobile": true }, "pref": 1 },
            "p2": { "@type": "Phone", "number": "+2222", "contexts": { "private": true } },
            "p3": { "@type": "Phone", "number": "+3333", "label": "evening" },
        })
    );
    assert_eq!(
        c["organizations"],
        json!({
            "o0001": { "@type": "Organization", "name": "Analytical Engines" },
            "o0002": { "@type": "Organization", "name": "" },
        })
    );
    assert_eq!(
        c["titles"],
        json!({
            "t0001": { "@type": "Title", "kind": "title", "name": "Programmer", "organizationId": "o0001" },
            "t0002": { "@type": "Title", "kind": "title", "name": "Countess", "organizationId": "o0002" },
        })
    );
    assert_eq!(
        c["addresses"],
        json!({
            "a1": {
                "@type": "Address",
                "components": [
                    { "@type": "AddressComponent", "kind": "name", "value": "1 Example St" },
                    { "@type": "AddressComponent", "kind": "name", "value": "Flat 2" },
                    { "@type": "AddressComponent", "kind": "locality", "value": "London" },
                    { "@type": "AddressComponent", "kind": "region", "value": "England" },
                    { "@type": "AddressComponent", "kind": "postcode", "value": "N1" },
                    { "@type": "AddressComponent", "kind": "country", "value": "UK" },
                ],
                "isOrdered": false,
                "full": "1 Example St, Flat 2, London",
                "contexts": { "private": true },
                "pref": 1,
            },
            "a2": {
                "@type": "Address",
                "components": [
                    { "@type": "AddressComponent", "kind": "locality", "value": "Oslo" },
                ],
                "isOrdered": false,
                "contexts": { "billing": true },
            },
            "a3": {
                "@type": "Address",
                "components": [
                    { "@type": "AddressComponent", "kind": "locality", "value": "Bergen" },
                ],
                "isOrdered": false,
                "contexts": { "summer": true },
            },
        })
    );
    assert_eq!(
        c["media"],
        json!({ "p1": { "@type": "Media", "kind": "photo", "uri": "https://example.test/ada.jpg" } })
    );
    assert_eq!(
        c["notes"],
        json!({ "n1": { "@type": "Note", "note": "first programmer" } })
    );

    // A contact with nothing but a name and one address emits no empty maps.
    let plain = card(&app, "contact-plain").await;
    for absent in [
        "phones",
        "organizations",
        "titles",
        "addresses",
        "media",
        "notes",
    ] {
        assert!(plain.get(absent).is_none(), "{absent} emitted: {plain}");
    }
}

/// Echoing every property of the served card back as a whole-value
/// update changes nothing: the codec is its own inverse, and the parts
/// JMAP cannot see (email display name, department) are carried.
#[tokio::test]
async fn whole_card_echo_is_a_no_op() {
    let (app, handle) = app();
    let before = stored(&handle, "contact-full");
    let c = card(&app, "contact-full").await;
    let mut patch = serde_json::Map::new();
    for k in [
        "name",
        "emails",
        "phones",
        "organizations",
        "titles",
        "addresses",
        "notes",
        "media",
    ] {
        patch.insert(k.into(), c[k].clone());
    }
    let r = update(&app, "contact-full", Value::Object(patch)).await;
    assert!(r["updated"].get("contact-full").is_some(), "{r}");
    assert_eq!(stored(&handle, "contact-full"), before);
    assert_eq!(before.emails[0].name.as_deref(), Some("Ada (work)"));
    assert_eq!(before.organizations[0].department.as_deref(), Some("R&D"));
}

#[tokio::test]
async fn private_address_label_is_canonicalized_only_when_addresses_are_written() {
    let handles = handles();
    let app = routes::router(routes::AppState::for_test(handles.clone()));
    let result = create(
        &app,
        json!({
            "addressBookIds": { "cf-default": true },
            "addresses": { "a1": { "full": "Bergen", "label": "private" } },
        }),
    )
    .await;
    let id = result["created"]["k"]["id"].as_str().unwrap();
    let addresses = card(&app, id).await["addresses"].clone();
    assert_eq!(addresses["a1"]["contexts"], json!({ "private": true }));

    let result = update(&app, id, json!({ "name": { "full": "Renamed" } })).await;
    assert!(result["updated"].get(id).is_some(), "{result}");
    assert_eq!(
        stored(&handles.fixture, id).addresses[0].label.as_deref(),
        Some("private")
    );
    let response = people::router(people::AppState::for_test(handles.clone()))
        .oneshot(
            Request::get(format!("/v1/people/{id}?personFields=addresses"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let person: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(person["addresses"][0]["type"], "private");

    let result = update(&app, id, json!({ "addresses": addresses })).await;
    assert!(result["updated"].get(id).is_some(), "{result}");
    assert_eq!(
        stored(&handles.fixture, id).addresses[0].label.as_deref(),
        Some("home")
    );
}

/// Exercise the indexed maps and values accepted by ContactCard/set:
/// `e0`-keyed maps, `contexts` `private` / `work`, phone `features`,
/// free-text `label`, `pref: 1`, `o0` / `t0` organization keys with a
/// `kind: title` Title, `name` street components, `full`, a photo media
/// entry. Every value is stored, in order.
#[tokio::test]
async fn contact_card_set_create_with_indexed_keys_is_stored() {
    let (app, handle) = app();
    let emails: serde_json::Map<String, Value> = (0..11)
        .map(|i| {
            (
                format!("e{i}"),
                json!({ "@type": "EmailAddress", "address": format!("x{i}@example.com") }),
            )
        })
        .collect();
    let mut emails = emails;
    emails.insert(
        "e0".into(),
        json!({ "@type": "EmailAddress", "address": "x0@example.com",
                "contexts": { "private": true }, "pref": 1 }),
    );
    emails.insert(
        "e1".into(),
        json!({ "@type": "EmailAddress", "address": "x1@example.com", "label": "personal project" }),
    );
    let r = create(
        &app,
        json!({
            "@type": "Card",
            "kind": "individual",
            "addressBookIds": { "cf-default": true },
            "name": { "@type": "Name", "full": "Grace Hopper" },
            "emails": emails,
            "phones": {
                "p0": { "@type": "Phone", "number": "+1", "features": { "mobile": true } },
                "p1": { "@type": "Phone", "number": "+2", "contexts": { "work": true }, "pref": 1 },
            },
            "organizations": {
                "o0": { "@type": "Organization", "name": "Navy" },
                "o1": { "@type": "Organization", "name": "Remington Rand" },
            },
            "titles": {
                "t0": { "@type": "Title", "name": "Rear Admiral", "kind": "title", "organizationId": "o0" },
            },
            "addresses": {
                "a0": {
                    "@type": "Address",
                    "components": [
                        { "@type": "AddressComponent", "kind": "name", "value": "1 Pier" },
                        { "@type": "AddressComponent", "kind": "name", "value": "Dock 3" },
                        { "@type": "AddressComponent", "kind": "postcode", "value": "22202" },
                    ],
                    "isOrdered": false,
                    "contexts": { "work": true },
                    "full": "1 Pier, Dock 3",
                    "pref": 1,
                },
            },
            "notes": { "n0": { "@type": "Note", "note": "COBOL" } },
            "media": { "photo": { "@type": "Media", "kind": "photo",
                                  "uri": "data:image/png;base64,iVBORw0KGgo=" } },
        }),
    )
    .await;
    let id = r["created"]["k"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("not created: {r}"))
        .to_string();
    let c = stored(&handle, &id);

    // Numeric key order, not lexical: e10 sorts after e2.
    let addrs: Vec<&str> = c.emails.iter().map(|e| e.address.as_str()).collect();
    let want: Vec<String> = (0..11).map(|i| format!("x{i}@example.com")).collect();
    assert_eq!(addrs, want);
    assert_eq!(c.emails[0].label.as_deref(), Some("home"));
    assert!(c.emails[0].primary);
    assert_eq!(c.emails[1].label.as_deref(), Some("personal project"));
    assert!(c.emails[1..].iter().all(|e| !e.primary));

    assert_eq!(c.phones[0].kind.as_deref(), Some("mobile"));
    assert!(!c.phones[0].primary);
    assert_eq!(c.phones[1].kind.as_deref(), Some("work"));
    assert!(c.phones[1].primary);

    assert_eq!(c.organizations.len(), 2);
    assert_eq!(c.organizations[0].name.as_deref(), Some("Navy"));
    assert_eq!(c.organizations[0].title.as_deref(), Some("Rear Admiral"));
    assert_eq!(c.organizations[1].name.as_deref(), Some("Remington Rand"));
    assert_eq!(c.organizations[1].title, None);

    let a = &c.addresses[0];
    assert_eq!(a.street.as_deref(), Some("1 Pier\nDock 3"));
    assert_eq!(a.postal_code.as_deref(), Some("22202"));
    assert_eq!(a.formatted.as_deref(), Some("1 Pier, Dock 3"));
    assert_eq!(a.label.as_deref(), Some("work"));
    assert!(a.primary);

    assert_eq!(c.notes.as_deref(), Some("COBOL"));
    assert_eq!(
        c.photo,
        Some(ContactPhoto::inline(b"\x89PNG\r\n\x1a\n".to_vec(), "image/png").unwrap())
    );
    let served = card(&app, &id).await;
    let uri = served["media"]["p1"]["uri"].as_str().unwrap();
    assert!(uri.starts_with("data:image/png;base64,"), "{uri}");
}

/// A title with no `organizationId` is a title-only organization, and an
/// empty organization name reads back as none; both round-trip.
#[tokio::test]
async fn title_only_organization_round_trips() {
    let (app, handle) = app();
    let r = update(
        &app,
        "contact-plain",
        json!({
            "organizations": null,
            "titles": { "t1": { "@type": "Title", "name": "Freelancer" } },
        }),
    )
    .await;
    assert!(r["updated"].get("contact-plain").is_some(), "{r}");
    let c = stored(&handle, "contact-plain");
    assert_eq!(c.organizations.len(), 1);
    assert_eq!(c.organizations[0].name, None);
    assert_eq!(c.organizations[0].title.as_deref(), Some("Freelancer"));
    let served = card(&app, "contact-plain").await;
    assert_eq!(served["organizations"]["o0001"]["name"], "");
    assert_eq!(served["titles"]["t0001"]["organizationId"], "o0001");
}

/// A property the patch does not name is untouched, and a patch of one
/// half of organizations / titles keeps the other half.
#[tokio::test]
async fn update_leaves_unpatched_properties() {
    let (app, handle) = app();
    let before = stored(&handle, "contact-full");
    let r = update(
        &app,
        "contact-full",
        json!({
            "titles": {
                "t1": { "@type": "Title", "name": "Analyst", "organizationId": "o0001" },
            },
        }),
    )
    .await;
    assert!(r["updated"].get("contact-full").is_some(), "{r}");
    let after = stored(&handle, "contact-full");
    assert_eq!(after.organizations[0].title.as_deref(), Some("Analyst"));
    assert_eq!(after.organizations[0].department.as_deref(), Some("R&D"));
    assert_eq!(after.organizations[1].name, None);
    assert_eq!(after.organizations[1].title, None);
    assert_eq!(after.emails, before.emails);
    assert_eq!(after.phones, before.phones);
    assert_eq!(after.addresses, before.addresses);
    assert_eq!(after.photo, before.photo);
    assert_eq!(after.notes, before.notes);
}

#[tokio::test]
async fn sparse_patch_preserves_unmentioned_contact_data() {
    let fix = fixture::load(std::path::Path::new(
        "fixtures/jmap-contacts-sparse-patch.toml",
    ))
    .unwrap();
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let app = routes::router(routes::AppState::for_test(handles));

    let current = card(&app, "uppercase-photo").await;
    assert_eq!(current["media"]["p1"]["uri"], "data:image/png;base64,YQ==");
    assert_update_refused(
        &app,
        &handle,
        "uppercase-photo",
        json!({ "media": { "p1": { "kind": "photo", "uri": "data:image/png;charset=utf-8;base64,YQ==" } } }),
        "media",
    )
    .await;

    let mut moved = stored(&handle, "uppercase-photo");
    let result = update(
        &app,
        "uppercase-photo",
        json!({ "addressBookIds": { "cf-other": true } }),
    )
    .await;
    assert_eq!(result["updated"].get("uppercase-photo"), Some(&Value::Null));
    moved.folder_id = "cf-other".into();
    assert_eq!(stored(&handle, "uppercase-photo"), moved);

    for id in [
        "duplicate-emails",
        "duplicate-organizations",
        "uppercase-photo",
    ] {
        let mut expected = stored(&handle, id);
        expected.notes = Some("Edited note".into());
        let revision_update = if expected.updated_at.take().is_some() {
            json!({ "updated": null })
        } else {
            Value::Null
        };
        let result = update(
            &app,
            id,
            json!({ "notes": { "n1": { "note": "Edited note" } } }),
        )
        .await;
        assert_eq!(
            result["updated"].get(id),
            Some(&revision_update),
            "{id}: {result}"
        );
        assert_eq!(stored(&handle, id), expected, "{id}");
    }

    for (id, property) in [
        ("duplicate-emails", "emails"),
        ("duplicate-organizations", "organizations"),
    ] {
        let current = card(&app, id).await;
        assert_update_refused(
            &app,
            &handle,
            id,
            json!({ (property): current[property] }),
            property,
        )
        .await;
    }

    let result = update(
        &app,
        "empty-organization-name",
        json!({ "titles": { "t0001": { "name": "Analyst", "organizationId": "o0001" } } }),
    )
    .await;
    assert_eq!(
        result["updated"].get("empty-organization-name"),
        Some(&Value::Null)
    );
    let contact = stored(&handle, "empty-organization-name");
    assert_eq!(contact.organizations[0].title.as_deref(), Some("Analyst"));
    assert_eq!(
        contact.organizations[0].department.as_deref(),
        Some("Research")
    );
}

/// Email display name is carried by address; a changed address is a
/// removal plus an addition, so nothing carries to it.
#[tokio::test]
async fn email_name_carries_by_address_only() {
    let (app, handle) = app();
    let r = update(
        &app,
        "contact-full",
        json!({
            "emails": {
                "e1": { "@type": "EmailAddress", "address": "ada@new.example" },
                "e2": { "@type": "EmailAddress", "address": "ada@work.example", "pref": 1 },
            },
        }),
    )
    .await;
    assert!(r["updated"].get("contact-full").is_some(), "{r}");
    let c = stored(&handle, "contact-full");
    assert_eq!(c.emails[0].address, "ada@new.example");
    assert_eq!(c.emails[0].name, None);
    assert_eq!(c.emails[1].address, "ada@work.example");
    assert_eq!(c.emails[1].name.as_deref(), Some("Ada (work)"));
    assert_eq!(
        c.emails[1].label, None,
        "a label is visible to JMAP, not carried"
    );
}

/// Department is carried by organization name; renaming the
/// organization drops it.
#[tokio::test]
async fn department_carries_by_organization_name() {
    let (app, handle) = app();
    let r = update(
        &app,
        "contact-full",
        json!({
            "organizations": {
                "o1": { "@type": "Organization", "name": "Analytical Engines" },
                "o2": { "@type": "Organization", "name": "Difference Engines" },
            },
            "titles": null,
        }),
    )
    .await;
    assert!(r["updated"].get("contact-full").is_some(), "{r}");
    let c = stored(&handle, "contact-full");
    assert_eq!(c.organizations[0].department.as_deref(), Some("R&D"));
    assert_eq!(c.organizations[1].department, None);

    let r = update(
        &app,
        "contact-full",
        json!({ "organizations": { "o1": { "@type": "Organization", "name": "Renamed" } } }),
    )
    .await;
    assert!(r["updated"].get("contact-full").is_some(), "{r}");
    assert_eq!(
        stored(&handle, "contact-full").organizations[0].department,
        None
    );
}

/// Every value the model cannot hold is refused, naming the property,
/// and writes nothing.
#[tokio::test]
async fn unstorable_values_are_refused() {
    let (app, handle) = app();
    let id = "contact-full";
    let cases = [
        // pref is a rank; only 1 is modelled.
        (
            json!({ "emails": { "e1": { "address": "a@x", "pref": 2 } } }),
            "emails",
        ),
        // Two preferred entries in one list.
        (
            json!({ "emails": {
                "e1": { "address": "a@x", "pref": 1 },
                "e2": { "address": "b@x", "pref": 1 },
            } }),
            "emails",
        ),
        (
            json!({ "phones": {
                "p1": { "number": "+1", "pref": 1 },
                "p2": { "number": "+2", "pref": 1 },
            } }),
            "phones",
        ),
        (
            json!({ "addresses": {
                "a1": { "full": "x", "pref": 1 },
                "a2": { "full": "y", "pref": 1 },
            } }),
            "addresses",
        ),
        // Several contexts cannot be one label.
        (
            json!({ "emails": { "e1": { "address": "a@x",
                "contexts": { "work": true, "private": true } } } }),
            "emails",
        ),
        // Context plus label: two label sources.
        (
            json!({ "phones": { "p1": { "number": "+1",
                "contexts": { "work": true }, "label": "desk" } } }),
            "phones",
        ),
        // Address components with no slot.
        (
            json!({ "addresses": { "a1": { "components": [
                { "kind": "postOfficeBox", "value": "12" } ] } } }),
            "addresses",
        ),
        (
            json!({ "addresses": { "a1": { "components": [
                { "kind": "locality", "value": "A" },
                { "kind": "locality", "value": "B" } ] } } }),
            "addresses",
        ),
        // Organization units (no slot) and role titles.
        (
            json!({ "organizations": { "o1": { "name": "X",
                "units": [{ "name": "R&D" }] } } }),
            "organizations",
        ),
        (
            json!({ "titles": { "t1": { "name": "Chair", "kind": "role",
                "organizationId": "o0001" } } }),
            "titles",
        ),
        (
            json!({ "titles": { "t1": { "name": "Chair", "organizationId": "nope" } } }),
            "titles",
        ),
        // Media: a non-photo kind, two photos, a corrupt data: URI.
        (
            json!({ "media": { "m1": { "kind": "logo", "uri": "https://x/l.png" } } }),
            "media",
        ),
        (
            json!({ "media": {
                "m1": { "kind": "photo", "uri": "https://x/1.png" },
                "m2": { "kind": "photo", "uri": "https://x/2.png" },
            } }),
            "media",
        ),
        (
            json!({ "media": { "m1": { "kind": "photo", "uri": "data:image/png;base64,!!" } } }),
            "media",
        ),
        // A JSContact property with no slot.
        (
            json!({ "nicknames": { "k1": { "name": "Ada" } } }),
            "nicknames",
        ),
        (json!({ "nicknames": null }), "nicknames"),
        // A pointer below a stored map.
        (json!({ "emails/e1/pref": 1 }), "emails"),
    ];
    for (patch, prop) in cases {
        assert_update_refused(&app, &handle, id, patch, prop).await;
    }
}

/// A refused create mints nothing and stores nothing.
#[tokio::test]
async fn refused_create_stores_nothing() {
    let (app, handle) = app();
    let count = handle.read().unwrap().contacts.len();
    let r = create(
        &app,
        json!({
            "addressBookIds": { "cf-default": true },
            "emails": { "e0": { "address": "a@x", "pref": 3 } },
        }),
    )
    .await;
    assert_eq!(r["notCreated"]["k"]["type"], "invalidProperties", "{r}");
    assert_eq!(r["notCreated"]["k"]["properties"], json!(["emails"]));
    let r = create(
        &app,
        json!({ "addressBookIds": { "cf-default": true }, "uid": "client-chosen" }),
    )
    .await;
    assert_eq!(r["notCreated"]["k"]["properties"], json!(["uid"]), "{r}");
    assert_eq!(handle.read().unwrap().contacts.len(), count);

    // A well-formed create after the refusals still succeeds.
    let r = create(&app, json!({ "addressBookIds": { "cf-default": true } })).await;
    assert!(r["created"]["k"]["id"].is_string(), "{r}");
}

/// Clearing the photo with `media: null` stores none, and a write moves
/// the account state that `ContactCard/changes` reports.
#[tokio::test]
async fn photo_clear_is_a_recorded_update() {
    let (app, handle) = app();
    let state = call(
        &app,
        "ContactCard/get",
        json!({ "accountId": ACCOUNT, "ids": [] }),
    )
    .await["state"]
        .as_str()
        .unwrap()
        .to_string();
    let r = update(&app, "contact-full", json!({ "media": null })).await;
    assert!(r["updated"].get("contact-full").is_some(), "{r}");
    assert_eq!(stored(&handle, "contact-full").photo, None);
    let changes = call(
        &app,
        "ContactCard/changes",
        json!({ "accountId": ACCOUNT, "sinceState": state }),
    )
    .await;
    assert_eq!(changes["updated"], json!(["contact-full"]), "{changes}");
}

#[tokio::test]
async fn dates_sort_before_missing_values_and_echoed_revisions_clear_on_edit() {
    let (app, handle) = app();
    let first = "contact-full";
    let old = "2026-01-01T00:00:00Z";
    let earlier = "2026-01-02T00:00:00.12Z";
    let later = "2026-01-02T00:00:00.121Z";
    let updated = update(&app, first, json!({"created": old, "updated": earlier})).await;
    assert_eq!(updated["updated"].get(first), Some(&Value::Null));
    let updated = update(&app, "contact-plain", json!({"created": old})).await;
    assert_eq!(updated["updated"].get("contact-plain"), Some(&Value::Null));
    let book = stored(&handle, first).folder_id;
    let result = create(
        &app,
        json!({"addressBookIds": {book: true}, "created": old, "updated": later}),
    )
    .await;
    let second = result["created"]["k"]["id"].as_str().unwrap();
    let sort = json!([
        {"property": "created", "collation": "ignored"},
        {"property": "updated", "isAscending": false}
    ]);
    let result = call(
        &app,
        "ContactCard/query",
        json!({"accountId": ACCOUNT, "sort": sort, "limit": 2}),
    )
    .await;
    assert_eq!(result["ids"], json!([second, first]));
    let result = call(
        &app,
        "ContactCard/query",
        json!({"accountId": ACCOUNT, "sort": sort, "anchor": second, "anchorOffset": 1, "limit": 1}),
    )
    .await;
    assert_eq!(result["ids"], json!([first]));

    let result = update(
        &app,
        first,
        json!({"updated": earlier, "name": {"full": "Changed"}}),
    )
    .await;
    assert_eq!(result["updated"][first], json!({"updated": null}));
    let changed = card(&app, first).await;
    assert_eq!(changed["created"], old);
    assert!(changed.get("updated").is_none());
}

#[test]
fn lua_and_toml_contacts_load_the_same_dates() {
    let (.., handle) = app();
    let toml = stored(&handle, "contact-full");
    let lua = saehrimnir::lua::load_source(
        r#"
        fixture { name = "contact-dates" }
        account { id = "account-1", name = "test@example.com", is_personal = true }
        mailbox { id = "mbx-inbox", name = "Inbox", role = "inbox", sort_order = 0 }
        contact_folder { id = "cf-default", display_name = "Contacts" }
        contact {
            id = "contact-full", folder_id = "cf-default",
            created_at = "2025-12-01T11:00:00+01:00",
            updated_at = "2025-12-02T10:00:00Z"
        }
        contact { id = "undated", folder_id = "cf-default" }
        "#,
        "contact-dates",
    )
    .unwrap();
    assert_eq!(lua.contacts[0].created_at, toml.created_at);
    assert_eq!(lua.contacts[0].updated_at, toml.updated_at);
    assert_eq!(lua.contacts[1].created_at, None);
    assert_eq!(lua.contacts[1].updated_at, None);
}

#[tokio::test]
async fn date_bounds_filter_before_paging_and_exclude_missing_dates() {
    let (app, _) = app();
    let created = "2025-12-01T10:00:00Z";
    let updated = "2025-12-02T10:00:00.125Z";
    let result = update(&app, "contact-full", json!({"updated": updated})).await;
    assert_eq!(result["updated"]["contact-full"], Value::Null);

    for (filter, ids) in [
        (json!({"createdBefore": created}), json!([])),
        (json!({"updatedBefore": updated}), json!([])),
        (json!({"updatedAfter": updated}), json!(["contact-full"])),
        (json!({"text": "plain"}), json!(["contact-plain"])),
        (
            json!({
                "createdAfter": created,
                "createdBefore": "2025-12-01T10:00:00.01Z",
                "updatedBefore": "2025-12-02T10:00:00.126Z",
                "inAddressBook": "cf-default",
                "text": "ada"
            }),
            json!(["contact-full"]),
        ),
    ] {
        let result = call(
            &app,
            "ContactCard/query",
            json!({"accountId": ACCOUNT, "filter": filter, "limit": 1, "calculateTotal": true}),
        )
        .await;
        assert_eq!(result["ids"], ids, "{filter}");
        assert_eq!(result["total"], ids.as_array().unwrap().len(), "{filter}");
    }
}

#[tokio::test]
async fn scoped_search_composes_text_and_address_book_before_paging() {
    let (app, _) = app();
    for (book, expected) in [
        ("cf-default", json!(["contact-full"])),
        ("another-book", json!([])),
    ] {
        let result = call(
            &app,
            "ContactCard/query",
            json!({
                "accountId": ACCOUNT,
                "filter": {"operator": "AND", "conditions": [
                    {"text": "ADA"},
                    {"inAddressBook": book}
                ]},
                "limit": 1,
                "calculateTotal": true
            }),
        )
        .await;
        assert_eq!(result["ids"], expected);
        assert_eq!(result["total"], expected.as_array().unwrap().len());
    }
}

#[tokio::test]
async fn text_search_matches_card_content() {
    let (app, _) = app();
    for (text, expected) in [
        ("ANALYTICAL ENGINES", json!(["contact-full"])),
        ("Countess", json!(["contact-full"])),
        ("+2222", json!(["contact-full"])),
        ("OSLO", json!(["contact-full"])),
        ("Flat 2,", json!(["contact-full"])),
        ("first programmer", json!(["contact-full"])),
        ("chess club", json!(["contact-full"])),
        ("evening", json!(["contact-full"])),
        ("SUMM", json!(["contact-full"])),
        ("R&D", json!([])),
        ("mobile", json!([])),
        ("billing", json!([])),
        ("ada.jpg", json!([])),
        ("contact-full", json!([])),
    ] {
        let result = call(
            &app,
            "ContactCard/query",
            json!({"accountId": ACCOUNT, "filter": {"text": text}}),
        )
        .await;
        assert_eq!(result["ids"], expected, "{text}");
    }
}
