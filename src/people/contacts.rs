//! People API contacts handlers.
//!
//! Projects fixture `Contact` entries into Google People API
//! `Person` resources. The People API has no folder concept, so
//! the projection collapses every `Contact` across every
//! `ContactFolder` into one flat connections list, ordered by the
//! contact's `id` lexicographically. Folder-scoped sync remains
//! visible through the existing Graph contacts surface.
//!
//! Reads scope to the bearer token's account through
//! `oauth::account_from_bearer` (primary for a missing or unknown
//! token). Besides connections: `GET /v1/people/{id}` (one Person, the
//! read `contact_get` and the pre-`updateContact` etag fetch drive;
//! `{id}:verb` custom-verb forms still route to PATCH / DELETE),
//! `GET /v1/otherContacts` and `/{id}`, `GET /v1/contactGroups`
//! (projects `[[contact_group]]` rows, and `memberships[]` on each
//! Person), `people:searchContacts` (phrase-prefix at word boundaries,
//! cursorless) and the directory verbs. Directory access is
//! `Fixture::directory_permitted`: refused is 403, permitted with no
//! people an empty page. A single contact is addressed as
//! `/v1/people/{id}[:verb]`; `fixture_contact_id` strips a `people/`
//! prefix in either spelling (plain or percent-encoded).
//!
//! Every Person carries `etag` and a CONTACT source etag, a content hash
//! of the unmasked projection (`person_etag`), so it moves with any
//! protocol's write. `updateContact` requires the presented etag to match
//! (400 `failedPrecondition` otherwise) and writes only the
//! `updatePersonFields` selection; `deleteContact` records
//! `contact_destroyed`, which the next delta emits as a tombstone.
//! `createContact` mints `mock-contact-<n>` in the default contact folder.
//!
//! Sync tokens piggy-back on `Fixture::state`. A follow-up call
//! with a token that matches the current state returns an empty
//! delta + the same token. A token the fixture doesn't recognize
//! (older than the seed or simply not one we ever issued) returns
//! HTTP 410 with the standard People error envelope. A token-free
//! connections walk pages via `pageToken`, which is the path the
//! Google client uses.
//!
//! Field masks are enforced, not echoed. Every Person-emitting
//! endpoint projects through `project`, keeping `resourceName` and
//! `etag` plus exactly the requested fields; a required mask that is
//! missing, or one naming a field outside the endpoint's vocabulary,
//! is 400 `INVALID_ARGUMENT`. Tombstones are never masked:
//! `metadata.deleted: true` is the only signal a deleted Person
//! carries.
//!
//! Writes (`createContact`, `updateContact`) store or refuse every
//! field they are handed, never drop one: `decode_write` returns 400
//! naming the first field the fixture `Contact` cannot hold. The photo
//! verbs (`updateContactPhoto`, `deleteContactPhoto`) store and clear
//! the contact's inline photo. See
//! `reference/protocols/people.md` § "Writes: store or
//! refuse" and § "Photos".

use std::collections::BTreeSet;

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{
    Contact, ContactAddress, ContactEmail, ContactNameParts, ContactOrganization, ContactPhone,
    ContactPhoto, Fixture, MutationDiff, OtherContact, carry_hidden, check_single_primary,
    effective_primary,
};

/// Resolve the request's bearer to the account it authorizes,
/// falling back to primary.
fn bearer_account(state: &AppState, headers: &HeaderMap) -> String {
    crate::oauth::account_from_bearer(&state.fixture(), &state.shared.token_store, headers)
}

/// People-API page size cap. We honour the request's `pageSize` but
/// never exceed this.
const MAX_PAGE_SIZE: usize = 1000;
const DEFAULT_PAGE_SIZE: usize = 100;
/// `people:searchContacts` page size: default 10, maximum 30.
const SEARCH_DEFAULT_PAGE_SIZE: usize = 10;
const SEARCH_MAX_PAGE_SIZE: usize = 30;

/// Every Person field a `personFields` / `readMask` may name (the
/// People API `Person` resource).
const PERSON_FIELDS: &[&str] = &[
    "addresses",
    "ageRanges",
    "biographies",
    "birthdays",
    "calendarUrls",
    "clientData",
    "coverPhotos",
    "emailAddresses",
    "events",
    "externalIds",
    "genders",
    "imClients",
    "interests",
    "locales",
    "locations",
    "memberships",
    "metadata",
    "miscKeywords",
    "names",
    "nicknames",
    "occupations",
    "organizations",
    "phoneNumbers",
    "photos",
    "relations",
    "sipAddresses",
    "skills",
    "urls",
    "userDefined",
];

/// `otherContacts.list` accepts only this `readMask` subset for the
/// CONTACT source. The single-resource `GET /v1/otherContacts/{id}`
/// takes the full `PERSON_FIELDS` vocabulary, because the client reads an
/// other-contact through the same `personFields` it uses for a
/// personal contact.
const OTHER_CONTACTS_LIST_FIELDS: &[&str] = &[
    "emailAddresses",
    "metadata",
    "names",
    "phoneNumbers",
    "photos",
];

/// Whether `key` is an output-only Person field that carries content:
/// in `PERSON_FIELDS`, not writable (`UPDATABLE_FIELDS`), and not
/// `metadata` (`ageRanges`, `coverPhotos`, `photos`, `skills`). A
/// `createContact` body carrying one with a value is refused.
/// `metadata`, `resourceName` and `etag` are bookkeeping a client
/// echoes from a read, so they are ignored instead.
fn is_output_only_content(key: &str) -> bool {
    key != "metadata" && PERSON_FIELDS.contains(&key) && !UPDATABLE_FIELDS.contains(&key)
}

/// Fields `updatePersonFields` may name (the writable Person fields).
const UPDATABLE_FIELDS: &[&str] = &[
    "addresses",
    "biographies",
    "birthdays",
    "calendarUrls",
    "clientData",
    "emailAddresses",
    "events",
    "externalIds",
    "genders",
    "imClients",
    "interests",
    "locales",
    "locations",
    "memberships",
    "miscKeywords",
    "names",
    "nicknames",
    "occupations",
    "organizations",
    "phoneNumbers",
    "relations",
    "sipAddresses",
    "urls",
    "userDefined",
];

/// Map an inbound People resource name onto the bare fixture contact id.
///
/// `serialize_person` projects each contact outward as
/// `resourceName: "people/{id}"`. The client keeps the slash
/// literal (`/v1/people/{id}[:verb]`, so the route captures the bare
/// id); older callers percent-encoded it (`/v1/people/people%2F{id}`),
/// which axum decodes back to `people/{id}`. Strip the `people/` prefix
/// (decoded or still-percent-encoded) so every form resolves the
/// contacts the read path serves. A bare id passes through unchanged.
fn fixture_contact_id(resource_name: &str) -> &str {
    resource_name
        .strip_prefix("people/")
        .or_else(|| resource_name.strip_prefix("people%2F"))
        .or_else(|| resource_name.strip_prefix("people%2f"))
        .unwrap_or(resource_name)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/people/me/connections", get(list_connections))
        .route("/v1/otherContacts", get(list_other_contacts))
        // An `otherContacts/{id}` get reads the resource name back with
        // the literal slash.
        .route("/v1/otherContacts/{id}", get(get_other_contact))
        // Address-book discovery lists contact groups. An account with
        // no declared groups gets an empty list.
        .route("/v1/contactGroups", get(list_contact_groups))
        // Custom-verb collection methods arrive as a single
        // `people:{verb}` segment under `/v1/`.
        .route("/v1/people:listDirectoryPeople", get(list_directory_people))
        .route(
            "/v1/people:searchDirectoryPeople",
            get(search_directory_people),
        )
        .route("/v1/people:searchContacts", get(search_contacts))
        .route("/v1/people:createContact", post(create_contact))
        // Per-person custom verbs (`{id}:updateContact`, ...) arrive as
        // one segment on `/v1/people/...`; the handlers pull the
        // `:verb` suffix off the captured `spec`.
        .route(
            "/v1/people/{spec}",
            get(get_person).patch(patch_person).delete(delete_person),
        )
}

