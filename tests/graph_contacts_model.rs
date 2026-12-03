#![allow(clippy::unwrap_used)]
//! Graph contact projection of the canonical contact model
//! (`fixtures/graph-contacts-model.toml`): emails, phone buckets,
//! `organizations[0]` as companyName / jobTitle / department, the three
//! address slots, and the carry rule for every part Graph cannot see.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::{fixture, graph, shared::FixtureHandle};

fn app() -> (axum::Router, FixtureHandle) {
    let fix = fixture::load(std::path::Path::new("fixtures/graph-contacts-model.toml")).unwrap();
    let handle = saehrimnir::shared::handle(fix);
    let app = graph::router(graph::AppState::for_test(Arc::clone(&handle)));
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

    // bifrost's clear: companyName + jobTitle null. organizations[0]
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
    // on an empty slot is a no-op (bifrost sends all three).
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
