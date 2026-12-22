#![allow(clippy::unwrap_used)]

//! Google People API integration tests.
//!
//! Drives `/v1/people/me/connections` and `/v1/otherContacts`
//! against `fixtures/graph-contacts-small.toml` (whose contacts
//! tables already cover multiple email shapes) via
//! `Router::oneshot`.
//!
//! Covers the no-token bootstrap and paging via `nextPageToken`, the
//! same-token empty-delta contract, the unknown-token 410 recovery, the
//! `/v1/otherContacts` list and single read, field-mask enforcement,
//! `searchContacts`, `createContact`, the selected-field and
//! etag-guarded `updateContact`, the store-or-refuse write rule
//! (labels, preferences, addresses, organizations) and the photo verbs.
//! `fixtures/people-small.toml` adds a contact group and an other
//! contact; directory access permitted-empty vs refused runs against
//! `fixtures/people-directory-empty.toml`.

use std::path::Path;

use http::{Request, StatusCode};
use saehrimnir::web::Body;
use serde_json::Value;

use std::sync::Arc;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{carddav, fixture, graph, lua, people, routes, smtp};

fn router() -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    people::router(people::AppState::for_test(SharedHandles::for_test(fix)))
}

/// Two routers (people + routes) sharing one fixture handle. Used
/// to drive `/test/fixture/step` from the routes router and read
/// back via the People one. The dispatcher comes along for the
/// ride so change-script ops fire in the right order.
fn cross_protocol_routers(
    scenario_path: &str,
) -> (saehrimnir::web::Router, saehrimnir::web::Router) {
    let (fix, dispatcher) =
        lua::load_source_with_dispatcher(&std::fs::read_to_string(scenario_path).unwrap(), "@fxt")
            .unwrap();
    let mut shared_handles = SharedHandles::for_test(fix);
    shared_handles.dispatcher = Some(Arc::new(dispatcher));
    let people_state = people::AppState {
        shared: shared_handles.clone(),
    };
    let routes_state = routes::AppState {
        shared: shared_handles,
        submission_log: smtp::SubmissionLog::default(),
        base_url: "http://localhost".into(),
    };
    (people::router(people_state), routes::router(routes_state))
}