// ── Field masks ─────────────────────────────────────────────────────

/// A parsed field mask. `None` at a call site means "every field"
/// (an optional mask that was not sent).
struct FieldMask(BTreeSet<String>);

/// Parse a comma-separated mask against `vocabulary`. A missing or
/// empty mask is a 400 when `required`, else "all fields". An entry
/// outside the vocabulary is a 400 naming it, as real People answers.
#[allow(clippy::result_large_err)]
fn parse_mask(
    raw: Option<&str>,
    param: &str,
    vocabulary: &[&str],
    required: bool,
) -> Result<Option<FieldMask>, Response> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty());
    let Some(raw) = raw else {
        if required {
            return Err(invalid_argument(&format!("{param} mask is required")));
        }
        return Ok(None);
    };
    let mut fields = BTreeSet::new();
    for part in raw.split(',') {
        let field = part.trim();
        if !vocabulary.contains(&field) {
            return Err(invalid_argument(&format!(
                "invalid {param}: unknown or unsupported field {field:?}"
            )));
        }
        fields.insert(field.to_string());
    }
    Ok(Some(FieldMask(fields)))
}

/// Keep `resourceName`, `etag` and the masked fields of a projected
/// Person. A field the mask names but the record does not hold is
/// simply absent, as on the real API.
fn project(mut person: Value, mask: Option<&FieldMask>) -> Value {
    let Some(mask) = mask else {
        return person;
    };
    if let Value::Object(obj) = &mut person {
        obj.retain(|k, _| k == "resourceName" || k == "etag" || mask.0.contains(k));
    }
    person
}

fn invalid_argument(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, message, "invalidArgument")
}

// ── Reads ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
struct GetParams {
    #[serde(default, rename = "personFields")]
    person_fields: Option<String>,
}

/// `GET /v1/people/{resourceName}` returns one Person and requires
/// `personFields`. The `{id}:verb` forms retain their PATCH and DELETE
/// handlers.
async fn get_person(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(spec): Path<String>,
    Query(params): Query<GetParams>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    if spec.contains(':') {
        return error(
            StatusCode::NOT_FOUND,
            &format!("v0 mock does not implement GET /v1/people/{spec}"),
            "notFound",
        );
    }
    let account_id = bearer_account(&state, &headers);
    state.shared.request_log.record_with_conn(
        "people",
        format!("GET /v1/people/{spec}"),
        json!({}),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "get_contact", {
        let spec = spec.clone();
        move |s| crate::lua::req_set_str(s, "contact_id", &spec)
    }) {
        return o;
    }
    let mask = match parse_mask(
        params.person_fields.as_deref(),
        "personFields",
        PERSON_FIELDS,
        true,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let id = fixture_contact_id(&spec);
    let fixture = state.fixture();
    match fixture.contacts_for(&account_id).find(|c| c.id == id) {
        Some(c) => ok_json(project(serialize_person(c), mask.as_ref())),
        None => error(
            StatusCode::NOT_FOUND,
            &format!("person people/{id} not found"),
            "notFound",
        ),
    }
}

/// `GET /v1/otherContacts/{id}` returns one auto-collected contact.
/// It requires `personFields`, as on a personal-contact GET.
async fn get_other_contact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<GetParams>,
) -> Response {
    let mask = match parse_mask(
        params.person_fields.as_deref(),
        "personFields",
        PERSON_FIELDS,
        true,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let account_id = bearer_account(&state, &headers);
    let resource_name = format!("otherContacts/{id}");
    let fixture = state.fixture();
    match fixture
        .other_contacts_for(&account_id)
        .find(|c| c.id == resource_name)
    {
        Some(c) => ok_json(project(serialize_other_contact(c), mask.as_ref())),
        None => error(
            StatusCode::NOT_FOUND,
            &format!("person {resource_name} not found"),
            "notFound",
        ),
    }
}

#[derive(Debug, Deserialize, Default)]
struct ListParams {
    #[serde(default, rename = "pageSize")]
    page_size: Option<usize>,
    #[serde(default, rename = "pageToken")]
    page_token: Option<String>,
    #[serde(default, rename = "syncToken")]
    sync_token: Option<String>,
    #[serde(default, rename = "personFields")]
    person_fields: Option<String>,
    #[serde(default, rename = "readMask")]
    read_mask: Option<String>,
}

async fn list_connections(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_connections", |s| {
        if let Some(t) = &params.sync_token {
            crate::lua::req_set_str(s, "sync_token", t)?;
        }
        if let Some(t) = &params.page_token {
            crate::lua::req_set_str(s, "page_token", t)?;
        }
        Ok(())
    }) {
        return o;
    }
    let mask = match parse_mask(
        params.person_fields.as_deref(),
        "personFields",
        PERSON_FIELDS,
        true,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let mask = mask.as_ref();

    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();

    // Sync-token paths:
    // - current state: empty delta + same token echoed back.
    // - known historical state: walk the change_log, emit
    //   created/updated contacts as full Persons and destroyed
    //   contacts as `metadata.deleted: true` tombstones, then
    //   emit the current state as `nextSyncToken`. A recovery
    //   branch only fires on 410, so a known token must produce
    //   an honest delta.
    // - unknown / evicted token: HTTP 410 with the
    //   `expired`-reason envelope.
    if params.sync_token.as_deref() == Some(fixture.state_for(&account_id)) {
        return ok_json(json!({
            "connections": [],
            "totalPeople": 0,
            "totalItems": 0,
            "nextSyncToken": fixture.state_for(&account_id),
        }));
    }
    if let Some(token) = params.sync_token.as_deref() {
        let Some(delta) = fixture.contact_delta_since_any(token, &account_id) else {
            return error(
                StatusCode::GONE,
                "syncToken expired or not recognised",
                "expired",
            );
        };
        let live_by_id: std::collections::HashMap<&str, &Contact> = fixture
            .contacts_for(&account_id)
            .map(|c| (c.id.as_str(), c))
            .collect();
        let mut connections: Vec<Value> = Vec::new();
        for id in delta.created.iter().chain(delta.updated.iter()) {
            if let Some(c) = live_by_id.get(id.as_str()) {
                connections.push(project(serialize_person(c), mask));
            }
        }
        for id in &delta.destroyed {
            connections.push(tombstone_person(id));
        }
        return ok_json(json!({
            "connections": connections,
            "totalPeople": connections.len(),
            "totalItems": connections.len(),
            "nextSyncToken": fixture.state_for(&account_id),
        }));
    }

    // Full listing: sort once (refs only), then
    // serialize the requested page slice.
    let mut sorted: Vec<&Contact> = fixture.contacts_for(&account_id).collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let total = sorted.len();
    let page_size = clamp_page_size(params.page_size);
    let offset = match page_offset(params.page_token.as_deref()) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    if offset > total {
        return error(
            StatusCode::BAD_REQUEST,
            "pageToken offset exceeds total",
            "badRequest",
        );
    }
    let end = (offset + page_size).min(total);
    let slice: Vec<Value> = sorted[offset..end]
        .iter()
        .map(|c| project(serialize_person(c), mask))
        .collect();
    let mut body = Map::new();
    body.insert("connections".into(), Value::Array(slice));
    body.insert("totalPeople".into(), Value::Number((total as u64).into()));
    body.insert("totalItems".into(), Value::Number((total as u64).into()));
    if end < total {
        body.insert(
            "nextPageToken".into(),
            Value::String(encode_page_token(end)),
        );
    } else {
        // Final page emits the syncToken; prior pages don't
        // (matches real People API).
        body.insert(
            "nextSyncToken".into(),
            Value::String(fixture.state_for(&account_id).to_string()),
        );
    }
    ok_json(Value::Object(body))
}

async fn list_other_contacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_other_contacts", |s| {
        if let Some(t) = &params.sync_token {
            crate::lua::req_set_str(s, "sync_token", t)?;
        }
        Ok(())
    }) {
        return o;
    }
    let mask = match parse_mask(
        params.read_mask.as_deref(),
        "readMask",
        OTHER_CONTACTS_LIST_FIELDS,
        true,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    if let Some(token) = params.sync_token.as_deref()
        && !is_known_state(&fixture, &account_id, token)
    {
        return error(
            StatusCode::GONE,
            "syncToken expired or not recognised",
            "expired",
        );
    }

    // Page the fixture-declared otherContacts corpus (auto-collected
    // addresses). Same pageSize / pageToken contract as connections;
    // the final page carries `nextSyncToken`, earlier pages a
    // `nextPageToken`.
    let mut sorted: Vec<&OtherContact> = fixture.other_contacts_for(&account_id).collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let total = sorted.len();
    let page_size = clamp_page_size(params.page_size);
    let offset = match page_offset(params.page_token.as_deref()) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    if offset > total {
        return error(
            StatusCode::BAD_REQUEST,
            "pageToken offset exceeds total",
            "badRequest",
        );
    }
    let end = (offset + page_size).min(total);
    let slice: Vec<Value> = sorted[offset..end]
        .iter()
        .map(|c| project(serialize_other_contact(c), mask.as_ref()))
        .collect();
    let mut body = Map::new();
    body.insert("otherContacts".into(), Value::Array(slice));
    body.insert("totalSize".into(), Value::Number((total as u64).into()));
    if end < total {
        body.insert(
            "nextPageToken".into(),
            Value::String(encode_page_token(end)),
        );
    } else {
        body.insert(
            "nextSyncToken".into(),
            Value::String(fixture.state_for(&account_id).to_string()),
        );
    }
    ok_json(Value::Object(body))
}

/// `GET /v1/contactGroups` - the Google People contact groups list.
/// Address-book discovery fetches this list. Groups are minimal
/// `{ resourceName, name }` projections and an empty list returns 200.
async fn list_contact_groups(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_contact_groups", |_| Ok(())) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let mut sorted: Vec<_> = fixture.contact_groups_for(&account_id).collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let total = sorted.len();
    let page_size = clamp_page_size(params.page_size);
    let offset = match page_offset(params.page_token.as_deref()) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    if offset > total {
        return error(
            StatusCode::BAD_REQUEST,
            "pageToken offset exceeds total",
            "badRequest",
        );
    }
    let end = (offset + page_size).min(total);
    let groups: Vec<Value> = sorted[offset..end]
        .iter()
        .map(|g| {
            json!({
                "resourceName": g.id,
                "name": g.name,
                "formattedName": g.name,
                "groupType": "USER_CONTACT_GROUP",
            })
        })
        .collect();
    let mut body = Map::new();
    body.insert("contactGroups".into(), Value::Array(groups));
    body.insert("totalItems".into(), Value::Number((total as u64).into()));
    if end < total {
        body.insert(
            "nextPageToken".into(),
            Value::String(encode_page_token(end)),
        );
    }
    ok_json(Value::Object(body))
}

#[derive(Debug, Deserialize, Default)]
struct DirectoryParams {
    #[serde(default, rename = "pageSize")]
    page_size: Option<usize>,
    #[serde(default, rename = "pageToken")]
    page_token: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default, rename = "readMask")]
    read_mask: Option<String>,
}

/// `GET /v1/people:listDirectoryPeople` - organization directory (GAL)
/// enumeration (the empty-query directory path). An account
/// `Fixture::directory_permitted` refuses answers 403
/// (`PermissionDenied`). A permitted account returns the directory
/// people (possibly none), paged by `pageSize` and `pageToken`.
async fn list_directory_people(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<DirectoryParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_directory_people", |_| Ok(())) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    directory_page(&fixture, &account_id, &params, None)
}

/// `GET /v1/people:searchDirectoryPeople` - directory search. Filters
/// the account's directory people by a case-insensitive substring over
/// display name / email / organization. An empty `query` (the
/// cache-priming warmup) matches everything. Refused accounts 403
/// under the same access rules as `listDirectoryPeople`.
async fn search_directory_people(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<DirectoryParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "search_directory_people", |s| {
        if let Some(q) = &params.query {
            crate::lua::req_set_str(s, "query", q)?;
        }
        Ok(())
    }) {
        return o;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let needle = params
        .query
        .as_deref()
        .map(str::to_lowercase)
        .filter(|q| !q.is_empty());
    directory_page(&fixture, &account_id, &params, needle.as_deref())
}

/// Shared directory pagination + 403-absence rule for
/// `listDirectoryPeople` / `searchDirectoryPeople`. `needle`, when set,
/// filters by a case-insensitive substring across the projected fields.
fn directory_page(
    fixture: &Fixture,
    account_id: &str,
    params: &DirectoryParams,
    needle: Option<&str>,
) -> Response {
    let mask = match parse_mask(params.read_mask.as_deref(), "readMask", PERSON_FIELDS, true) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    // Check access before search and paging. A permitted account with
    // no matching rows gets an empty page.
    if !fixture.directory_permitted(account_id) {
        return error(
            StatusCode::FORBIDDEN,
            "account has no organization directory",
            "forbidden",
        );
    }
    let mut sorted: Vec<_> = fixture
        .directory_people_for(account_id)
        .filter(|p| match needle {
            None => true,
            Some(n) => directory_matches(p, n),
        })
        .collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let total = sorted.len();
    let page_size = clamp_page_size(params.page_size);
    let offset = match page_offset(params.page_token.as_deref()) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    if offset > total {
        return error(
            StatusCode::BAD_REQUEST,
            "pageToken offset exceeds total",
            "badRequest",
        );
    }
    let end = (offset + page_size).min(total);
    let people: Vec<Value> = sorted[offset..end]
        .iter()
        .map(|p| project(serialize_directory_person(p), mask.as_ref()))
        .collect();
    let mut body = Map::new();
    body.insert("people".into(), Value::Array(people));
    if end < total {
        body.insert(
            "nextPageToken".into(),
            Value::String(encode_page_token(end)),
        );
    }
    ok_json(Value::Object(body))
}

fn directory_matches(p: &crate::fixture::DirectoryPerson, needle: &str) -> bool {
    p.display_name
        .as_deref()
        .is_some_and(|n| n.to_lowercase().contains(needle))
        || p.emails
            .iter()
            .any(|e| e.address.to_lowercase().contains(needle))
        || p.organizations.iter().any(|o| {
            o.name
                .as_deref()
                .is_some_and(|c| c.to_lowercase().contains(needle))
        })
}

#[derive(Debug, Deserialize, Default)]
struct SearchParams {
    #[serde(default)]
    query: Option<String>,
    #[serde(default, rename = "readMask")]
    read_mask: Option<String>,
    #[serde(default, rename = "pageSize")]
    page_size: Option<usize>,
    #[serde(default, rename = "pageToken")]
    page_token: Option<String>,
}

/// `GET /v1/people:searchContacts` - search the account's personal
/// contacts. The client issues an empty-query warmup first, then the real
/// query. A missing `query` is 400; an empty one is a successful
/// warmup with no results. Matching is the People rule: a
/// case-insensitive phrase prefix starting at a word boundary of a
/// name, email address, phone number or organization. The endpoint
/// does not page (`pageSize` 0 or absent means 10, at most 30, no
/// `nextPageToken`), so a `pageToken` is refused rather than silently
/// replaying page one.
async fn search_contacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "search_contacts", |s| {
        if let Some(q) = &params.query {
            crate::lua::req_set_str(s, "query", q)?;
        }
        Ok(())
    }) {
        return o;
    }
    let mask = match parse_mask(params.read_mask.as_deref(), "readMask", PERSON_FIELDS, true) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(query) = params.query.as_deref() else {
        return invalid_argument("query is required");
    };
    if params.page_token.is_some() {
        return invalid_argument("searchContacts does not page; pageToken is not accepted");
    }
    let page_size = match params.page_size {
        None | Some(0) => SEARCH_DEFAULT_PAGE_SIZE,
        // Google caps an oversized page rather than refusing it.
        Some(n) => n.min(SEARCH_MAX_PAGE_SIZE),
    };
    let needle = query.trim().to_lowercase();
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let results: Vec<Value> = if needle.is_empty() {
        Vec::new()
    } else {
        let mut matched: Vec<&Contact> = fixture
            .contacts_for(&account_id)
            .filter(|c| contact_matches_search(c, &needle))
            .collect();
        matched.sort_by(|a, b| a.id.cmp(&b.id));
        matched
            .into_iter()
            .take(page_size)
            .map(|c| json!({ "person": project(serialize_person(c), mask.as_ref()) }))
            .collect()
    };
    ok_json(json!({ "results": results }))
}