async fn body_json(resp: saehrimnir::web::Response) -> Value {
    let bytes = resp.into_body().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get(r: &saehrimnir::web::Router, uri: &str) -> (StatusCode, Value) {
    let resp = r
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = body_json(resp).await;
    (status, body)
}

#[tokio::test]
async fn get_single_person_returns_projection_and_404s_unknown() {
    let r = router();

    // GET accepts the full `people/{id}` resource name with its slash
    // encoded as `%2F`. The fixture is keyed by the bare id.
    let (status, v) = get(
        &r,
        "/v1/people/people%2Fcontact-001?personFields=names,emailAddresses",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["resourceName"], "people/contact-001");
    assert!(v["etag"].is_string());
    assert_eq!(v["names"][0]["displayName"], "Alice Anderson");
    assert_eq!(v["emailAddresses"][0]["value"], "alice@example.com");
    // The mask is enforced: unrequested fields are absent.
    assert!(v.get("metadata").is_none());

    // A bare id (older callers / hand-rolled requests) still resolves.
    let (status, v) = get(
        &r,
        "/v1/people/contact-001?personFields=names,emailAddresses",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["resourceName"], "people/contact-001");

    // Unknown resource name 404s.
    let (status, _) = get(&r, "/v1/people/people%2Fnope?personFields=names").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn single_get_reads_colons_in_a_listed_contact_id() {
    let fix = lua::load_source(
        r#"
        fixture { name = "colon" }
        account { id = "a", name = "test@example.com" }
        mailbox { id = "inbox", name = "Inbox", role = "inbox" }
        contact_folder { id = "cf", display_name = "Contacts" }
        contact { id = "team:ada:updateContact", folder_id = "cf", display_name = "Ada" }
        "#,
        "@colon",
    )
    .unwrap();
    let r = people::router(people::AppState::for_test(SharedHandles::for_test(fix)));
    let (_, list) = get(&r, "/v1/people/me/connections?personFields=names").await;
    let contact = &list["connections"][0];
    let name = contact["resourceName"].as_str().unwrap();
    assert_eq!(name, "people/team:ada:updateContact");
    for path in [name, "people/people%2Fteam%3Aada%3AupdateContact"] {
        let (status, person) = get(&r, &format!("/v1/{path}?personFields=names")).await;
        assert_eq!(status, StatusCode::OK, "{person}");
        assert_eq!(&person, contact);
    }
}

#[tokio::test]
async fn connections_initial_listing_returns_full_set_with_sync_token() {
    let r = router();
    let (status, v) = get(
        &r,
        "/v1/people/me/connections?personFields=names,emailAddresses,metadata&pageSize=100&requestSyncToken=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let conns = v["connections"].as_array().unwrap();
    assert_eq!(conns.len(), 4); // matches the four contacts in the fixture.
    assert!(v["nextSyncToken"].is_string());
    assert!(v["nextPageToken"].is_null());

    // Spot-check a contact projection.
    let first = &conns[0];
    assert!(
        first["resourceName"]
            .as_str()
            .unwrap()
            .starts_with("people/")
    );
    assert_eq!(first["metadata"]["deleted"], false);
    let emails = first["emailAddresses"].as_array().unwrap();
    assert!(!emails.is_empty());
    assert!(emails[0]["value"].is_string());
}

#[tokio::test]
async fn connections_paginates_with_next_page_token() {
    let r = router();
    let (status, page1) = get(
        &r,
        "/v1/people/me/connections?personFields=names&pageSize=2&requestSyncToken=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1["connections"].as_array().unwrap().len(), 2);
    let next = page1["nextPageToken"].as_str().unwrap().to_string();
    // Mid-page response carries no nextSyncToken (the token is
    // emitted on the final page only).
    assert!(page1["nextSyncToken"].is_null());

    let (status, page2) = get(
        &r,
        &format!("/v1/people/me/connections?personFields=names&pageSize=2&pageToken={next}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["connections"].as_array().unwrap().len(), 2);
    assert!(page2["nextPageToken"].is_null());
    assert!(page2["nextSyncToken"].is_string());

    // Across the two pages we see every contact id exactly once.
    let mut all_ids: Vec<String> = page1["connections"]
        .as_array()
        .unwrap()
        .iter()
        .chain(page2["connections"].as_array().unwrap().iter())
        .map(|c| c["resourceName"].as_str().unwrap().to_string())
        .collect();
    all_ids.sort();
    all_ids.dedup();
    assert_eq!(all_ids.len(), 4);
}

#[tokio::test]
async fn connections_with_current_sync_token_returns_empty_delta() {
    let r = router();
    // First call to grab the current sync token.
    let (_, v) = get(
        &r,
        "/v1/people/me/connections?personFields=names&pageSize=100&requestSyncToken=true",
    )
    .await;
    let token = v["nextSyncToken"].as_str().unwrap().to_string();

    // Second call with the same token: empty delta.
    let (status, follow) = get(
        &r,
        &format!("/v1/people/me/connections?personFields=names&pageSize=100&syncToken={token}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(follow["connections"].as_array().unwrap().len(), 0);
    assert_eq!(follow["nextSyncToken"], token);
}

#[tokio::test]
async fn connections_with_unknown_sync_token_returns_410_gone() {
    let r = router();
    let (status, v) = get(
        &r,
        "/v1/people/me/connections?personFields=names&syncToken=ancient-and-gone&pageSize=100",
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    let err = &v["error"];
    assert_eq!(err["code"], 410);
    assert!(err["message"].as_str().unwrap().contains("syncToken"));
    assert_eq!(err["errors"][0]["reason"], "expired");
}

#[tokio::test]
async fn other_contacts_returns_empty_list_with_sync_token() {
    let r = router();
    let (status, v) = get(
        &r,
        "/v1/otherContacts?readMask=names,emailAddresses&pageSize=100&requestSyncToken=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["otherContacts"].as_array().unwrap().len(), 0);
    assert_eq!(v["totalSize"], 0);
    assert!(v["nextSyncToken"].is_string());
}

#[tokio::test]
async fn other_contacts_unknown_sync_token_returns_410() {
    let r = router();
    let (status, _) = get(
        &r,
        "/v1/otherContacts?readMask=names&syncToken=evicted&pageSize=100",
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn connections_emits_metadata_deleted_tombstone_after_destroy() {
    // Regression: pre-fix, a known-but-stale syncToken returned a
    // The incremental list carries a Person tombstone with
    // `metadata.deleted: true` for each destroyed contact.
    let (people_r, routes_r) = cross_protocol_routers("fixtures/graph-contacts-incremental.lua");

    // Bootstrap: token-less call returns the seed three contacts
    // (the fixture's two declared contacts; step 1 is `new` which
    // adds contact-003, but we haven't stepped yet).
    let (status, bootstrap) = get(
        &people_r,
        "/v1/people/me/connections?personFields=names&pageSize=100&requestSyncToken=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let token = bootstrap["nextSyncToken"].as_str().unwrap().to_string();
    assert_eq!(bootstrap["connections"].as_array().unwrap().len(), 2);

    // Drive the change-script to apply the `delete` step (step 3)
    // which calls contact_destroy on contact-001. Steps 1 + 2 fire
    // in order before that.
    for _ in 0..3 {
        let resp = routes_r
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/test/fixture/step")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // Follow up with the saved token. Expect:
    // - contact-001 emitted as a tombstone (metadata.deleted=true)
    // - contact-002 emitted as updated (display_name changed)
    // - contact-003 emitted as created (added in step 1)
    let (status, follow) = get(
        &people_r,
        &format!(
            "/v1/people/me/connections?personFields=names,metadata&pageSize=100&syncToken={token}"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let conns = follow["connections"].as_array().unwrap();

    let tombstone = conns
        .iter()
        .find(|p| p["resourceName"] == "people/contact-001")
        .unwrap_or_else(|| panic!("expected tombstone for contact-001; got {conns:?}"));
    assert_eq!(
        tombstone["metadata"]["deleted"], true,
        "tombstone must carry metadata.deleted=true"
    );

    let live_002 = conns
        .iter()
        .find(|p| p["resourceName"] == "people/contact-002")
        .unwrap();
    assert_eq!(live_002["metadata"]["deleted"], false);

    let live_003 = conns
        .iter()
        .find(|p| p["resourceName"] == "people/contact-003")
        .unwrap();
    assert_eq!(live_003["metadata"]["deleted"], false);

    // nextSyncToken advances to the post-step state.
    let new_token = follow["nextSyncToken"].as_str().unwrap();
    assert_ne!(new_token, token);
}

async fn request(
    r: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: Body,
    content_type: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let resp = r.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let body = body_json(resp).await;
    (status, body)
}

#[tokio::test]
async fn update_contact_records_transition_and_returns_person() {
    let r = router();

    // Bootstrap to grab the seed sync token.
    let (_, bootstrap) = get(
        &r,
        "/v1/people/me/connections?personFields=names&pageSize=100&requestSyncToken=true",
    )
    .await;
    let token = bootstrap["nextSyncToken"].as_str().unwrap().to_string();

    // Prefetch the Person and use its CONTACT source etag as a PATCH
    // precondition.
    let (_, prefetch) = get(&r, "/v1/people/contact-001?personFields=metadata").await;
    let sources = prefetch["metadata"]["sources"].clone();
    assert_eq!(sources[0]["etag"], prefetch["etag"]);
    let body = Body::from(
        serde_json::to_vec(&serde_json::json!({
            "metadata": { "sources": sources },
            "phoneNumbers": [{ "value": "+1-555-0100" }],
            "organizations": [{ "name": "Hammerworks" }],
            "biographies": [{ "value": "prefers async" }],
        }))
        .unwrap(),
    );
    let (status, person) = request(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=phoneNumbers,organizations,biographies&personFields=metadata",
        body,
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(person["resourceName"], "people/contact-001");
    assert_eq!(person["metadata"]["deleted"], false);
    // The version moved with the content.
    assert_ne!(person["etag"], prefetch["etag"]);

    // The patched fields are durably stored: a fresh read-back through
    // get_person reflects the new phone / organization / notes.
    let (status, reread) = get(
        &r,
        "/v1/people/people%2Fcontact-001?personFields=names,phoneNumbers,organizations,biographies",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reread["phoneNumbers"][0]["value"], "+1-555-0100");
    assert_eq!(reread["organizations"][0]["name"], "Hammerworks");
    assert_eq!(reread["biographies"][0]["value"], "prefers async");

    // Delta walk: contact-001 surfaces in the updated set.
    let (status, follow) = get(
        &r,
        &format!(
            "/v1/people/me/connections?personFields=names,metadata&pageSize=100&syncToken={token}"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let conns = follow["connections"].as_array().unwrap();
    let entry = conns
        .iter()
        .find(|p| p["resourceName"] == "people/contact-001")
        .unwrap_or_else(|| panic!("expected contact-001 in delta; got {conns:?}"));
    assert_eq!(entry["metadata"]["deleted"], false);
    assert_ne!(follow["nextSyncToken"], Value::String(token));
}

#[tokio::test]
async fn update_contact_unknown_id_returns_404() {
    let r = router();
    let body = Body::from(b"{\"etag\":\"*\"}".to_vec());
    let (status, v) = request(
        &r,
        "PATCH",
        "/v1/people/people%2Fcontact-999:updateContact?updatePersonFields=phoneNumbers",
        body,
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

#[tokio::test]
async fn delete_contact_removes_and_emits_tombstone_in_delta() {
    let r = router();

    let (_, bootstrap) = get(
        &r,
        "/v1/people/me/connections?personFields=names&pageSize=100&requestSyncToken=true",
    )
    .await;
    let token = bootstrap["nextSyncToken"].as_str().unwrap().to_string();
    let initial = bootstrap["connections"].as_array().unwrap().len();

    let (status, _) = request(
        &r,
        "DELETE",
        "/v1/people/people%2Fcontact-002:deleteContact",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Bootstrap again (no token) to confirm contact-002 is gone.
    let (_, fresh) = get(
        &r,
        "/v1/people/me/connections?personFields=names&pageSize=100&requestSyncToken=true",
    )
    .await;
    assert_eq!(
        fresh["connections"].as_array().unwrap().len(),
        initial - 1,
        "contact-002 should be removed from the live list"
    );
    assert!(
        fresh["connections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["resourceName"] != "people/contact-002")
    );

    // Delta walk from the pre-delete token surfaces the tombstone.
    let (_, follow) = get(
        &r,
        &format!("/v1/people/me/connections?personFields=names&pageSize=100&syncToken={token}"),
    )
    .await;
    let tombstone = follow["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["resourceName"] == "people/contact-002")
        .unwrap_or_else(|| panic!("expected tombstone for contact-002 in delta"));
    assert_eq!(tombstone["metadata"]["deleted"], true);
}

#[tokio::test]
async fn delete_contact_unknown_id_returns_404() {
    let r = router();
    let (status, _) = request(
        &r,
        "DELETE",
        "/v1/people/people%2Fcontact-999:deleteContact",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unknown_path_falls_back_to_404_envelope() {
    let r = router();
    let (status, v) = get(&r, "/v1/people/me/findings").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], 404);
    assert_eq!(v["error"]["errors"][0]["reason"], "notFound");
}

// ── Multi-account (Stage 4: OAuth-scoped tokens) ────────────────────

fn multi_account_people_router(store: saehrimnir::oauth::TokenStore) -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/multi-account-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix).with_token_store(store);
    people::router(people::AppState { shared })
}

async fn get_with_bearer(
    router: &saehrimnir::web::Router,
    uri: &str,
    token: &str,
) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let v = body_json(resp).await;
    (status, v)
}

#[tokio::test]
async fn people_connections_scope_by_bearer_token() {
    let store = saehrimnir::oauth::TokenStore::default();
    let primary_token = store.mint("authorization_code", "account-primary");
    let secondary_token = store.mint("authorization_code", "account-secondary");

    let r = multi_account_people_router(store.clone());
    let (_, v) = get_with_bearer(
        &r,
        "/v1/people/me/connections?personFields=names",
        &primary_token,
    )
    .await;
    let conns = v["connections"].as_array().unwrap();
    assert_eq!(conns.len(), 1);
    assert_eq!(conns[0]["resourceName"], "people/contact-primary-001");

    let r = multi_account_people_router(store);
    let (_, v) = get_with_bearer(
        &r,
        "/v1/people/me/connections?personFields=names",
        &secondary_token,
    )
    .await;
    let conns = v["connections"].as_array().unwrap();
    assert_eq!(conns.len(), 1);
    assert_eq!(conns[0]["resourceName"], "people/contact-secondary-001");
}

#[tokio::test]
async fn people_update_cross_account_returns_404() {
    // A token bound to secondary cannot update primary's contact.
    let store = saehrimnir::oauth::TokenStore::default();
    let secondary_token = store.mint("authorization_code", "account-secondary");
    let r = multi_account_people_router(store);
    let resp = r
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/v1/people/people%2Fcontact-primary-001:updateContact?updatePersonFields=names")
                .header(
                    http::header::AUTHORIZATION,
                    format!("Bearer {secondary_token}"),
                )
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── Field masks, create, search, otherContacts get ───────────────────

/// Field masks the consumer's client sends, verbatim.
const CLIENT_PERSON_FIELDS: &str = "names,emailAddresses,phoneNumbers,addresses,organizations,photos,biographies,memberships,metadata";
const CLIENT_OTHER_CONTACTS_MASK: &str = "names,emailAddresses,phoneNumbers,metadata";

fn people_router() -> saehrimnir::web::Router {
    let fix = fixture::load(Path::new("fixtures/people-small.toml")).unwrap();
    people::router(people::AppState::for_test(SharedHandles::for_test(fix)))
}

async fn send_json(
    r: &saehrimnir::web::Router,
    method: &str,
    uri: &str,
    body: &serde_json::Value,
) -> (StatusCode, Value) {
    request(
        r,
        method,
        uri,
        Body::from(serde_json::to_vec(body).unwrap()),
        Some("application/json"),
    )
    .await
}

#[tokio::test]
async fn masks_are_required_validated_and_projected() {
    let r = people_router();
    for uri in [
        "/v1/people/me/connections",
        "/v1/people/contact-001",
        "/v1/otherContacts",
        "/v1/otherContacts/oc1",
        "/v1/people:searchContacts?query=ada",
    ] {
        let (status, v) = get(&r, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} without a mask");
        assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");
    }
    let (status, _) = get(&r, "/v1/people/contact-001?personFields=names,shoeSize").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // The other-contacts LIST takes only its documented subset.
    let (status, _) = get(&r, "/v1/otherContacts?readMask=names,organizations").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, v) = get(&r, "/v1/people/contact-001?personFields=phoneNumbers").await;
    assert_eq!(status, StatusCode::OK);
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["etag", "phoneNumbers", "resourceName"]);

    // Exercise the full field mask on every supported route.
    let (status, v) = get(
        &r,
        &format!("/v1/people/me/connections?personFields={CLIENT_PERSON_FIELDS}&pageSize=1000"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v["connections"][0]["memberships"][0]["contactGroupMembership"]["contactGroupResourceName"],
        "contactGroups/friends"
    );
    let (status, v) = get(
        &r,
        &format!("/v1/otherContacts?readMask={CLIENT_OTHER_CONTACTS_MASK}&pageSize=1000"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["otherContacts"][0]["resourceName"], "otherContacts/oc1");
}

/// Walk all pages without `syncToken` or `requestSyncToken`, keeping
/// the same field mask and page size and passing the returned
/// `pageToken`. Every contact arrives exactly once. A token the mock
/// never issued is refused rather than restarting the walk.
#[tokio::test]
async fn connections_full_page_walk_without_sync_token() {
    let r = router();
    let mut seen = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let base =
            format!("/v1/people/me/connections?personFields={CLIENT_PERSON_FIELDS}&pageSize=3");
        let uri = match &token {
            Some(t) => format!("{base}&pageToken={t}"),
            None => base,
        };
        let (status, v) = get(&r, &uri).await;
        assert_eq!(status, StatusCode::OK);
        for c in v["connections"].as_array().unwrap() {
            seen.push(c["resourceName"].as_str().unwrap().to_string());
        }
        match v["nextPageToken"].as_str() {
            Some(t) => token = Some(t.to_string()),
            None => break,
        }
    }
    assert_eq!(
        seen,
        [
            "people/contact-001",
            "people/contact-002",
            "people/contact-003",
            "people/contact-100"
        ]
    );
    let (status, _) = get(
        &r,
        "/v1/people/me/connections?personFields=names&pageToken=garbage",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn other_contact_get_reads_back_with_full_person_fields() {
    let r = people_router();
    let (status, v) = get(
        &r,
        &format!("/v1/otherContacts/oc1?personFields={CLIENT_PERSON_FIELDS}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["resourceName"], "otherContacts/oc1");
    assert_eq!(v["emailAddresses"][0]["value"], "auto@example.test");
    assert_eq!(v["metadata"]["sources"][0]["type"], "OTHER_CONTACT");
    let (status, _) = get(&r, "/v1/otherContacts/nope?personFields=names").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn search_contacts_matches_phrase_prefixes_at_word_boundaries() {
    let r = people_router();
    let search =
        |q: &str| format!("/v1/people:searchContacts?query={q}&readMask={CLIENT_PERSON_FIELDS}");
    // Warmup: empty query succeeds with nothing.
    let (status, v) = get(&r, &search("")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["results"].as_array().unwrap().len(), 0);

    let names = |v: &Value| -> Vec<String> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["person"]["resourceName"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, v) = get(&r, &search("ada%20l")).await;
    assert_eq!(names(&v), ["people/contact-001"]);
    let (_, v) = get(&r, &search("LOVE")).await;
    assert_eq!(names(&v), ["people/contact-001"]);
    // Mid-word is not a match.
    let (_, v) = get(&r, &search("ovelace")).await;
    assert!(names(&v).is_empty());
    // Email and organization prefixes, both contacts.
    let (_, v) = get(&r, &search("engines")).await;
    assert_eq!(names(&v), ["people/contact-001", "people/contact-002"]);
    let (_, v) = get(&r, &search("charles%40")).await;
    assert_eq!(names(&v), ["people/contact-002"]);
    // Other contacts are not personal contacts.
    let (_, v) = get(&r, &search("auto")).await;
    assert!(names(&v).is_empty());

    // Google caps an oversized page instead of refusing it.
    let (status, v) = get(&r, &format!("{}&pageSize=31", search("ada"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&v), ["people/contact-001"]);
    let (status, _) = get(&r, &format!("{}&pageToken=x", search("ada"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get(
        &r,
        &format!("/v1/people:searchContacts?readMask={CLIENT_PERSON_FIELDS}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn create_contact_stores_every_field_and_reads_back() {
    let r = people_router();
    // Exercise creation with name parts, contact fields and group membership.
    let body = serde_json::json!({
        "names": [{ "givenName": "Mary Ann", "familyName": "van der Berg" }],
        "emailAddresses": [{ "value": "grace@navy.example" }],
        "phoneNumbers": [{ "value": "+15550001", "type": "work" }],
        "organizations": [{ "name": "Navy", "title": "Rear Admiral" }],
        "biographies": [{ "value": "COBOL" }],
        "memberships": [{ "contactGroupMembership": {
            "contactGroupResourceName": "contactGroups/friends"
        } }],
    });
    let (status, created) = send_json(
        &r,
        "POST",
        &format!("/v1/people:createContact?personFields={CLIENT_PERSON_FIELDS}"),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["resourceName"].as_str().unwrap().to_string();
    assert!(id.starts_with("people/mock-contact-"), "{id}");

    let (status, v) = get(&r, &format!("/v1/{id}?personFields={CLIENT_PERSON_FIELDS}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v, created);
    assert_eq!(v["names"][0]["givenName"], "Mary Ann");
    assert_eq!(v["names"][0]["familyName"], "van der Berg");
    assert_eq!(v["phoneNumbers"][0]["type"], "work");
    assert_eq!(v["organizations"][0]["title"], "Rear Admiral");
    assert_eq!(v["biographies"][0]["value"], "COBOL");
    assert_eq!(
        v["memberships"][0]["contactGroupMembership"]["contactGroupResourceName"],
        "contactGroups/friends"
    );
    // An email with no label reads back with no label.
    assert!(v["emailAddresses"][0].get("type").is_none());

    // Searchable straight away.
    let (_, s) = get(&r, "/v1/people:searchContacts?query=berg&readMask=names").await;
    assert_eq!(s["results"][0]["person"]["resourceName"], id.as_str());
}

#[tokio::test]
async fn name_boundary_updates_change_the_etag_and_survive_same_display_writes() {
    let fix = fixture::load(Path::new("fixtures/jmap-contacts-model.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let people = people::router(people::AppState::for_test(shared.clone()));
    let carddav = carddav::router(carddav::AppState {
        shared: shared.clone(),
    });
    let graph = graph::router(graph::AppState::for_test(shared.clone()));
    let person = "/v1/people/contact-full?personFields=names,metadata";
    let update = "/v1/people/contact-full:updateContact?updatePersonFields=names&personFields=names,metadata";
    let revision = || shared.fixture.read().unwrap().contacts[0].updated_at;
    let original_revision = revision();
    assert!(original_revision.is_some());

    let (status, before) = get(&people, person).await;
    assert_eq!(status, StatusCode::OK);
    let (status, echo) = send_json(&people, "PATCH", update, &before).await;
    assert_eq!(status, StatusCode::OK, "{echo}");
    assert_eq!(echo, before);
    assert_eq!(revision(), original_revision);

    let mut body = echo;
    body["names"] = serde_json::json!([{ "familyName": "Ada Lovelace" }]);
    let (status, after) = send_json(&people, "PATCH", update, &body).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["names"][0]["displayName"], "Ada Lovelace");
    assert_eq!(after["names"][0]["familyName"], "Ada Lovelace");
    assert!(after["names"][0].get("givenName").is_none());
    assert_ne!(after["etag"], before["etag"]);
    assert_eq!(revision(), None);
    assert_eq!(get(&people, person).await, (StatusCode::OK, after.clone()));

    let resp = carddav
        .oneshot(
            Request::put("/addressbooks/account-1/cf-default/contact-full.vcf")
                .header("content-type", "text/vcard")
                .body(Body::from(
                    "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-full\r\nFN:Ada Lovelace\r\nEND:VCARD\r\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(get(&people, person).await.1["names"], after["names"]);

    for display in ["Someone Else", "Ada Lovelace"] {
        let (status, body) = send_json(
            &graph,
            "PATCH",
            "/v1.0/me/contacts/contact-full",
            &serde_json::json!({"displayName": display}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, restored) = get(&people, person).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restored["names"], before["names"]);
}

#[tokio::test]
async fn people_name_writes_preserve_fetched_spelling_and_refuse_conflicts() {
    let app = people_router();
    let create = "/v1/people:createContact";
    let (status, refused) = send_json(
        &app,
        "POST",
        create,
        &serde_json::json!({
            "names": [{"givenName": "Ada", "familyName": "Lovelace", "displayName": "Grace Hopper"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    let (status, before) = send_json(
        &app,
        "POST",
        create,
        &serde_json::json!({
            "names": [{"displayName": "Ada  Lovelace"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["names"][0]["givenName"], "Ada");
    assert_eq!(before["names"][0]["familyName"], "Lovelace");
    let person = before["resourceName"].as_str().unwrap();
    let update = format!("/v1/{person}:updateContact?updatePersonFields=names");
    assert_eq!(
        send_json(&app, "PATCH", &update, &before).await,
        (StatusCode::OK, before.clone())
    );

    let mut conflict = before.clone();
    conflict["names"][0]["givenName"] = serde_json::json!("Grace");
    let (status, body) = send_json(&app, "PATCH", &update, &conflict).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, after) = get(&app, &format!("/v1/{person}?personFields=names")).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["names"], before["names"]);
    assert_eq!(after["etag"], before["etag"]);
}

#[tokio::test]
async fn writes_refuse_what_the_fixture_cannot_store() {
    let r = people_router();
    let refused = [
        // Address parts the model has no slot for.
        serde_json::json!({ "addresses": [{ "city": "Arlington", "poBox": "12" }] }),
        serde_json::json!({ "addresses": [{ "city": "Arlington", "extendedAddress": "Apt 2" }] }),
        serde_json::json!({ "addresses": [{ "city": "Arlington", "countryCode": "US" }] }),
        serde_json::json!({ "addresses": [{ "type": "home" }] }),
        // Two preferred entries in one field.
        serde_json::json!({ "emailAddresses": [
            { "value": "a@b.example", "metadata": { "sourcePrimary": true } },
            { "value": "c@d.example", "metadata": { "sourcePrimary": true } },
        ] }),
        serde_json::json!({ "addresses": [
            { "city": "A", "metadata": { "sourcePrimary": true } },
            { "city": "B", "metadata": { "sourcePrimary": true } },
        ] }),
        // A preference on a field with no preference slot.
        serde_json::json!({ "organizations": [{
            "name": "A", "metadata": { "sourcePrimary": true }
        }] }),
        serde_json::json!({ "emailAddresses": [{
            "value": "a@b.example", "metadata": { "sourcePrimary": "yes" }
        }] }),
        serde_json::json!({ "organizations": [{ "name": "A", "location": "B" }] }),
        // Photos are written as bytes, never on create.
        serde_json::json!({ "photos": [{ "url": "https://example.test/a.jpg" }] }),
        // Every other output-only content field carrying anything,
        // including shapes that are not an empty list.
        serde_json::json!({ "coverPhotos": [{ "url": "https://example.test/c.jpg" }] }),
        serde_json::json!({ "ageRanges": [{ "ageRange": "TWENTY_ONE_OR_OLDER" }] }),
        serde_json::json!({ "skills": [{ "value": "Rust" }] }),
        serde_json::json!({ "coverPhotos": [{}] }),
        serde_json::json!({ "coverPhotos": {} }),
        serde_json::json!({ "coverPhotos": "" }),
        serde_json::json!({ "names": [{ "givenName": "A", "middleName": "B" }] }),
        serde_json::json!({ "names": [{ "unstructuredName": "Ada" }] }),
        serde_json::json!({ "memberships": [{ "contactGroupMembership": {
            "contactGroupResourceName": "contactGroups/nope"
        } }] }),
        serde_json::json!({ "birthdays": [{ "text": "1906-12-09" }] }),
        // A wrongly-typed value under a stored key is refused, not read
        // as absent.
        serde_json::json!({ "organizations": [{ "name": 42 }] }),
        serde_json::json!({ "biographies": [{ "value": false }] }),
        serde_json::json!({ "phoneNumbers": [{ "value": "+123", "type": [] }] }),
        // A misspelt field would otherwise mint an empty contact.
        serde_json::json!({ "emailAdresses": [{ "value": "a@b.example" }] }),
    ];
    for body in &refused {
        let (status, v) = send_json(&r, "POST", "/v1/people:createContact", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");
    }
    // Nothing was minted by a refusal.
    let (_, v) = get(&r, "/v1/people/me/connections?personFields=names").await;
    assert_eq!(v["connections"].as_array().unwrap().len(), 2);

    // Absent, null and [] say nothing; echoed bookkeeping is ignored.
    let quiet = serde_json::json!({
        "names": [{ "givenName": "Quiet" }],
        "coverPhotos": [], "ageRanges": null, "photos": [],
        "metadata": { "sources": [] }, "etag": "x", "resourceName": "people/x",
    });
    let (status, v) = send_json(&r, "POST", "/v1/people:createContact", &quiet).await;
    assert_eq!(status, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn unstructured_name_update_preserves_the_existing_name() {
    let r = people_router();
    let path = "/v1/people/contact-001?personFields=names,metadata";
    let (_, before) = get(&r, path).await;
    let mut body = before.clone();
    body["names"] = serde_json::json!([{ "unstructuredName": "Ada" }]);
    let (status, error) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=names",
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unstructuredName")
    );
    assert_eq!(get(&r, path).await, (StatusCode::OK, before));
}

#[tokio::test]
async fn update_writes_only_selected_fields_behind_the_etag() {
    let r = people_router();
    let (_, before) = get(
        &r,
        &format!("/v1/people/contact-001?personFields={CLIENT_PERSON_FIELDS}"),
    )
    .await;
    // PATCH selects only `biographies`, so the empty phone list leaves
    // stored phones intact.
    let mut body = before.clone();
    body["biographies"] = serde_json::json!([{ "value": "first programmer" }]);
    body["phoneNumbers"] = serde_json::json!([]);
    let (status, after) = send_json(
        &r,
        "PATCH",
        &format!(
            "/v1/people/contact-001:updateContact?updatePersonFields=biographies&personFields={CLIENT_PERSON_FIELDS}"
        ),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["biographies"][0]["value"], "first programmer");
    assert_eq!(after["phoneNumbers"], before["phoneNumbers"]);

    // The old token is now stale: a precondition failure a
    // client treats as a concurrency conflict.
    let (status, v) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=biographies",
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["errors"][0]["reason"], "failedPrecondition");
    assert_eq!(v["error"]["status"], "FAILED_PRECONDITION");

    // A source etag works alone and takes precedence over a top-level etag.
    let mut source_only = body.clone();
    source_only.as_object_mut().unwrap().remove("etag");
    let mut stale_source_fresh_top = body.clone();
    stale_source_fresh_top["etag"] = after["etag"].clone();
    for stale in [source_only, stale_source_fresh_top] {
        let (status, v) = send_json(
            &r,
            "PATCH",
            "/v1/people/contact-001:updateContact?updatePersonFields=biographies",
            &stale,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"]["errors"][0]["reason"], "failedPrecondition");
    }

    // A current token presented in a body describing another contact is
    // malformed, not a licence to write.
    let mut other = after.clone();
    other["metadata"]["sources"][0]["id"] = serde_json::json!("contact-002");
    let (status, v) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=biographies",
        &other,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");

    // No CONTACT source at all is malformed, not a conflict.
    let (status, v) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=biographies",
        &serde_json::json!({ "etag": after["etag"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");

    // An unknown updatePersonFields entry is refused.
    let (status, _) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=photos",
        &after,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

async fn create(r: &saehrimnir::web::Router, body: Value) -> Value {
    let (status, v) = send_json(
        r,
        "POST",
        &format!("/v1/people:createContact?personFields={CLIENT_PERSON_FIELDS}"),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}: {v}");
    v
}

/// Labels (`type`) and the writer's preference (`sourcePrimary`) are
/// stored and read back; `metadata.primary` marks exactly one entry per
/// list (the stored primary, else the first).
#[tokio::test]
async fn labelled_and_preferred_create_round_trips() {
    let r = people_router();
    let v = create(
        &r,
        serde_json::json!({
            "emailAddresses": [
                { "value": "home@x.example", "type": "home" },
                { "value": "work@x.example", "type": "work",
                  "metadata": { "sourcePrimary": true } },
            ],
            "phoneNumbers": [
                { "value": "+1", "type": "mobile" },
                { "value": "+2" },
            ],
        }),
    )
    .await;
    let emails = &v["emailAddresses"];
    assert_eq!(emails[0]["type"], "home");
    assert!(emails[0].get("metadata").is_none(), "{emails}");
    assert_eq!(emails[1]["type"], "work");
    assert_eq!(emails[1]["metadata"]["primary"], true);
    assert_eq!(emails[1]["metadata"]["sourcePrimary"], true);
    // No stored preference: the first is primary, none is sourcePrimary.
    let phones = &v["phoneNumbers"];
    assert_eq!(phones[0]["type"], "mobile");
    assert_eq!(phones[0]["metadata"]["primary"], true);
    assert!(phones[0]["metadata"].get("sourcePrimary").is_none());
    assert!(phones[1].get("type").is_none());
    assert!(phones[1].get("metadata").is_none());
}

#[tokio::test]
async fn address_round_trips_every_part() {
    let r = people_router();
    let v = create(
        &r,
        serde_json::json!({
            "addresses": [
                { "formattedValue": "1 Main St\nUnit 2, Springfield",
                  "streetAddress": "1 Main St\nUnit 2", "city": "Springfield",
                  "region": "IL", "postalCode": "62701", "country": "USA",
                  "type": "home", "formattedType": "Home" },
                { "city": "Oslo", "type": "work",
                  "metadata": { "sourcePrimary": true } },
            ],
        }),
    )
    .await;
    let a = &v["addresses"];
    assert_eq!(
        a[0],
        serde_json::json!({
            "formattedValue": "1 Main St\nUnit 2, Springfield",
            "streetAddress": "1 Main St\nUnit 2",
            "city": "Springfield",
            "region": "IL",
            "postalCode": "62701",
            "country": "USA",
            "type": "home",
        })
    );
    assert_eq!(a[1]["city"], "Oslo");
    assert_eq!(
        a[1]["metadata"],
        serde_json::json!({ "primary": true, "sourcePrimary": true })
    );
    let id = v["resourceName"].as_str().unwrap();
    let (_, again) = get(&r, &format!("/v1/{id}?personFields=addresses")).await;
    assert_eq!(again["addresses"], v["addresses"]);
}

#[tokio::test]
async fn several_organizations_round_trip_in_order() {
    let r = people_router();
    let orgs = serde_json::json!([
        { "name": "Navy", "title": "Rear Admiral", "department": "Computing" },
        { "title": "Lecturer" },
        { "name": "Remington Rand" },
    ]);
    let v = create(&r, serde_json::json!({ "organizations": orgs })).await;
    assert_eq!(v["organizations"], orgs);
}

/// Preference is judged on the MERGED contact: an update that marks a
/// new email primary must not leave two stored primaries.
#[tokio::test]
async fn update_with_two_source_primaries_is_refused() {
    let r = people_router();
    let (_, before) = get(
        &r,
        &format!("/v1/people/contact-001?personFields={CLIENT_PERSON_FIELDS}"),
    )
    .await;
    let mut body = before.clone();
    body["emailAddresses"] = serde_json::json!([
        { "value": "a@x.example", "metadata": { "sourcePrimary": true } },
        { "value": "b@x.example", "metadata": { "sourcePrimary": true } },
    ]);
    let (status, v) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContact?updatePersonFields=emailAddresses",
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");
    let (_, after) = get(
        &r,
        &format!("/v1/people/contact-001?personFields={CLIENT_PERSON_FIELDS}"),
    )
    .await;
    assert_eq!(after, before, "a refused update changes nothing");
}

/// A 1x1 PNG signature plus padding: enough for `ContactPhoto::sniff`.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUg==";

#[tokio::test]
async fn photo_upload_reads_back_moves_the_etag_and_deletes() {
    let r = people_router();
    let person = |r: &saehrimnir::web::Router| {
        let r = r.clone();
        async move {
            get(
                &r,
                &format!("/v1/people/contact-001?personFields={CLIENT_PERSON_FIELDS}"),
            )
            .await
            .1
        }
    };
    let before = person(&r).await;
    assert!(before.get("photos").is_none());

    // A client's request: bytes only, no personFields, no etag.
    let (status, v) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContactPhoto",
        &serde_json::json!({ "photoBytes": PNG_B64 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let url = format!("data:image/png;base64,{PNG_B64}");
    assert_eq!(v["person"]["photos"][0]["url"], url.as_str());

    let after = person(&r).await;
    assert_eq!(
        after["photos"],
        serde_json::json!([{ "url": url, "metadata": { "primary": true } }])
    );
    // A provided photo: no `default` key.
    assert!(after["photos"][0].get("default").is_none());
    assert_ne!(after["etag"], before["etag"], "the photo is in the etag");

    // personFields in the body projects the response.
    let (status, v) = send_json(
        &r,
        "PATCH",
        "/v1/people/contact-001:updateContactPhoto",
        &serde_json::json!({ "photoBytes": PNG_B64, "personFields": "photos" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let keys: Vec<&String> = v["person"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["etag", "photos", "resourceName"]);

    // Delete with personFields in the query.
    let (status, v) = request(
        &r,
        "DELETE",
        &format!("/v1/people/contact-001:deleteContactPhoto?personFields={CLIENT_PERSON_FIELDS}"),
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["person"].get("photos").is_none());
    let cleared = person(&r).await;
    assert!(cleared.get("photos").is_none());
    assert_eq!(cleared["etag"], before["etag"]);

    // No personFields: `{}`; a contact with no photo is a no-op success.
    let (status, v) = request(
        &r,
        "DELETE",
        "/v1/people/contact-001:deleteContactPhoto",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v, serde_json::json!({}));

    // Unknown contact: 404 on both verbs.
    let (status, _) = send_json(
        &r,
        "PATCH",
        "/v1/people/nope:updateContactPhoto",
        &serde_json::json!({ "photoBytes": PNG_B64 }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &r,
        "DELETE",
        "/v1/people/nope:deleteContactPhoto",
        Body::empty(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn photo_upload_refuses_non_image_and_bad_base64() {
    let r = people_router();
    for body in [
        serde_json::json!({ "photoBytes": "AQIDBA==" }),
        serde_json::json!({ "photoBytes": "not base64!" }),
        serde_json::json!({ "photoBytes": "" }),
        serde_json::json!({}),
        serde_json::json!({ "photoBytes": PNG_B64, "colour": "red" }),
    ] {
        let (status, v) = send_json(
            &r,
            "PATCH",
            "/v1/people/contact-001:updateContactPhoto",
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");
    }
    let (_, v) = get(&r, "/v1/people/contact-001?personFields=photos").await;
    assert!(v.get("photos").is_none());
}

/// A permitted account with no directory rows gets an empty page; an
/// account with no directory declaration and no rows is refused 403.
#[tokio::test]
async fn directory_permitted_empty_is_200_refused_is_403() {
    let fix = fixture::load(Path::new("fixtures/people-directory-empty.toml")).unwrap();
    let permitted = people::router(people::AppState::for_test(SharedHandles::for_test(fix)));
    for uri in [
        "/v1/people:listDirectoryPeople?readMask=names,emailAddresses",
        "/v1/people:searchDirectoryPeople?query=&readMask=names,emailAddresses",
        "/v1/people:searchDirectoryPeople?query=ada&readMask=names,emailAddresses",
    ] {
        let (status, v) = get(&permitted, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {v}");
        assert_eq!(v["people"], serde_json::json!([]), "{uri}");
        assert!(v.get("nextPageToken").is_none());
    }
    let refused = people_router();
    for uri in [
        "/v1/people:listDirectoryPeople?readMask=names",
        "/v1/people:searchDirectoryPeople?query=&readMask=names",
    ] {
        let (status, _) = get(&refused, uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
}

#[tokio::test]
async fn request_log_records_one_read_row_and_flat_write_bodies() {
    use serde_json::json;

    let fix = fixture::load(Path::new("fixtures/graph-contacts-small.toml")).unwrap();
    let shared = SharedHandles::for_test(fix);
    let r = people::router(people::AppState::for_test(shared.clone()));
    let path = "/v1/people/people%2Fcontact-001";
    let (status, person) = get(&r, &format!("{path}?personFields=names,metadata")).await;
    assert_eq!(status, StatusCode::OK);
    let rows = shared.request_log.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].command, format!("GET {path}"));
    assert_eq!(
        rows[0].detail,
        json!({"query": "personFields=names,metadata"})
    );

    let create_body = json!({"names": [{"givenName": "Robin"}]});
    let update_body = json!({"metadata": person["metadata"], "names": [{"givenName": "Alice"}]});
    let photo_body = json!({"photoBytes": PNG_B64});
    let large_photo = json!({"photoBytes": "A".repeat(4096)});
    let large_contact = json!({"biographies": [{"value": "x".repeat(4096)}]});
    let large_contact_marker = json!({"truncated": true, "size": large_contact.to_string().len()});
    let cases = [
        (
            "POST",
            "/v1/people:createContact?personFields=names",
            Some(create_body.clone()),
            json!({"body": create_body}),
        ),
        (
            "PATCH",
            "/v1/people/people%2Fcontact-001:updateContact?updatePersonFields=names",
            Some(update_body.clone()),
            json!({"updatePersonFields": "names", "body": update_body}),
        ),
        (
            "POST",
            "/v1/people:createContact?personFields=names",
            Some(large_contact.clone()),
            json!({"body": large_contact_marker}),
        ),
        (
            "PATCH",
            "/v1/people/people%2Fcontact-001:updateContact?updatePersonFields=biographies",
            Some(large_contact),
            json!({"updatePersonFields": "biographies", "body": large_contact_marker}),
        ),
        (
            "PATCH",
            "/v1/people/people%2Fcontact-001:updateContactPhoto",
            Some(photo_body.clone()),
            json!({"id": "contact-001", "body": photo_body}),
        ),
        (
            "PATCH",
            "/v1/people/people%2Fcontact-001:updateContactPhoto",
            Some(large_photo.clone()),
            json!({
                "id": "contact-001",
                "body": {"truncated": true, "size": large_photo.to_string().len()}
            }),
        ),
        (
            "POST",
            "/v1/people:createContact",
            None,
            json!({"body": null}),
        ),
        (
            "PATCH",
            "/v1/people/people%2Fcontact-001:updateContact?updatePersonFields=names",
            None,
            json!({"updatePersonFields": "names", "body": null}),
        ),
        (
            "DELETE",
            "/v1/people/people%2Fcontact-001:deleteContactPhoto",
            None,
            json!({"id": "contact-001"}),
        ),
        (
            "DELETE",
            "/v1/people/people%2Fcontact-001:deleteContact",
            None,
            json!({"id": "contact-001"}),
        ),
    ];
    for (method, uri, body, expected) in cases {
        shared.request_log.clear();
        let body = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
        request(&r, method, uri, body, Some("application/json")).await;
        let (path, query) = uri
            .split_once('?')
            .map_or((uri, None), |(p, q)| (p, Some(q)));
        let rows = shared.request_log.snapshot();
        assert_eq!(rows.len(), 2, "{method} {uri}");
        assert_eq!(rows[0].command, format!("{method} {path}"));
        assert_eq!(rows[1].command, rows[0].command);
        assert_eq!(rows[0].detail, json!({"query": query}));
        assert_eq!(rows[1].detail, expected);
    }

    shared.request_log.clear();
    let (status, _) = request(
        &r,
        "PATCH",
        "/v1/people/people%2Fcontact-001:updateContactPhoto",
        Body::empty(),
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let rows = shared.request_log.snapshot();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].detail, json!({"id": "contact-001"}));
}