fn contact_matches_search(c: &Contact, needle: &str) -> bool {
    let fields = c
        .display_name
        .iter()
        .chain(c.emails.iter().map(|e| &e.address))
        .chain(c.phones.iter().map(|p| &p.number))
        .chain(c.organizations.iter().filter_map(|o| o.name.as_ref()));
    fields
        .into_iter()
        .any(|f| phrase_prefix_at_word_boundary(&f.to_lowercase(), needle))
}

/// True when `needle` is a prefix of `haystack` starting at its first
/// character or right after a non-alphanumeric one. `foo n` matches
/// `Foo Name`; `oo n` does not.
fn phrase_prefix_at_word_boundary(haystack: &str, needle: &str) -> bool {
    let mut prev_alnum = false;
    for (i, ch) in haystack.char_indices() {
        if !prev_alnum && haystack[i..].starts_with(needle) {
            return true;
        }
        prev_alnum = ch.is_alphanumeric();
    }
    false
}

/// Project an `OtherContact` into a People `Person`. otherContacts
/// carry only names / emails / phones / metadata, and their resource
/// name lives under `otherContacts/*` (the fixture id is the full
/// resource name).
fn serialize_other_contact(c: &OtherContact) -> Value {
    let mut obj = Map::new();
    obj.insert("resourceName".into(), Value::String(c.id.clone()));
    obj.insert("etag".into(), Value::String(format!("etag-{}", c.id)));
    // Live records only; see `serialize_person` on `deleted`.
    let mut metadata = Map::new();
    metadata.insert("deleted".into(), Value::Bool(false));
    metadata.insert(
        "sources".into(),
        Value::Array(vec![json!({ "type": "OTHER_CONTACT", "id": c.id })]),
    );
    obj.insert("metadata".into(), Value::Object(metadata));
    if let Some(name) = &c.display_name {
        obj.insert(
            "names".into(),
            Value::Array(vec![json!({ "displayName": name })]),
        );
    }
    obj.insert("emailAddresses".into(), emails_value(&c.emails));
    if !c.phones.is_empty() {
        obj.insert("phoneNumbers".into(), phones_value(&c.phones));
    }
    Value::Object(obj)
}

/// Project a `DirectoryPerson` into a People `Person` for the directory
/// endpoints (names / emails / phones / organizations read-mask).
fn serialize_directory_person(p: &crate::fixture::DirectoryPerson) -> Value {
    let mut obj = Map::new();
    obj.insert("resourceName".into(), Value::String(p.id.clone()));
    obj.insert("etag".into(), Value::String(format!("etag-{}", p.id)));
    // Live records only; see `serialize_person` on `deleted`.
    let mut metadata = Map::new();
    metadata.insert("deleted".into(), Value::Bool(false));
    metadata.insert(
        "sources".into(),
        Value::Array(vec![json!({ "type": "DIRECTORY", "id": p.id })]),
    );
    obj.insert("metadata".into(), Value::Object(metadata));
    if let Some(name) = &p.display_name {
        obj.insert(
            "names".into(),
            Value::Array(vec![json!({ "displayName": name })]),
        );
    }
    obj.insert("emailAddresses".into(), emails_value(&p.emails));
    if !p.phones.is_empty() {
        obj.insert("phoneNumbers".into(), phones_value(&p.phones));
    }
    if !p.organizations.is_empty() {
        obj.insert(
            "organizations".into(),
            organizations_value(&p.organizations),
        );
    }
    Value::Object(obj)
}

/// Mark a list's preference the way People does: `metadata.primary` on
/// exactly one entry of a non-empty list (the stored primary, else the
/// first), `metadata.sourcePrimary` only on an entry the contact source
/// itself prefers (a stored primary).
fn mark_primaries(entries: Vec<Map<String, Value>>, stored: &[bool]) -> Value {
    let effective = effective_primary(stored.iter().copied());
    Value::Array(
        entries
            .into_iter()
            .enumerate()
            .map(|(i, mut e)| {
                let mut meta = Map::new();
                if effective == Some(i) {
                    meta.insert("primary".into(), Value::Bool(true));
                }
                if stored[i] {
                    meta.insert("sourcePrimary".into(), Value::Bool(true));
                }
                if !meta.is_empty() {
                    e.insert("metadata".into(), Value::Object(meta));
                }
                Value::Object(e)
            })
            .collect(),
    )
}

fn put_opt(m: &mut Map<String, Value>, key: &str, v: Option<&String>) {
    if let Some(v) = v {
        m.insert(key.into(), Value::String(v.clone()));
    }
}

/// `type` only when a label is stored: a fabricated one would read back
/// as a label the client never wrote.
fn emails_value(emails: &[ContactEmail]) -> Value {
    let entries = emails
        .iter()
        .map(|e| {
            let mut m = Map::new();
            m.insert("value".into(), Value::String(e.address.clone()));
            put_opt(&mut m, "type", e.label.as_ref());
            m
        })
        .collect();
    let flags: Vec<bool> = emails.iter().map(|e| e.primary).collect();
    mark_primaries(entries, &flags)
}

fn phones_value(phones: &[ContactPhone]) -> Value {
    let entries = phones
        .iter()
        .map(|p| {
            let mut m = Map::new();
            m.insert("value".into(), Value::String(p.number.clone()));
            put_opt(&mut m, "type", p.kind.as_ref());
            m
        })
        .collect();
    let flags: Vec<bool> = phones.iter().map(|p| p.primary).collect();
    mark_primaries(entries, &flags)
}

fn addresses_value(addresses: &[ContactAddress]) -> Value {
    let entries = addresses
        .iter()
        .map(|a| {
            let mut m = Map::new();
            put_opt(&mut m, "formattedValue", a.formatted.as_ref());
            put_opt(&mut m, "streetAddress", a.street.as_ref());
            put_opt(&mut m, "city", a.locality.as_ref());
            put_opt(&mut m, "region", a.region.as_ref());
            put_opt(&mut m, "postalCode", a.postal_code.as_ref());
            put_opt(&mut m, "country", a.country.as_ref());
            put_opt(&mut m, "type", a.label.as_ref());
            m
        })
        .collect();
    let flags: Vec<bool> = addresses.iter().map(|a| a.primary).collect();
    mark_primaries(entries, &flags)
}

fn organizations_value(orgs: &[ContactOrganization]) -> Value {
    Value::Array(
        orgs.iter()
            .map(|o| {
                let mut m = Map::new();
                put_opt(&mut m, "name", o.name.as_ref());
                put_opt(&mut m, "title", o.title.as_ref());
                put_opt(&mut m, "department", o.department.as_ref());
                Value::Object(m)
            })
            .collect(),
    )
}

// ── Writes ──────────────────────────────────────────────────────────

/// The fields of a decoded Person write. `None` = the write does not
/// touch the field; `Some` = replace it (an empty value clears).
#[derive(Default)]
struct PersonWrite {
    name: Option<WrittenName>,
    emails: Option<Vec<ContactEmail>>,
    phones: Option<Vec<ContactPhone>>,
    organizations: Option<Vec<ContactOrganization>>,
    addresses: Option<Vec<ContactAddress>>,
    notes: Option<Option<String>>,
    groups: Option<Vec<String>>,
}

impl PersonWrite {
    /// Apply onto `c` (a working copy) and judge the merged result. The
    /// one part of a written list People cannot express - an email's
    /// per-address display `name` (Graph's) - carries from the stored
    /// entry with the same address. The final contact must hold at most
    /// one primary per list.
    fn apply(self, c: &mut Contact) -> Result<(), String> {
        if let Some(name) = self.name {
            c.display_name = name.display;
            c.name_parts = name.parts;
        }
        if let Some(mut v) = self.emails {
            carry_hidden(
                &c.emails,
                &mut v,
                |e| e.address.clone(),
                |a, b| a.name == b.name,
                |s, i| i.name = s.name.clone(),
                "emailAddresses",
            )?;
            c.emails = v;
        }
        if let Some(v) = self.phones {
            c.phones = v;
        }
        if let Some(v) = self.organizations {
            c.organizations = v;
        }
        if let Some(v) = self.addresses {
            c.addresses = v;
        }
        if let Some(v) = self.notes {
            c.notes = v;
        }
        if let Some(v) = self.groups {
            c.groups = v;
        }
        c.check_preferences()
    }
}

/// Decode the `fields` of a Person body into a `PersonWrite`, storing
/// or refusing every value: anything the fixture `Contact` cannot hold
/// (a second name / biography, an address `poBox` / `extendedAddress` /
/// `countryCode`, a name part beyond given / family, a preference on a
/// field with no preference slot, an unknown group) is an `Err` naming
/// it, so a client is never acknowledged for a write the mock silently
/// dropped. Email / phone / address `type` is the stored label and
/// `metadata.sourcePrimary: true` the stored preference, at most one per
/// field. A field named but absent or empty clears. `memberships` must
/// carry at least one membership when selected, as on the real API.
fn decode_write(
    body: &Value,
    fields: &BTreeSet<String>,
    known_groups: &BTreeSet<String>,
) -> Result<PersonWrite, String> {
    let mut w = PersonWrite::default();
    for field in fields {
        let entries = match body.get(field.as_str()) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(format!("{field} must be an array")),
        };
        let mut prefs = Vec::with_capacity(entries.len());
        for entry in &entries {
            if !entry.is_object() {
                return Err(format!("{field} entries must be objects"));
            }
            prefs.push(source_primary(field, entry)?);
        }
        let has_pref_slot = matches!(
            field.as_str(),
            "emailAddresses" | "phoneNumbers" | "addresses"
        );
        if has_pref_slot {
            check_single_primary(field, prefs.iter().copied())?;
        } else if prefs.iter().any(|p| *p) {
            return Err(format!(
                "{field}.metadata.sourcePrimary is not stored by this mock"
            ));
        }
        match field.as_str() {
            "names" => {
                single(field, &entries)?;
                w.name = Some(match entries.first() {
                    Some(n) => {
                        allow_keys(
                            field,
                            n,
                            &["givenName", "familyName", "displayName"],
                            // A free-form unstructuredName can be distinct from
                            // the structured parts and the display name. Refuse
                            // it through the unsupported field check.
                            &["displayNameLastFirst"],
                        )?;
                        WrittenName::parse(n)?
                    }
                    None => WrittenName::default(),
                });
            }
            "emailAddresses" => {
                let mut out = Vec::new();
                for (e, primary) in entries.iter().zip(&prefs) {
                    allow_keys(field, e, &["value", "type"], &["formattedType"])?;
                    out.push(ContactEmail {
                        address: required_str(field, e, "value")?,
                        name: None,
                        label: opt_str(e, "type"),
                        primary: *primary,
                    });
                }
                w.emails = Some(out);
            }
            "phoneNumbers" => {
                let mut out = Vec::new();
                for (p, primary) in entries.iter().zip(&prefs) {
                    allow_keys(
                        field,
                        p,
                        &["value", "type"],
                        &["formattedType", "canonicalForm"],
                    )?;
                    out.push(ContactPhone {
                        number: required_str(field, p, "value")?,
                        kind: opt_str(p, "type"),
                        primary: *primary,
                    });
                }
                w.phones = Some(out);
            }
            "addresses" => {
                let mut out = Vec::new();
                for (a, primary) in entries.iter().zip(&prefs) {
                    // `poBox`, `extendedAddress` and `countryCode` have no
                    // slot: allow_keys refuses them when non-empty.
                    allow_keys(
                        field,
                        a,
                        &[
                            "formattedValue",
                            "streetAddress",
                            "city",
                            "region",
                            "postalCode",
                            "country",
                            "type",
                        ],
                        &["formattedType"],
                    )?;
                    let addr = ContactAddress {
                        label: opt_str(a, "type"),
                        formatted: opt_str(a, "formattedValue"),
                        street: opt_str(a, "streetAddress"),
                        locality: opt_str(a, "city"),
                        region: opt_str(a, "region"),
                        postal_code: opt_str(a, "postalCode"),
                        country: opt_str(a, "country"),
                        primary: *primary,
                    };
                    if addr.is_formatted_only() && addr.formatted.is_none() {
                        return Err("addresses entry carries no address value".into());
                    }
                    out.push(addr);
                }
                w.addresses = Some(out);
            }
            "organizations" => {
                let mut out = Vec::new();
                for o in &entries {
                    allow_keys(field, o, &["name", "title", "department"], &[])?;
                    let org = ContactOrganization {
                        name: opt_str(o, "name"),
                        title: opt_str(o, "title"),
                        department: opt_str(o, "department"),
                    };
                    if org == ContactOrganization::default() {
                        return Err("organizations entry carries no value".into());
                    }
                    out.push(org);
                }
                w.organizations = Some(out);
            }
            "biographies" => {
                single(field, &entries)?;
                w.notes = Some(match entries.first() {
                    Some(b) => {
                        allow_keys(field, b, &["value", "contentType"], &[])?;
                        if let Some(ct) = b.get("contentType").and_then(Value::as_str)
                            && ct != "TEXT_PLAIN"
                        {
                            return Err("biographies.contentType other than TEXT_PLAIN".into());
                        }
                        opt_str(b, "value")
                    }
                    None => None,
                });
            }
            "memberships" => {
                if entries.is_empty() {
                    return Err("memberships selected without a contact group membership".into());
                }
                let mut groups = Vec::new();
                for m in &entries {
                    allow_keys(field, m, &["contactGroupMembership"], &[])?;
                    let name = m
                        .pointer("/contactGroupMembership/contactGroupResourceName")
                        .and_then(Value::as_str)
                        .ok_or("memberships.contactGroupMembership.contactGroupResourceName")?;
                    if !known_groups.contains(name) {
                        return Err(format!("memberships: unknown contact group {name:?}"));
                    }
                    groups.push(name.to_string());
                }
                w.groups = Some(groups);
            }
            // Writable on the real API but not modelled by the fixture
            // `Contact`: selecting one is fine only as a clear of
            // something the mock never holds.
            other => {
                if !entries.is_empty() {
                    return Err(format!("{other} is not stored by this mock"));
                }
            }
        }
    }
    Ok(w)
}

/// An entry's `metadata.sourcePrimary` (the writer's preference);
/// anything else under `metadata` is output-only. A non-boolean value
/// is refused rather than read as "not preferred".
fn source_primary(field: &str, entry: &Value) -> Result<bool, String> {
    match entry.pointer("/metadata/sourcePrimary") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{field}.metadata.sourcePrimary must be a boolean")),
    }
}

fn single(field: &str, entries: &[Value]) -> Result<(), String> {
    if entries.len() > 1 {
        return Err(format!("{field} takes at most one value"));
    }
    Ok(())
}

/// Every key of `entry` must be `stored`, output-only (`ignored`, plus
/// `metadata`), or null / empty. A stored key is a string (or null):
/// a value of another type is refused rather than read as absent, which
/// would silently clear what the client meant to write.
/// `contactGroupMembership` is the one stored object, checked by its
/// caller.
fn allow_keys(field: &str, entry: &Value, stored: &[&str], ignored: &[&str]) -> Result<(), String> {
    let Some(obj) = entry.as_object() else {
        return Ok(());
    };
    for (k, v) in obj {
        if stored.contains(&k.as_str()) {
            if k != "contactGroupMembership" && !matches!(v, Value::Null | Value::String(_)) {
                return Err(format!("{field}.{k} must be a string"));
            }
            continue;
        }
        if k == "metadata" || ignored.contains(&k.as_str()) {
            continue;
        }
        let empty = match v {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        };
        if !empty {
            return Err(format!("{field}.{k} is not stored by this mock"));
        }
    }
    Ok(())
}

fn required_str(field: &str, entry: &Value, key: &str) -> Result<String, String> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{field}.{key} is required"))
}

fn opt_str(entry: &Value, key: &str) -> Option<String> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The name mask replaces both the display and the supplied name parts.
#[derive(Default)]
struct WrittenName {
    display: Option<String>,
    parts: Option<ContactNameParts>,
}

impl WrittenName {
    fn parse(entry: &Value) -> Result<Self, String> {
        let parts = ContactNameParts {
            given: opt_str(entry, "givenName"),
            family: opt_str(entry, "familyName"),
        };
        let supplied = opt_str(entry, "displayName");
        let composed = parts.display_name();
        if parts.given.is_none() && parts.family.is_none() {
            return Ok(Self {
                display: supplied,
                parts: None,
            });
        }
        if let Some(display) = supplied {
            // A display-only name can project a whitespace-normalized split
            // that does not compose back to the exact stored spelling.
            if parts == ContactNameParts::from_display_name(&display) {
                return Ok(Self {
                    display: Some(display),
                    parts: None,
                });
            }
            if display != composed {
                return Err("names.displayName conflicts with givenName or familyName".into());
            }
        }
        if composed.is_empty() {
            return Ok(Self::default());
        }
        Ok(Self {
            display: Some(composed),
            parts: Some(parts),
        })
    }
}

#[derive(Debug, Deserialize, Default)]
struct WriteParams {
    #[serde(default, rename = "updatePersonFields")]
    update_person_fields: Option<String>,
    #[serde(default, rename = "personFields")]
    person_fields: Option<String>,
}

/// `POST /v1/people:createContact` - contact create. Every
/// writable field present in the body is decoded through
/// `decode_write` before an id is minted; the contact lands in the
/// account's default contact folder (else its first), mints
/// `mock-contact-<n>`, and records `contact_created`. `personFields`
/// shapes the response and defaults to every field.
async fn create_contact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<WriteParams>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: axum::body::Body,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "people",
        "POST /v1/people:createContact".to_string(),
        json!({ "body": crate::request_log::body_detail(&parsed) }),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "create_contact", |_| Ok(())) {
        return o;
    }
    let mask = match parse_mask(
        params.person_fields.as_deref(),
        "personFields",
        PERSON_FIELDS,
        false,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(obj) = parsed.as_object() else {
        return invalid_argument("body must be a Person object");
    };
    // Accept writable and output-only Person fields. Refuse unknown keys
    // such as `emailAdresses` before creating a partial contact.
    let mut fields = BTreeSet::new();
    for (key, value) in obj {
        if UPDATABLE_FIELDS.contains(&key.as_str()) {
            fields.insert(key.clone());
        } else if !matches!(key.as_str(), "resourceName" | "etag")
            && !PERSON_FIELDS.contains(&key.as_str())
        {
            return invalid_argument(&format!("unknown Person field {key:?}"));
        } else if is_output_only_content(key)
            && !matches!(value, Value::Null)
            && value.as_array().is_none_or(|a| !a.is_empty())
        {
            // Output-only content carrying a value: the create would
            // acknowledge data it never stores, so it is refused. Absent,
            // `null` and `[]` say nothing; any other shape (`[{}]`, `{}`,
            // `""`, `false`) is refused too rather than read as empty.
            return invalid_argument(&if key == "photos" {
                "photos is output-only; upload photo bytes with updateContactPhoto".to_string()
            } else {
                format!("{key} is output-only and cannot be written")
            });
        }
    }

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let known_groups: BTreeSet<String> = fix
        .contact_groups_for(&account_id)
        .map(|g| g.id.clone())
        .collect();
    let write = match decode_write(&parsed, &fields, &known_groups) {
        Ok(w) => w,
        Err(msg) => return invalid_argument(&msg),
    };
    let folder = fix
        .default_contact_folder(&account_id)
        .or_else(|| fix.contact_folders_for(&account_id).next())
        .map(|f| f.id.clone());
    let Some(folder_id) = folder else {
        return error(
            StatusCode::FORBIDDEN,
            "fixture declares no contact folder for this account, so it has nowhere to store a created contact",
            "forbidden",
        );
    };
    // Built and judged before an id is minted, so a refusal mints nothing.
    let mut contact = Contact {
        created_at: None,
        updated_at: None,
        id: String::new(),
        account_id: account_id.clone(),
        folder_id,
        display_name: None,
        name_parts: None,
        emails: Vec::new(),
        phones: Vec::new(),
        organizations: Vec::new(),
        addresses: Vec::new(),
        notes: None,
        photo: None,
        groups: Vec::new(),
        malformed_vcard: false,
        vcard: crate::fixture::VCardResidue::default(),
    };
    if let Err(msg) = write.apply(&mut contact) {
        return invalid_argument(&msg);
    }
    contact.normalize_name_parts();
    let mut created_id = String::new();
    fix.mutate(|f| {
        let id = f.mint_contact_id();
        contact.id = id.clone();
        f.contacts.push(contact);
        created_id = id.clone();
        MutationDiff {
            contact_created: vec![id],
            ..Default::default()
        }
    });
    let view = fix
        .contacts_for(&account_id)
        .find(|c| c.id == created_id)
        .map(serialize_person);
    drop(fix);
    match view {
        Some(p) => ok_json(project(p, mask.as_ref())),
        None => error(StatusCode::NOT_FOUND, "contact vanished", "notFound"),
    }
}

/// PATCH on `/v1/people/{spec}`: `:updateContact` writes fields,
/// `:updateContactPhoto` stores a photo (see `update_contact_photo`).
async fn patch_person(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(spec): Path<String>,
    Query(params): Query<WriteParams>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: axum::body::Body,
) -> Response {
    if let Some(resource_name) = spec.strip_suffix(":updateContactPhoto") {
        let id = fixture_contact_id(resource_name).to_string();
        return update_contact_photo(state, headers, id, connection_id, body).await;
    }
    let Some(resource_name) = spec.strip_suffix(":updateContact") else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("v0 mock does not implement PATCH /v1/people/{spec}"),
            "notFound",
        );
    };
    let account_id = bearer_account(&state, &headers);
    let id = fixture_contact_id(resource_name).to_string();
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "people",
        format!("PATCH /v1/people/{id}:updateContact"),
        json!({
            "updatePersonFields": params.update_person_fields,
            "body": crate::request_log::body_detail(&parsed),
        }),
        connection_id,
    );

    if let Some(o) = super::maybe_override(&state, "update_contact", |s| {
        crate::lua::req_set_str(s, "contact_id", &id)?;
        if let Some(m) = &params.update_person_fields {
            crate::lua::req_set_str(s, "update_person_fields", m)?;
        }
        Ok(())
    }) {
        return o;
    }
    let fields = match parse_mask(
        params.update_person_fields.as_deref(),
        "updatePersonFields",
        UPDATABLE_FIELDS,
        true,
    ) {
        Ok(Some(m)) => m.0,
        Ok(None) => unreachable!("a required mask is never None"),
        Err(resp) => return resp,
    };
    let mask = match parse_mask(
        params.person_fields.as_deref(),
        "personFields",
        PERSON_FIELDS,
        false,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(current) = fix.contacts_for(&account_id).find(|c| c.id == id) else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("contact {id:?} not declared in fixture"),
            "notFound",
        );
    };
    // Precondition, compared under the same write guard as the write.
    let current_etag = person_etag(current);
    match presented_etag(&parsed, &id) {
        Ok(presented) if presented == current_etag => {}
        Ok(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "contact etag does not match the current version",
                "failedPrecondition",
            );
        }
        Err(msg) => return invalid_argument(&msg),
    }
    let known_groups: BTreeSet<String> = fix
        .contact_groups_for(&account_id)
        .map(|g| g.id.clone())
        .collect();
    let write = match decode_write(&parsed, &fields, &known_groups) {
        Ok(w) => w,
        Err(msg) => return invalid_argument(&msg),
    };
    let mut merged = current.clone();
    if let Err(msg) = write.apply(&mut merged) {
        return invalid_argument(&msg);
    }
    merged.settle_revision(current, None);
    let id_for_diff = id.clone();
    let acct = account_id.clone();
    fix.mutate(|f| {
        if let Some(c) = f
            .contacts
            .iter_mut()
            .find(|c| c.account_id == acct && c.id == id_for_diff)
        {
            *c = merged;
        }
        MutationDiff {
            contact_updated: vec![id_for_diff.clone()],
            ..Default::default()
        }
    });
    let view = fix
        .contacts_for(&account_id)
        .find(|c| c.id == id)
        .map(serialize_person);
    drop(fix);
    match view {
        Some(p) => ok_json(project(p, mask.as_ref())),
        None => error(StatusCode::NOT_FOUND, "contact vanished", "notFound"),
    }
}

/// The etag an `updateContact` body presents: the etag of its unique
/// `CONTACT` source, else (a source without one) the top-level Person
/// etag. No CONTACT source, or several, is a malformed request, and so
/// is a body whose source `id` or `resourceName` names a different
/// contact than the path: a valid token for one contact never licenses
/// a write described as another.
fn presented_etag(body: &Value, contact_id: &str) -> Result<String, String> {
    let sources: Vec<&Value> = body
        .pointer("/metadata/sources")
        .and_then(Value::as_array)
        .map(|s| s.iter().filter(|s| s["type"] == "CONTACT").collect())
        .unwrap_or_default();
    let [source] = sources.as_slice() else {
        return Err("updateContact requires exactly one CONTACT source in person.metadata".into());
    };
    if let Some(id) = source.get("id")
        && id.as_str() != Some(contact_id)
    {
        return Err(format!(
            "CONTACT source id {id} does not name people/{contact_id}"
        ));
    }
    if let Some(name) = body.get("resourceName")
        && name.as_str() != Some(format!("people/{contact_id}").as_str())
    {
        return Err(format!(
            "resourceName {name} does not name people/{contact_id}"
        ));
    }
    source
        .get("etag")
        .or_else(|| body.get("etag"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "updateContact requires an etag".into())
}

/// `PATCH /v1/people/{id}:updateContactPhoto` - body `{ "photoBytes":
/// <standard base64>, "personFields"?: "..." }`. The bytes must decode
/// and sniff as an image (`ContactPhoto::sniff`), else 400
/// `INVALID_ARGUMENT`; they are stored inline, `contact_updated` is
/// recorded, and the response is `{ "person": ... }` (projected through
/// `personFields` when given). No etag precondition, as on the real
/// API; the contact etag hashes the projection, photo included, so it
/// moves with the write.
async fn update_contact_photo(
    state: AppState,
    headers: HeaderMap,
    id: String,
    connection_id: Option<u64>,
    body: axum::body::Body,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let parsed = match parse_json_body(body).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.shared.request_log.record_with_conn(
        "people",
        format!("PATCH /v1/people/{id}:updateContactPhoto"),
        json!({ "id": id }),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "update_contact_photo", |s| {
        crate::lua::req_set_str(s, "contact_id", &id)
    }) {
        return o;
    }
    let Some(obj) = parsed.as_object() else {
        return invalid_argument("body must be an UpdateContactPhotoRequest object");
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "photoBytes" | "personFields" | "sources") {
            return invalid_argument(&format!("unknown UpdateContactPhotoRequest field {key:?}"));
        }
    }
    let person_fields = match obj.get("personFields") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return invalid_argument("personFields must be a string"),
    };
    let mask = match parse_mask(person_fields, "personFields", PERSON_FIELDS, false) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(encoded) = obj.get("photoBytes").and_then(Value::as_str) else {
        return invalid_argument("photoBytes is required");
    };
    let Some(data) = crate::b64::decode(encoded).filter(|d| !d.is_empty()) else {
        return invalid_argument("photoBytes is not valid non-empty base64");
    };
    let Some(media_type) = ContactPhoto::sniff(&data) else {
        return invalid_argument("photoBytes is not a JPEG, PNG, GIF or WebP image");
    };
    let photo = ContactPhoto::inline(data, media_type).expect("sniffed image type is valid");

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    if !fix.contacts_for(&account_id).any(|c| c.id == id) {
        return error(
            StatusCode::NOT_FOUND,
            &format!("contact {id:?} not declared in fixture"),
            "notFound",
        );
    }
    let acct = account_id.clone();
    let id_for_diff = id.clone();
    fix.mutate(|f| {
        if let Some(c) = f
            .contacts
            .iter_mut()
            .find(|c| c.account_id == acct && c.id == id_for_diff)
        {
            c.set_photo_without_revision(Some(photo));
        }
        MutationDiff {
            contact_updated: vec![id_for_diff.clone()],
            ..Default::default()
        }
    });
    let view = fix
        .contacts_for(&account_id)
        .find(|c| c.id == id)
        .map(serialize_person);
    drop(fix);
    match view {
        Some(p) => ok_json(json!({ "person": project(p, mask.as_ref()) })),
        None => error(StatusCode::NOT_FOUND, "contact vanished", "notFound"),
    }
}

#[derive(Debug, Deserialize, Default)]
struct DeleteParams {
    #[serde(default, rename = "personFields")]
    person_fields: Option<String>,
}

/// `DELETE /v1/people/{id}:deleteContactPhoto` - clear the stored photo.
/// A contact with a photo records `contact_updated`; one with none is a
/// no-op success. The response carries `{ "person": ... }` only when
/// `personFields` is given, else `{}`.
async fn delete_contact_photo(
    state: AppState,
    headers: HeaderMap,
    id: String,
    params: DeleteParams,
    connection_id: Option<u64>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    state.shared.request_log.record_with_conn(
        "people",
        format!("DELETE /v1/people/{id}:deleteContactPhoto"),
        json!({ "id": id }),
        connection_id,
    );
    if let Some(o) = super::maybe_override(&state, "delete_contact_photo", |s| {
        crate::lua::req_set_str(s, "contact_id", &id)
    }) {
        return o;
    }
    let mask = match parse_mask(
        params.person_fields.as_deref(),
        "personFields",
        PERSON_FIELDS,
        false,
    ) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(had_photo) = fix
        .contacts_for(&account_id)
        .find(|c| c.id == id)
        .map(|c| c.photo.is_some())
    else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("contact {id:?} not declared in fixture"),
            "notFound",
        );
    };
    if had_photo {
        let acct = account_id.clone();
        let id_for_diff = id.clone();
        fix.mutate(|f| {
            if let Some(c) = f
                .contacts
                .iter_mut()
                .find(|c| c.account_id == acct && c.id == id_for_diff)
            {
                c.set_photo_without_revision(None);
            }
            MutationDiff {
                contact_updated: vec![id_for_diff.clone()],
                ..Default::default()
            }
        });
    }
    let Some(mask) = mask else {
        return ok_json(json!({}));
    };
    let view = fix
        .contacts_for(&account_id)
        .find(|c| c.id == id)
        .map(serialize_person);
    drop(fix);
    match view {
        Some(p) => ok_json(json!({ "person": project(p, Some(&mask)) })),
        None => error(StatusCode::NOT_FOUND, "contact vanished", "notFound"),
    }
}

/// DELETE on `/v1/people/{spec}`: `:deleteContact` removes the contact,
/// `:deleteContactPhoto` clears its photo.
async fn delete_person(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(spec): Path<String>,
    Query(params): Query<DeleteParams>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
) -> Response {
    if let Some(resource_name) = spec.strip_suffix(":deleteContactPhoto") {
        let id = fixture_contact_id(resource_name).to_string();
        return delete_contact_photo(state, headers, id, params, connection_id).await;
    }
    let account_id = bearer_account(&state, &headers);
    let Some(resource_name) = spec.strip_suffix(":deleteContact") else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("v0 mock does not implement DELETE /v1/people/{spec}"),
            "notFound",
        );
    };
    let id = fixture_contact_id(resource_name).to_string();
    state.shared.request_log.record_with_conn(
        "people",
        format!("DELETE /v1/people/{id}:deleteContact"),
        json!({ "id": id }),
        connection_id,
    );

    if let Some(o) = super::maybe_override(&state, "delete_contact", |s| {
        crate::lua::req_set_str(s, "contact_id", &id)
    }) {
        return o;
    }

    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(parent) = fix
        .contacts
        .iter()
        .find(|c| c.account_id == account_id && c.id == id)
        .map(|c| c.folder_id.clone())
    else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("contact {id:?} not declared in fixture"),
            "notFound",
        );
    };
    let id_for_diff = id.clone();
    let acct = account_id.clone();
    let _ = fix.mutate(|f| {
        let len_before = f.contacts.len();
        f.contacts
            .retain(|c| !(c.account_id == acct && c.id == id_for_diff));
        if f.contacts.len() < len_before {
            MutationDiff {
                contact_destroyed: vec![id_for_diff.clone()],
                contact_destroyed_parents: vec![parent.clone()],
                ..Default::default()
            }
        } else {
            MutationDiff::default()
        }
    });
    // Real People API returns an empty `{}` body on delete success.
    ok_json(json!({}))
}

// Err is an axum `Response` (large); allow rather than box (every `?`
// caller would otherwise have to unbox).
#[allow(clippy::result_large_err)]
async fn parse_json_body(body: axum::body::Body) -> Result<Value, Response> {
    let bytes = match axum::body::to_bytes(body, 1_048_576).await {
        Ok(b) => b,
        Err(e) => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                &format!("failed to read body: {e}"),
                "badRequest",
            ));
        }
    };
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        error(
            StatusCode::BAD_REQUEST,
            &format!("body is not JSON: {e}"),
            "invalidRequest",
        )
    })
}

// ── Shape helpers ───────────────────────────────────────────────────

fn is_known_state(fixture: &Fixture, account_id: &str, state: &str) -> bool {
    if state == fixture.state_for(account_id) {
        return true;
    }
    if state == fixture.change_log_seed() {
        return true;
    }
    fixture
        .change_log_transitions_for(account_id)
        .any(|t| t.from_state == state || t.to_state == state)
}

fn clamp_page_size(requested: Option<usize>) -> usize {
    let n = requested.unwrap_or(DEFAULT_PAGE_SIZE);
    n.clamp(1, MAX_PAGE_SIZE)
}

/// Encoded as `p.<offset>` so a malformed token (e.g. someone
/// hand-rolling one) is obvious in the request log.
fn encode_page_token(offset: usize) -> String {
    format!("p.{offset}")
}

/// The offset a `pageToken` names: 0 when absent, 400 when a token
/// was supplied but is not one this mock issued. A malformed token is
/// never read as "start over", which would replay page one to a
/// client with no way to tell.
#[allow(clippy::result_large_err)]
fn page_offset(t: Option<&str>) -> Result<usize, Response> {
    let Some(t) = t else {
        return Ok(0);
    };
    t.strip_prefix("p.")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| invalid_argument(&format!("pageToken {t:?} was not issued by this mock")))
}

/// People API tombstone shape: a Person whose `metadata.deleted`
/// is true. Never masked: it is the only signal the deleted Person
/// carries. Other fields are minimised because the Person no longer
/// exists - the resource name is the only addressable identity.
fn tombstone_person(id: &str) -> Value {
    json!({
        "resourceName": format!("people/{id}"),
        "etag": format!("etag-{id}"),
        "metadata": {
            "deleted": true,
            "sources": [{ "type": "CONTACT", "id": id }],
        }
    })
}

/// The contact's version token: a hash of its account and its full
/// unmasked People projection (etags excluded), so it moves exactly
/// when the People-visible content does, from any protocol's write,
/// and is stable across reads and mask changes. Like the EWS
/// `ChangeKey` it is content-derived, so a write that restores earlier
/// content (A -> B -> A, or a same-content recreation under one id)
/// revalidates the earlier token: a precondition against the current
/// value, not a revision counter.
fn person_etag(c: &Contact) -> String {
    let body = person_body(c);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in c
        .account_id
        .bytes()
        .chain([0u8])
        .chain(body.to_string().into_bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("c{h:016x}")
}

fn serialize_person(c: &Contact) -> Value {
    let etag = person_etag(c);
    let mut person = person_body(c);
    if let Some(Value::Object(source)) = person.pointer_mut("/metadata/sources/0") {
        source.insert("etag".into(), Value::String(etag.clone()));
    }
    if let Value::Object(obj) = &mut person {
        obj.insert("etag".into(), Value::String(etag));
    }
    person
}

/// The People projection of a live contact without its etags.
///
/// `metadata.deleted` is a literal `false` on purpose: a deleted contact
/// is never projected here (it no longer exists in the fixture); every
/// tombstone goes through `tombstone_person`, which sets it `true`.
fn person_body(c: &Contact) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "resourceName".into(),
        Value::String(format!("people/{}", c.id)),
    );
    let mut metadata = Map::new();
    metadata.insert("deleted".into(), Value::Bool(false));
    metadata.insert(
        "sources".into(),
        Value::Array(vec![json!({
            "type": "CONTACT",
            "id": c.id,
        })]),
    );
    obj.insert("metadata".into(), Value::Object(metadata));

    if let Some(name) = &c.display_name {
        let fallback;
        let parts = match &c.name_parts {
            Some(parts) => parts,
            None => {
                fallback = ContactNameParts::from_display_name(name);
                &fallback
            }
        };
        let mut entry = Map::new();
        entry.insert("displayName".into(), Value::String(name.clone()));
        if let Some(given) = &parts.given {
            entry.insert("givenName".into(), Value::String(given.clone()));
        }
        if let Some(family) = &parts.family {
            entry.insert("familyName".into(), Value::String(family.clone()));
        }
        obj.insert("names".into(), Value::Array(vec![Value::Object(entry)]));
    }

    obj.insert("emailAddresses".into(), emails_value(&c.emails));

    if !c.phones.is_empty() {
        obj.insert("phoneNumbers".into(), phones_value(&c.phones));
    }

    if !c.addresses.is_empty() {
        obj.insert("addresses".into(), addresses_value(&c.addresses));
    }

    if !c.organizations.is_empty() {
        obj.insert(
            "organizations".into(),
            organizations_value(&c.organizations),
        );
    }

    // A provided photo: no `default` key (proto3 omits false), which
    // the client reads as "someone provided this", not a letter avatar.
    if let Some(photo) = &c.photo {
        obj.insert(
            "photos".into(),
            json!([{ "url": photo.uri(), "metadata": { "primary": true } }]),
        );
    }

    if let Some(notes) = &c.notes {
        obj.insert(
            "biographies".into(),
            Value::Array(vec![json!({ "value": notes })]),
        );
    }

    if !c.groups.is_empty() {
        let memberships: Vec<Value> = c
            .groups
            .iter()
            .map(|g| json!({ "contactGroupMembership": { "contactGroupResourceName": g } }))
            .collect();
        obj.insert("memberships".into(), Value::Array(memberships));
    }

    Value::Object(obj)
}
