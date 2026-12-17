//! Microsoft Graph contact endpoints.
//!
//! Implements the subset of `/v1.0/me/contactFolders/...` and
//! `/v1.0/me/contacts/...` (plus the parallel
//! `/v1.0/users/{userId}/...` paths) ratatoskr's
//! `graph_contacts_initial_sync` and `graph_contacts_delta_sync`
//! exercise. v0 covers GET list / single / `contacts/delta`;
//! mutations land via change-script ops.
//!
//! Stage 3 of the multi-account refactor routes per-account on
//! this surface: `/v1.0/me/...` scopes to the primary;
//! `/v1.0/users/{userId}/...` scopes to the named account
//! (`me` aliases the primary; unknown user returns 404).
//! Folder-agnostic `/v1.0/me/contacts/{cid}` looks up the contact
//! within the resolved account.
//!
//! `$select` is parsed but ignored: we always emit the full contact
//! projection (emails, the three phone buckets, the three address
//! slots, `organizations[0]` as companyName / jobTitle / department,
//! personalNotes). Real Graph honours $select, but the client always asks
//! for that whole set, so the mock can omit the projection.

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Map, Value, json};

use super::{AppState, error, odata, ok_json};
use crate::fixture::{
    Contact, ContactAddress, ContactEmail, ContactFolder, ContactOrganization, ContactPhone,
    ContactPhoto, Fixture, MutationDiff, carry_hidden,
};

const CONTACTS_DEFAULT_TOP: u32 = 50;
const CONTACTS_MAX_TOP: u32 = 999;

const FOLDERS_DEFAULT_TOP: u32 = 100;
const FOLDERS_MAX_TOP: u32 = 250;

pub fn router() -> Router<AppState> {
    Router::new()
        // /me/...
        .route("/v1.0/me/contactFolders", get(list_folders_me))
        .route("/v1.0/me/contactFolders/{folder}", get(get_folder_me))
        .route(
            "/v1.0/me/contactFolders/{folder}/childFolders",
            get(list_child_folders_me),
        )
        // Static `delta` outranks the `{contact}` capture below, so
        // this is not read as a single-contact GET of id "delta".
        .route("/v1.0/me/contacts/delta", get(delta_default_contacts_me))
        .route(
            "/v1.0/me/contactFolders/{folder}/contacts",
            get(list_contacts_me).post(create_contact_in_folder_me),
        )
        .route(
            "/v1.0/me/contactFolders/{folder}/contacts/delta",
            get(delta_contacts_me),
        )
        .route(
            "/v1.0/me/contactFolders/{folder}/contacts/{contact}",
            get(get_contact_in_folder_me),
        )
        .route(
            "/v1.0/me/contacts/{contact}",
            get(get_contact_me)
                .patch(update_contact_me)
                .delete(delete_contact_me),
        )
        .route(
            "/v1.0/me/contacts",
            get(list_all_contacts_me).post(create_contact_default_me),
        )
        // /users/{user}/...
        .route("/v1.0/users/{user}/contactFolders", get(list_folders_user))
        .route(
            "/v1.0/users/{user}/contactFolders/{folder}",
            get(get_folder_user),
        )
        .route(
            "/v1.0/users/{user}/contactFolders/{folder}/childFolders",
            get(list_child_folders_user),
        )
        .route(
            "/v1.0/users/{user}/contacts/delta",
            get(delta_default_contacts_user),
        )
        .route(
            "/v1.0/users/{user}/contactFolders/{folder}/contacts",
            get(list_contacts_user).post(create_contact_in_folder_user),
        )
        .route(
            "/v1.0/users/{user}/contactFolders/{folder}/contacts/delta",
            get(delta_contacts_user),
        )
        .route(
            "/v1.0/users/{user}/contactFolders/{folder}/contacts/{contact}",
            get(get_contact_in_folder_user),
        )
        .route(
            "/v1.0/users/{user}/contacts/{contact}",
            get(get_contact_user)
                .patch(update_contact_user)
                .delete(delete_contact_user),
        )
        .route(
            "/v1.0/users/{user}/contacts",
            get(list_all_contacts_user).post(create_contact_default_user),
        )
        // Contact photo. The client uploads through the two folder-agnostic
        // forms only (`put_photo` in its Graph contacts module).
        .route(
            "/v1.0/me/contacts/{contact}/photo/$value",
            get(get_photo_me).put(put_photo_me),
        )
        .route(
            "/v1.0/users/{user}/contacts/{contact}/photo/$value",
            get(get_photo_user).put(put_photo_user),
        )
}

// ── /me/ wrappers ───────────────────────────────────────────────────

async fn list_folders_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_folders_impl(state, &account_id, headers, raw_query, true).await
}

async fn get_folder_me(State(state): State<AppState>, Path(folder): Path<String>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_folder_impl(state, &account_id, &folder).await
}

async fn list_contacts_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_contacts_impl(state, &account_id, &folder, headers, raw_query, true).await
}

async fn list_all_contacts_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_all_contacts_impl(state, &account_id, headers, raw_query, true).await
}

async fn delta_contacts_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delta_contacts_impl(state, &account_id, Some(&folder), headers, raw_query, true).await
}

async fn delta_default_contacts_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delta_contacts_impl(state, &account_id, None, headers, raw_query, true).await
}

async fn list_child_folders_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_child_folders_impl(state, &account_id, &folder, headers, raw_query, true).await
}

async fn get_contact_in_folder_me(
    State(state): State<AppState>,
    Path((folder, contact)): Path<(String, String)>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_contact_in_folder_impl(state, &account_id, &folder, &contact).await
}

async fn get_contact_me(State(state): State<AppState>, Path(contact): Path<String>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_contact_impl(state, &account_id, &contact).await
}

// ── /users/{user}/ wrappers ─────────────────────────────────────────

async fn list_folders_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_folders_impl(state, &account_id, headers, raw_query, false).await
}

async fn get_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_folder_impl(state, &account_id, &folder).await
}

async fn list_contacts_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_contacts_impl(state, &account_id, &folder, headers, raw_query, false).await
}

async fn list_all_contacts_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_all_contacts_impl(state, &account_id, headers, raw_query, false).await
}

async fn delta_contacts_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delta_contacts_impl(state, &account_id, Some(&folder), headers, raw_query, false).await
}

async fn delta_default_contacts_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delta_contacts_impl(state, &account_id, None, headers, raw_query, false).await
}

async fn list_child_folders_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_child_folders_impl(state, &account_id, &folder, headers, raw_query, false).await
}

async fn get_contact_in_folder_user(
    State(state): State<AppState>,
    Path((user, folder, contact)): Path<(String, String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_contact_in_folder_impl(state, &account_id, &folder, &contact).await
}

async fn get_contact_user(
    State(state): State<AppState>,
    Path((user, contact)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_contact_impl(state, &account_id, &contact).await
}

// ── Contact photo ───────────────────────────────────────────────────

/// Graph documents contact photo uploads as JPEG of at most 4 MB.
const PHOTO_MAX_BYTES: usize = 4 * 1024 * 1024;

async fn get_photo_me(State(state): State<AppState>, Path(contact): Path<String>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_photo_impl(&state, &account_id, &contact)
}

async fn get_photo_user(
    State(state): State<AppState>,
    Path((user, contact)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_photo_impl(&state, &account_id, &contact)
}

async fn put_photo_me(
    State(state): State<AppState>,
    Path(contact): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    put_photo_impl(&state, &account_id, &contact, &headers, body).await
}

async fn put_photo_user(
    State(state): State<AppState>,
    Path((user, contact)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    put_photo_impl(&state, &account_id, &contact, &headers, body).await
}

/// `GET .../contacts/{id}/photo/$value`: the stored inline bytes with
/// their media type. A contact with no photo, or whose photo is only a
/// URI (stored through vCard or JSContact; Graph has no URI carrier), is
/// 404 `ImageNotFound`, as Graph answers for a contact without one.
fn get_photo_impl(state: &AppState, account_id: &str, contact: &str) -> Response {
    let fixture = state.fixture();
    let Some(c) = fixture.contacts_for(account_id).find(|c| c.id == contact) else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("contact {contact:?} not found"),
        );
    };
    match &c.photo {
        Some(ContactPhoto::Inline { data, media_type }) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, media_type.clone())],
            data.clone(),
        )
            .into_response(),
        _ => error(
            StatusCode::NOT_FOUND,
            "ImageNotFound",
            "The photo wasn't found.",
        ),
    }
}

/// `PUT .../contacts/{id}/photo/$value`: store the JPEG body as the
/// contact's photo. The body is read here, bounded, so an oversize
/// upload answers the Graph error envelope rather than the extractor's
/// own rejection. Refused (400, photo untouched): a Content-Type other
/// than `image/jpeg`, an empty body, bytes without the JPEG
/// start-of-image signature (the mock's sniffing rule), or more than
/// 4 MB. Re-uploading the stored JPEG is a no-op (no transition), which
/// is what makes the client's replay of the PUT idempotent; any other
/// accepted upload records `contact_updated`.
async fn put_photo_impl(
    state: &AppState,
    account_id: &str,
    contact: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if let Some(o) = super::maybe_override(state, "update_contact_photo", |s| {
        crate::lua::req_set_str(s, "contact_id", contact)
    }) {
        return o;
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase());
    if content_type.as_deref() != Some("image/jpeg") {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidImage",
            "a contact photo must be uploaded as image/jpeg",
        );
    }
    let Ok(data) = axum::body::to_bytes(body, PHOTO_MAX_BYTES).await else {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidImage",
            "a contact photo is at most 4 MB",
        );
    };
    if ContactPhoto::sniff(&data) != Some("image/jpeg") {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidImage",
            "the body is not a JPEG image",
        );
    }
    let photo = ContactPhoto::Inline {
        data: data.to_vec(),
        media_type: "image/jpeg".to_string(),
    };
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(idx) = fix
        .contacts
        .iter()
        .position(|c| c.id == contact && c.account_id == account_id)
    else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("contact {contact:?} not found"),
        );
    };
    if fix.contacts[idx].photo.as_ref() != Some(&photo) {
        let id = contact.to_string();
        let _ = fix.mutate(|f| {
            f.contacts[idx].set_photo_without_revision(Some(photo));
            MutationDiff {
                contact_updated: vec![id],
                ..Default::default()
            }
        });
    }
    StatusCode::OK.into_response()
}

// ── Inner handlers ──────────────────────────────────────────────────

async fn list_folders_impl(
    state: AppState,
    account_id: &str,
    headers: HeaderMap,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_contact_folders", |_| Ok(())) {
        return o;
    }
    let fixture = state.fixture();
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let host = host_or_default(&headers);
    let path = if me_path {
        "/v1.0/me/contactFolders".to_string()
    } else {
        format!("/v1.0/users/{account_id}/contactFolders")
    };
    let top = q.page_size(FOLDERS_DEFAULT_TOP, FOLDERS_MAX_TOP);
    let offset = match q.offset() {
        Some(o) => o,
        None => {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidQueryParameter",
                "$skiptoken did not decode - reset pagination by retrying without it",
            );
        }
    };
    // Real Graph's `/contactFolders` lists the folders directly inside
    // the default Contacts folder - never the default folder itself,
    // and never a grandchild (those are reached via `childFolders`).
    // The client synthesises the default book (id `contacts`, synced via
    // `/contacts/delta`), so listing the default here made it discover
    // that book twice.
    let default_id = default_folder_id(&fixture, account_id);
    let folders: Vec<&ContactFolder> = fixture
        .contact_folders_for(account_id)
        .filter(|f| !f.is_default)
        .filter(|f| effective_parent(f, default_id.as_deref()) == default_id)
        .collect();
    let total = folders.len();
    let value: Vec<Value> = folders
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|f| serialize_folder(f, default_id.as_deref()))
        .collect();
    let next_offset_val = (offset as usize) + value.len();
    let has_more = total > next_offset_val;

    let mut envelope = Map::new();
    envelope.insert(
        "@odata.context".to_string(),
        Value::String("https://graph.microsoft.com/v1.0/$metadata#me/contactFolders".to_string()),
    );
    envelope.insert("value".to_string(), Value::Array(value));
    if has_more {
        let next_off = u32::try_from(next_offset_val).unwrap_or(u32::MAX);
        envelope.insert(
            "@odata.nextLink".to_string(),
            Value::String(odata::build_next_link(
                &host,
                &path,
                raw_query.as_deref(),
                next_off,
            )),
        );
    }
    ok_json(Value::Object(envelope))
}

async fn get_folder_impl(state: AppState, account_id: &str, folder: &str) -> Response {
    let folder_owned = folder.to_string();
    if let Some(o) = super::maybe_override(&state, "get_contact_folder", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    let default_id = default_folder_id(&fixture, account_id);
    match resolve_folder(&fixture, folder, account_id) {
        Some(f) => ok_json(serialize_folder(f, default_id.as_deref())),
        None => error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("contact folder {folder:?} not declared in fixture"),
        ),
    }
}

/// `GET .../contactFolders/{id}/childFolders`: the folders whose
/// `parent_folder_id` is `{id}`. The client's address-book discovery
/// walks this for EVERY folder `/contactFolders` returns (nested
/// books are only reachable that way on real Graph), so a leaf must
/// answer an empty collection, not a 404 - a 404 fails discovery
/// and with it the whole account's sync stream. Unknown parent 404s
/// `ErrorItemNotFound` as real Graph does.
async fn list_child_folders_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    headers: HeaderMap,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    let fixture = state.fixture();
    let parent_id = match resolve_folder(&fixture, folder, account_id) {
        Some(f) => f.id.clone(),
        None => {
            return error(
                StatusCode::NOT_FOUND,
                "ErrorItemNotFound",
                &format!("contact folder {folder:?} not declared in fixture"),
            );
        }
    };
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let host = host_or_default(&headers);
    let path = if me_path {
        format!("/v1.0/me/contactFolders/{folder}/childFolders")
    } else {
        format!("/v1.0/users/{account_id}/contactFolders/{folder}/childFolders")
    };
    let top = q.page_size(FOLDERS_DEFAULT_TOP, FOLDERS_MAX_TOP);
    let Some(offset) = q.offset() else {
        return error(
            StatusCode::BAD_REQUEST,
            "InvalidQueryParameter",
            "$skiptoken did not decode - reset pagination by retrying without it",
        );
    };
    let default_id = default_folder_id(&fixture, account_id);
    let children: Vec<&ContactFolder> = fixture
        .contact_folders_for(account_id)
        .filter(|f| !f.is_default)
        .filter(|f| {
            effective_parent(f, default_id.as_deref()).as_deref() == Some(parent_id.as_str())
        })
        .collect();
    let value: Vec<Value> = children
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|f| serialize_folder(f, default_id.as_deref()))
        .collect();
    let next_offset_val = (offset as usize) + value.len();
    let mut envelope = Map::new();
    envelope.insert(
        "@odata.context".to_string(),
        Value::String(format!(
            "https://graph.microsoft.com/v1.0/$metadata#me/contactFolders(\"{parent_id}\")/childFolders"
        )),
    );
    envelope.insert("value".to_string(), Value::Array(value));
    if children.len() > next_offset_val {
        let next_off = u32::try_from(next_offset_val).unwrap_or(u32::MAX);
        envelope.insert(
            "@odata.nextLink".to_string(),
            Value::String(odata::build_next_link(
                &host,
                &path,
                raw_query.as_deref(),
                next_off,
            )),
        );
    }
    ok_json(Value::Object(envelope))
}

async fn list_contacts_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    headers: HeaderMap,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    let folder_owned = folder.to_string();
    if let Some(o) = super::maybe_override(&state, "list_contacts", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    let folder_id = match resolve_folder(&fixture, folder, account_id) {
        Some(f) => f.id.clone(),
        None => {
            return error(
                StatusCode::NOT_FOUND,
                "ResourceNotFound",
                &format!("contact folder {folder:?} not declared in fixture"),
            );
        }
    };
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let top = q.page_size(CONTACTS_DEFAULT_TOP, CONTACTS_MAX_TOP);
    let offset = match q.offset() {
        Some(o) => o,
        None => {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidQueryParameter",
                "$skiptoken did not decode - reset pagination by retrying without it",
            );
        }
    };
    let host = host_or_default(&headers);
    let path = if me_path {
        format!("/v1.0/me/contactFolders/{folder}/contacts")
    } else {
        format!("/v1.0/users/{account_id}/contactFolders/{folder}/contacts")
    };
    let email = match contact_email_filter(raw_query.as_deref()) {
        Ok(e) => e,
        Err(r) => return *r,
    };

    let value: Vec<Value> = fixture
        .contacts_for(account_id)
        .filter(|c| c.folder_id == folder_id)
        .filter(|c| contact_email_matches(c, email.as_deref()))
        .skip(offset as usize)
        .take(top as usize)
        .map(|c| serialize_contact(&fixture, c))
        .collect();
    let next_offset_val = (offset as usize) + value.len();
    let has_more = fixture
        .contacts_for(account_id)
        .filter(|c| c.folder_id == folder_id)
        .filter(|c| contact_email_matches(c, email.as_deref()))
        .nth(next_offset_val)
        .is_some();

    let mut envelope = Map::new();
    envelope.insert(
        "@odata.context".to_string(),
        Value::String(format!(
            "https://graph.microsoft.com/v1.0/$metadata#me/contactFolders(\"{folder_id}\")/contacts"
        )),
    );
    envelope.insert("value".to_string(), Value::Array(value));
    if has_more {
        let next_off = u32::try_from(next_offset_val).unwrap_or(u32::MAX);
        envelope.insert(
            "@odata.nextLink".to_string(),
            Value::String(odata::build_next_link(
                &host,
                &path,
                raw_query.as_deref(),
                next_off,
            )),
        );
    }
    ok_json(Value::Object(envelope))
}

/// `GET /v1.0/me/contacts` (account-wide, folder-agnostic). The client's
/// `contacts_list(None)` / `contact_search(None)` hit this when no
/// address book is named (the mock only had the folder-scoped
/// `/contactFolders/{id}/contacts` and the single `/contacts/{id}`).
/// Lists every contact in the account across folders, `$top` /
/// `$skiptoken` paginated; `$select` is parsed and ignored (we always
/// emit the full projection, matching the folder-scoped handler) and
/// `$filter` goes through `contact_email_filter`.
async fn list_all_contacts_impl(
    state: AppState,
    account_id: &str,
    headers: HeaderMap,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "list_contacts", |_| Ok(())) {
        return o;
    }
    let fixture = state.fixture();
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let top = q.page_size(CONTACTS_DEFAULT_TOP, CONTACTS_MAX_TOP);
    let offset = match q.offset() {
        Some(o) => o,
        None => {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidQueryParameter",
                "$skiptoken did not decode - reset pagination by retrying without it",
            );
        }
    };
    let host = host_or_default(&headers);
    let path = if me_path {
        "/v1.0/me/contacts".to_string()
    } else {
        format!("/v1.0/users/{account_id}/contacts")
    };
    let email = match contact_email_filter(raw_query.as_deref()) {
        Ok(e) => e,
        Err(r) => return *r,
    };

    let value: Vec<Value> = fixture
        .contacts_for(account_id)
        .filter(|c| contact_email_matches(c, email.as_deref()))
        .skip(offset as usize)
        .take(top as usize)
        .map(|c| serialize_contact(&fixture, c))
        .collect();
    let next_offset_val = (offset as usize) + value.len();
    let has_more = fixture
        .contacts_for(account_id)
        .filter(|c| contact_email_matches(c, email.as_deref()))
        .nth(next_offset_val)
        .is_some();

    let mut envelope = Map::new();
    envelope.insert(
        "@odata.context".to_string(),
        Value::String("https://graph.microsoft.com/v1.0/$metadata#contacts".to_string()),
    );
    envelope.insert("value".to_string(), Value::Array(value));
    if has_more {
        let next_off = u32::try_from(next_offset_val).unwrap_or(u32::MAX);
        envelope.insert(
            "@odata.nextLink".to_string(),
            Value::String(odata::build_next_link(
                &host,
                &path,
                raw_query.as_deref(),
                next_off,
            )),
        );
    }
    ok_json(Value::Object(envelope))
}

async fn get_contact_in_folder_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    contact: &str,
) -> Response {
    let folder_owned = folder.to_string();
    let contact_owned = contact.to_string();
    if let Some(o) = super::maybe_override(&state, "get_contact", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)?;
        crate::lua::req_set_str(s, "contact", &contact_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    let folder_id = match resolve_folder(&fixture, folder, account_id) {
        Some(f) => f.id.clone(),
        None => {
            return error(
                StatusCode::NOT_FOUND,
                "ResourceNotFound",
                &format!("contact folder {folder:?} not declared in fixture"),
            );
        }
    };
    match fixture
        .contacts_for(account_id)
        .find(|c| c.id == contact && c.folder_id == folder_id)
    {
        Some(c) => ok_json(serialize_contact(&fixture, c)),
        None => error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("contact {contact:?} not in folder {folder:?}"),
        ),
    }
}

async fn get_contact_impl(state: AppState, account_id: &str, contact: &str) -> Response {
    let contact_owned = contact.to_string();
    if let Some(o) = super::maybe_override(&state, "get_contact", move |s| {
        crate::lua::req_set_str(s, "contact", &contact_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    match fixture.contacts_for(account_id).find(|c| c.id == contact) {
        Some(c) => ok_json(serialize_contact(&fixture, c)),
        None => error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("contact {contact:?} not declared in fixture"),
        ),
    }
}

/// Contact delta. `folder = Some(id)` is the folder-scoped
/// `/contactFolders/{id}/contacts/delta`; `None` is the mailbox-level
/// `/contacts/delta`, which the client drives for its synthetic default
/// book (id `contacts`) since the default Contacts folder has no
/// translated folder id on its side. Real Graph's `/me/contacts`
/// collection is the default Contacts folder's items, so `None`
/// resolves to the account's `is_default` folder; an account with no
/// default folder declared has an empty default book and gets an
/// empty page ending on a deltaLink, never a 404 (a 404 there fails
/// the consumer's whole sync stream).
async fn delta_contacts_impl(
    state: AppState,
    account_id: &str,
    folder: Option<&str>,
    headers: HeaderMap,
    raw_query: Option<String>,
    me_path: bool,
) -> Response {
    let folder_owned = folder.unwrap_or("default").to_string();
    if let Some(o) = super::maybe_override(&state, "delta_contacts", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return o;
    }
    let fixture = state.fixture();
    // An empty folder id matches no contact, which is exactly the
    // empty default book.
    let folder_id = match folder {
        Some(folder) => match resolve_folder(&fixture, folder, account_id) {
            Some(f) => f.id.clone(),
            None => {
                return error(
                    StatusCode::NOT_FOUND,
                    "ResourceNotFound",
                    &format!("contact folder {folder:?} not declared in fixture"),
                );
            }
        },
        None => resolve_folder(&fixture, "default", account_id)
            .map(|f| f.id.clone())
            .unwrap_or_default(),
    };
    let q = odata::OdataQuery::parse(raw_query.as_deref());
    let host = host_or_default(&headers);
    let path = match (folder, me_path) {
        (Some(folder), true) => format!("/v1.0/me/contactFolders/{folder}/contacts/delta"),
        (Some(folder), false) => {
            format!("/v1.0/users/{account_id}/contactFolders/{folder}/contacts/delta")
        }
        (None, true) => "/v1.0/me/contacts/delta".to_string(),
        (None, false) => format!("/v1.0/users/{account_id}/contacts/delta"),
    };
    let context = if folder.is_some() {
        format!(
            "https://graph.microsoft.com/v1.0/$metadata#me/contactFolders(\"{folder_id}\")/contacts"
        )
    } else {
        "https://graph.microsoft.com/v1.0/$metadata#contacts".to_string()
    };

    if q.deltatoken.as_deref() == Some("latest") {
        let delta_link = odata::build_delta_link(
            &host,
            &path,
            raw_query.as_deref(),
            fixture.state_for(account_id),
        );
        return ok_json(json!({
            "@odata.context": context,
            "value": [],
            "@odata.deltaLink": delta_link,
        }));
    }

    if let Some(token) = q.deltatoken.as_deref() {
        let raw = odata::decode_deltatoken(token).unwrap_or("");
        if let Some(delta) = fixture.contact_delta_since(raw, &folder_id) {
            let by_id: std::collections::HashMap<&str, &crate::fixture::Contact> = fixture
                .contacts_for(account_id)
                .filter(|c| c.folder_id == folder_id)
                .map(|c| (c.id.as_str(), c))
                .collect();
            let mut value: Vec<Value> = Vec::new();
            for id in delta.created.iter().chain(delta.updated.iter()) {
                if let Some(c) = by_id.get(id.as_str()) {
                    value.push(serialize_contact(&fixture, c));
                }
            }
            for id in &delta.destroyed {
                value.push(graph_contact_tombstone(id));
            }
            let delta_link = odata::build_delta_link(
                &host,
                &path,
                raw_query.as_deref(),
                fixture.state_for(account_id),
            );
            return ok_json(json!({
                "@odata.context": context,
                "value": value,
                "@odata.deltaLink": delta_link,
            }));
        }
    }

    let top = q.page_size(CONTACTS_DEFAULT_TOP, CONTACTS_MAX_TOP);
    let offset = match q.offset() {
        Some(o) => o,
        None => {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidQueryParameter",
                "$skiptoken did not decode - reset pagination by retrying without it",
            );
        }
    };
    let page: Vec<Value> = fixture
        .contacts_for(account_id)
        .filter(|c| c.folder_id == folder_id)
        .skip(offset as usize)
        .take(top as usize)
        .map(|c| serialize_contact(&fixture, c))
        .collect();
    let next_offset_val = (offset as usize) + page.len();
    let has_more = fixture
        .contacts_for(account_id)
        .filter(|c| c.folder_id == folder_id)
        .nth(next_offset_val)
        .is_some();

    let mut envelope = Map::new();
    envelope.insert("@odata.context".to_string(), Value::String(context));
    envelope.insert("value".to_string(), Value::Array(page));
    if has_more {
        let next_off = u32::try_from(next_offset_val).unwrap_or(u32::MAX);
        envelope.insert(
            "@odata.nextLink".to_string(),
            Value::String(odata::build_next_link(
                &host,
                &path,
                raw_query.as_deref(),
                next_off,
            )),
        );
    } else {
        envelope.insert(
            "@odata.deltaLink".to_string(),
            Value::String(odata::build_delta_link(
                &host,
                &path,
                raw_query.as_deref(),
                fixture.state_for(account_id),
            )),
        );
    }
    ok_json(Value::Object(envelope))
}

// ── Serialisation + helpers ──────────────────────────────────────────

/// The account's default Contacts folder id, if one is declared.
fn default_folder_id(fixture: &Fixture, account_id: &str) -> Option<String> {
    fixture
        .contact_folders_for(account_id)
        .find(|f| f.is_default)
        .map(|f| f.id.clone())
}

/// The parent a folder has on the wire. On real Graph every user
/// contact folder lives under the default Contacts folder, so a
/// fixture folder declared without a parent is a direct child of the
/// account's default folder (when one is declared). The default folder
/// itself has no contact-folder parent.
fn effective_parent(folder: &ContactFolder, default_id: Option<&str>) -> Option<String> {
    if folder.is_default {
        return None;
    }
    folder
        .parent_folder_id
        .clone()
        .or_else(|| default_id.map(str::to_string))
}

fn serialize_folder(folder: &ContactFolder, default_id: Option<&str>) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(folder.id.clone()));
    obj.insert(
        "displayName".to_string(),
        Value::String(folder.display_name.clone()),
    );
    if let Some(parent) = effective_parent(folder, default_id) {
        obj.insert("parentFolderId".to_string(), Value::String(parent));
    }
    Value::Object(obj)
}

// ── Contact mutation (create / update / delete) ─────────────────────
//
// The client's contact writes: create POST .../contacts (default
// folder) or .../contactFolders/{id}/contacts; update PATCH (sparse)
// .../contacts/{id}; delete DELETE .../contacts/{id}. Mutations land
// on the shared `Contact` set through `Fixture::mutate`, recording
// `contact_*` transitions so `contacts/delta` and JMAP
// `ContactCard/changes` observe them. Every Graph contact property a
// write carries is stored or refused with 400 (`apply_graph_body`);
// parts Graph cannot see are carried from the stored contact.

async fn create_contact_default_me(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    create_contact_impl(state, &account_id, None, body).await
}

async fn create_contact_in_folder_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    create_contact_impl(state, &account_id, Some(folder), body).await
}

async fn update_contact_me(
    State(state): State<AppState>,
    Path(contact): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    update_contact_impl(state, &account_id, &contact, headers, body).await
}

async fn delete_contact_me(
    State(state): State<AppState>,
    Path(contact): Path<String>,
    headers: HeaderMap,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delete_contact_impl(state, &account_id, &contact, headers).await
}

async fn create_contact_default_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    create_contact_impl(state, &account_id, None, body).await
}

async fn create_contact_in_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    create_contact_impl(state, &account_id, Some(folder), body).await
}

async fn update_contact_user(
    State(state): State<AppState>,
    Path((user, contact)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    update_contact_impl(state, &account_id, &contact, headers, body).await
}

async fn delete_contact_user(
    State(state): State<AppState>,
    Path((user, contact)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delete_contact_impl(state, &account_id, &contact, headers).await
}

async fn create_contact_impl(
    state: AppState,
    account_id: &str,
    folder: Option<String>,
    body: Value,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "create_contact", |_| Ok(())) {
        return o;
    }
    let folder_id = {
        let fixture = state.fixture();
        match &folder {
            Some(f) => match resolve_folder(&fixture, f, account_id) {
                Some(cf) => cf.id.clone(),
                None => {
                    return error(
                        StatusCode::NOT_FOUND,
                        "ResourceNotFound",
                        &format!("contact folder {f:?} not found"),
                    );
                }
            },
            // No folder named: the default Contacts folder (or the
            // first declared one).
            None => match fixture
                .contact_folders_for(account_id)
                .find(|cf| cf.is_default)
                .or_else(|| fixture.contact_folders_for(account_id).next())
            {
                Some(cf) => cf.id.clone(),
                None => {
                    return error(
                        StatusCode::NOT_FOUND,
                        "ResourceNotFound",
                        "account has no contact folder",
                    );
                }
            },
        }
    };
    let projected = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        create_contact_core(&mut fix, account_id, &folder_id, &body)
    };
    match projected {
        Ok(v) => (StatusCode::CREATED, axum::Json(v)).into_response(),
        Err(msg) => error(StatusCode::BAD_REQUEST, "ErrorInvalidProperty", &msg),
    }
}

async fn update_contact_impl(
    state: AppState,
    account_id: &str,
    contact: &str,
    headers: HeaderMap,
    body: Value,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "update_contact", |_| Ok(())) {
        return o;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let idx = match contact_write_target(&fix, account_id, contact, &headers) {
        Ok(idx) => idx,
        Err(resp) => return resp,
    };
    match update_contact_core(&mut fix, idx, &body) {
        Ok(v) => ok_json(v),
        Err(msg) => error(StatusCode::BAD_REQUEST, "ErrorInvalidProperty", &msg),
    }
}

async fn delete_contact_impl(
    state: AppState,
    account_id: &str,
    contact: &str,
    headers: HeaderMap,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "delete_contact", |_| Ok(())) {
        return o;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let idx = match contact_write_target(&fix, account_id, contact, &headers) {
        Ok(idx) => idx,
        Err(resp) => return resp,
    };
    fix.mutate(|f| {
        let removed = f.contacts.remove(idx);
        MutationDiff {
            contact_destroyed: vec![removed.id],
            contact_destroyed_parents: vec![removed.folder_id],
            ..Default::default()
        }
    });
    StatusCode::NO_CONTENT.into_response()
}

fn contact_write_target(
    fix: &Fixture,
    account_id: &str,
    id: &str,
    headers: &HeaderMap,
) -> Result<usize, Response> {
    let idx = fix
        .contacts
        .iter()
        .position(|c| c.account_id == account_id && c.id == id)
        .ok_or_else(|| {
            error(
                StatusCode::NOT_FOUND,
                "ResourceNotFound",
                &format!("contact {id:?} not found"),
            )
        })?;
    let if_match = super::version::if_match_header(headers);
    if !super::version::matches(if_match.as_deref(), || {
        contact_etag(fix, &fix.contacts[idx])
    }) {
        return Err(error(
            StatusCode::PRECONDITION_FAILED,
            "ErrorPreconditionFailed",
            &format!("If-Match precondition failed for contact {id:?}"),
        ));
    }
    Ok(idx)
}

/// Create a contact from a Graph contact body. `Err` is the 400 message
/// naming what the model cannot store; nothing is minted then.
fn create_contact_core(
    fix: &mut Fixture,
    account_id: &str,
    folder_id: &str,
    body: &Value,
) -> Result<Value, String> {
    let base = Contact {
        id: String::new(),
        account_id: account_id.to_string(),
        folder_id: folder_id.to_string(),
        created_at: None,
        updated_at: None,
        display_name: None,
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
    let mut contact = apply_graph_body(&base, body)?;
    fix.mutate(|f| {
        let new_id = f.mint_contact_id();
        contact.id = new_id.clone();
        f.contacts.push(contact);
        MutationDiff {
            contact_created: vec![new_id],
            ..Default::default()
        }
    });
    Ok(serialize_contact(
        fix,
        fix.contacts.last().expect("contact just created"),
    ))
}

fn update_contact_core(fix: &mut Fixture, idx: usize, body: &Value) -> Result<Value, String> {
    let previous = &fix.contacts[idx];
    let mut updated = apply_graph_body(previous, body)?;
    updated.settle_revision(previous, None);
    let cid = updated.id.clone();
    fix.mutate(|f| {
        f.contacts[idx] = updated;
        MutationDiff {
            contact_updated: vec![cid],
            ..Default::default()
        }
    });
    Ok(serialize_contact(fix, &fix.contacts[idx]))
}

/// The Graph contact properties a write may carry. Read-only echoes
/// (`id`, `parentFolderId`, dates, `@odata.*`) are accepted and ignored; any
/// other non-null property is refused, since the model has no slot for
/// it and dropping it would acknowledge a write that did not happen.
const WRITABLE_KEYS: &[&str] = &[
    "displayName",
    "emailAddresses",
    "homePhones",
    "businessPhones",
    "mobilePhone",
    "companyName",
    "jobTitle",
    "department",
    "personalNotes",
    "homeAddress",
    "businessAddress",
    "otherAddress",
];

/// Apply a Graph contact body (create or sparse PATCH) on top of
/// `stored`. Omitted = untouched; `null` = clear. Parts Graph cannot
/// see (email label / primary, phone primary, address label / primary /
/// formatted, organizations beyond the first) are carried from the
/// stored contact.
fn apply_graph_body(stored: &Contact, body: &Value) -> Result<Contact, String> {
    let Some(obj) = body.as_object() else {
        return Err("contact body must be a JSON object".into());
    };
    for (k, v) in obj {
        if WRITABLE_KEYS.contains(&k.as_str())
            || k == "id"
            || matches!(
                k.as_str(),
                "parentFolderId" | "createdDateTime" | "lastModifiedDateTime"
            )
            || k.starts_with("@odata.")
            || v.is_null()
        {
            continue;
        }
        return Err(format!("contact property {k:?} cannot be stored"));
    }
    let mut c = stored.clone();
    if let Some(v) = obj.get("displayName") {
        c.display_name = opt_string(v, "displayName")?;
    }
    if let Some(v) = obj.get("personalNotes") {
        c.notes = opt_string(v, "personalNotes")?;
    }
    if let Some(v) = obj.get("emailAddresses") {
        let mut emails = parse_graph_emails(v)?;
        carry_hidden(
            &stored.emails,
            &mut emails,
            |e| e.address.clone(),
            |a, b| a.label == b.label && a.primary == b.primary,
            |s, e| {
                e.label = s.label.clone();
                e.primary = s.primary;
            },
            "emailAddresses",
        )?;
        c.emails = emails;
    }
    apply_phones(stored, obj, &mut c)?;
    apply_organization(obj, &mut c)?;
    for slot in AddressSlot::ALL {
        if let Some(v) = obj.get(slot.key()) {
            apply_address(slot, v, &mut c)?;
        }
    }
    c.check_preferences()?;
    Ok(c)
}

fn opt_string(v: &Value, field: &str) -> Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(format!("{field} must be a string or null")),
    }
}

/// Graph's three phone buckets. A stored phone's bucket follows its
/// kind: `mobile` / `cell` -> `mobilePhone`, `work` / `business` ->
/// `businessPhones`, everything else -> `homePhones`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PhoneBucket {
    Home,
    Business,
    Mobile,
}

fn phone_bucket(kind: Option<&str>) -> PhoneBucket {
    match kind {
        Some("mobile" | "cell") => PhoneBucket::Mobile,
        Some("work" | "business") => PhoneBucket::Business,
        _ => PhoneBucket::Home,
    }
}

/// Replace each phone bucket the body names (and only those), keeping
/// the stored phones of the other buckets. A rewritten number keeps the
/// stored entry's `primary`, and its kind when that kind lands in the
/// same bucket (so a `fax` number re-sent through `homePhones` stays a
/// fax).
fn apply_phones(stored: &Contact, obj: &Map<String, Value>, c: &mut Contact) -> Result<(), String> {
    let mut replaced: Vec<PhoneBucket> = Vec::new();
    let mut incoming: Vec<ContactPhone> = Vec::new();
    for (key, bucket, kind) in [
        ("homePhones", PhoneBucket::Home, "home"),
        ("businessPhones", PhoneBucket::Business, "work"),
    ] {
        let Some(v) = obj.get(key) else { continue };
        replaced.push(bucket);
        match v {
            Value::Null => {}
            Value::Array(arr) => {
                for n in arr {
                    let Some(n) = n.as_str() else {
                        return Err(format!("{key} entries must be strings"));
                    };
                    incoming.push(ContactPhone {
                        number: n.to_string(),
                        kind: Some(kind.to_string()),
                        primary: false,
                    });
                }
            }
            _ => return Err(format!("{key} must be an array or null")),
        }
    }
    if let Some(v) = obj.get("mobilePhone") {
        replaced.push(PhoneBucket::Mobile);
        if let Some(n) = opt_string(v, "mobilePhone")? {
            incoming.push(ContactPhone {
                number: n,
                kind: Some("mobile".to_string()),
                primary: false,
            });
        }
    }
    if replaced.is_empty() {
        return Ok(());
    }
    let carried_from: Vec<ContactPhone> = stored
        .phones
        .iter()
        .filter(|p| replaced.contains(&phone_bucket(p.kind.as_deref())))
        .cloned()
        .collect();
    carry_hidden(
        &carried_from,
        &mut incoming,
        |p| p.number.clone(),
        |a, b| a.primary == b.primary && a.kind == b.kind,
        |s, p| {
            p.primary = s.primary;
            if phone_bucket(s.kind.as_deref()) == phone_bucket(p.kind.as_deref()) {
                p.kind = s.kind.clone();
            }
        },
        "phones",
    )?;
    let mut phones: Vec<ContactPhone> = stored
        .phones
        .iter()
        .filter(|p| !replaced.contains(&phone_bucket(p.kind.as_deref())))
        .cloned()
        .collect();
    phones.extend(incoming);
    c.phones = phones;
    Ok(())
}

/// `companyName` / `jobTitle` / `department` are `organizations[0]`.
/// A write edits only that entry (creating it when absent), leaving the
/// rest; an entry left with no field at all is removed.
fn apply_organization(obj: &Map<String, Value>, c: &mut Contact) -> Result<(), String> {
    let company = obj
        .get("companyName")
        .map(|v| opt_string(v, "companyName"))
        .transpose()?;
    let title = obj
        .get("jobTitle")
        .map(|v| opt_string(v, "jobTitle"))
        .transpose()?;
    let department = obj
        .get("department")
        .map(|v| opt_string(v, "department"))
        .transpose()?;
    if company.is_none() && title.is_none() && department.is_none() {
        return Ok(());
    }
    let created = c.organizations.is_empty();
    if created {
        c.organizations.push(ContactOrganization::default());
    }
    let org = &mut c.organizations[0];
    if let Some(v) = company {
        org.name = v;
    }
    if let Some(v) = title {
        org.title = v;
    }
    if let Some(v) = department {
        org.department = v;
    }
    if *org == ContactOrganization::default() {
        c.organizations.remove(0);
    }
    Ok(())
}

/// Graph's three single-valued address properties, keyed by label.
#[derive(Clone, Copy)]
enum AddressSlot {
    Home,
    Business,
    Other,
}

impl AddressSlot {
    const ALL: [Self; 3] = [Self::Home, Self::Business, Self::Other];

    fn key(self) -> &'static str {
        match self {
            Self::Home => "homeAddress",
            Self::Business => "businessAddress",
            Self::Other => "otherAddress",
        }
    }

    /// The label a newly appended address gets.
    fn label(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Business => "work",
            Self::Other => "other",
        }
    }

    fn matches(self, a: &ContactAddress) -> bool {
        matches!(
            (self, a.label.as_deref()),
            (Self::Home, Some("home"))
                | (Self::Business, Some("work" | "business"))
                | (Self::Other, None | Some("other"))
        )
    }
}

/// Graph `physicalAddress` -> the structured parts, `None` when every
/// part is empty (an empty physicalAddress is no address).
fn parse_physical_address(v: &Value, field: &str) -> Result<Option<ContactAddress>, String> {
    let Some(obj) = v.as_object() else {
        return Err(format!("{field} must be an object or null"));
    };
    let mut a = ContactAddress::default();
    for (k, val) in obj {
        let s = match val {
            Value::Null => None,
            Value::String(s) if s.is_empty() => None,
            Value::String(s) => Some(s.clone()),
            _ => return Err(format!("{field}.{k} must be a string or null")),
        };
        match k.as_str() {
            "street" => a.street = s,
            "city" => a.locality = s,
            "state" => a.region = s,
            "postalCode" => a.postal_code = s,
            "countryOrRegion" => a.country = s,
            _ if s.is_none() || k.starts_with("@odata.") => {}
            _ => return Err(format!("{field}.{k} cannot be stored")),
        }
    }
    Ok((!a.is_formatted_only()).then_some(a))
}

/// Write one address slot: an object replaces the structured parts of
/// the one stored address the slot matches (keeping label and primary,
/// and `formatted` only while the structure is unchanged) or appends a
/// new labelled entry; `null` removes the matched entry. Two or more
/// stored candidates are ambiguous and refused.
fn apply_address(slot: AddressSlot, v: &Value, c: &mut Contact) -> Result<(), String> {
    let field = slot.key();
    let incoming = if v.is_null() {
        None
    } else {
        parse_physical_address(v, field)?
    };
    let candidates: Vec<usize> = (0..c.addresses.len())
        .filter(|&i| slot.matches(&c.addresses[i]))
        .collect();
    if candidates.len() > 1 {
        return Err(format!(
            "{field}: the contact holds more than one address for this slot, so the write is ambiguous"
        ));
    }
    match (incoming, candidates.first().copied()) {
        (None, None) => {}
        (None, Some(i)) => {
            c.addresses.remove(i);
        }
        (Some(new), Some(i)) => {
            let a = &mut c.addresses[i];
            if a.structure() != new.structure() {
                a.formatted = None;
            }
            a.street = new.street;
            a.locality = new.locality;
            a.region = new.region;
            a.postal_code = new.postal_code;
            a.country = new.country;
        }
        (Some(mut new), None) => {
            new.label = Some(slot.label().to_string());
            c.addresses.push(new);
        }
    }
    Ok(())
}

fn serialize_physical_address(a: &ContactAddress) -> Value {
    let mut obj = Map::new();
    for (k, v) in [
        ("street", &a.street),
        ("city", &a.locality),
        ("state", &a.region),
        ("postalCode", &a.postal_code),
        ("countryOrRegion", &a.country),
    ] {
        if let Some(v) = v {
            obj.insert(k.to_string(), Value::String(v.clone()));
        }
    }
    Value::Object(obj)
}

/// Graph `emailAddresses` (`[{ address, name? }]`, or `null` = none) ->
/// fixture `ContactEmail`s. An entry without an address, or with a
/// property other than `name` / `address`, is refused.
fn parse_graph_emails(v: &Value) -> Result<Vec<ContactEmail>, String> {
    let arr = match v {
        Value::Null => return Ok(Vec::new()),
        Value::Array(arr) => arr,
        _ => return Err("emailAddresses must be an array or null".into()),
    };
    arr.iter()
        .map(|e| {
            let Some(obj) = e.as_object() else {
                return Err("emailAddresses entries must be objects".to_string());
            };
            for (k, val) in obj {
                if k != "address" && k != "name" && !val.is_null() {
                    return Err(format!("emailAddresses.{k} cannot be stored"));
                }
            }
            let address = match obj.get("address") {
                Some(Value::String(a)) if !a.is_empty() => a.clone(),
                _ => return Err("emailAddresses entry has no address".to_string()),
            };
            let name = obj
                .get("name")
                .map(|n| opt_string(n, "emailAddresses.name"))
                .transpose()?
                .flatten();
            Ok(ContactEmail {
                address,
                name,
                ..Default::default()
            })
        })
        .collect()
}

/// The contact list `$filter`: absent is unfiltered; present, it must
/// be exactly `emailAddresses/any(v:v/address eq '<address>')` - the
/// one shape the client sends (for an exact-address
/// query, with `'` doubled per OData). Whitespace outside the literal is
/// free, the lambda variable any identifier but the same on both sides.
/// Anything else - another shape, an empty value, a repeated `$filter`
/// (which last-wins decoding would otherwise hide) - is 400
/// `BadRequest`, matching the message lists: an unmodelled filter is
/// refused, never answered as the full list or as a different match.
fn contact_email_filter(raw_query: Option<&str>) -> Result<Option<String>, Box<Response>> {
    let filters: Vec<String> = raw_query
        .map(odata::parse_query_pairs)
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| k == "$filter")
        .map(|(_, v)| v)
        .collect();
    match filters.as_slice() {
        [] => Ok(None),
        [one] => parse_contact_email_filter(one).map(Some).ok_or_else(|| {
            Box::new(error(
                StatusCode::BAD_REQUEST,
                "BadRequest",
                &format!(
                    "unsupported contact $filter {one:?}: only emailAddresses/any(a:a/address eq '...') is modelled"
                ),
            ))
        }),
        _ => Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "BadRequest",
            "$filter given more than once",
        ))),
    }
}

/// Parse `emailAddresses/any(v:v/address eq '<lit>')` to the decoded
/// address (`''` is one `'`); `None` for any other text.
fn parse_contact_email_filter(filter: &str) -> Option<String> {
    fn ident(s: &str) -> Option<(&str, &str)> {
        let first = s.chars().next()?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
        let end = s
            .char_indices()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(s.len(), |(i, _)| i);
        Some(s.split_at(end))
    }
    let rest = filter.trim_start().strip_prefix("emailAddresses/any")?;
    let rest = rest.trim_start().strip_prefix('(')?.trim_start();
    let (var, rest) = ident(rest)?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let (var2, rest) = ident(rest)?;
    if var != var2 {
        return None;
    }
    let rest = rest.strip_prefix("/address")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let after_eq = rest.trim_start().strip_prefix("eq")?;
    if !after_eq.starts_with(char::is_whitespace) {
        return None;
    }
    let mut chars = after_eq.trim_start().strip_prefix('\'')?.chars();
    let mut address = String::new();
    loop {
        match chars.next()? {
            '\'' if chars.as_str().starts_with('\'') => {
                chars.next();
                address.push('\'');
            }
            '\'' => break,
            c => address.push(c),
        }
    }
    let tail = chars.as_str().trim_start().strip_prefix(')')?;
    tail.trim().is_empty().then_some(address)
}

/// `true` when the contact matches the parsed email `$filter` (`None`
/// = no filter, matches all). Address comparison is case-insensitive.
fn contact_email_matches(c: &Contact, want: Option<&str>) -> bool {
    match want {
        None => true,
        Some(addr) => c
            .emails
            .iter()
            .any(|e| e.address.eq_ignore_ascii_case(addr)),
    }
}

fn contact_etag(fixture: &Fixture, contact: &Contact) -> String {
    super::version::etag(&super::version::change_key(
        fixture,
        &contact.account_id,
        crate::fixture::RecordKind::Contact,
        &contact.id,
        &contact.id,
    ))
}

fn serialize_contact(fixture: &Fixture, contact: &Contact) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "@odata.etag".into(),
        Value::String(contact_etag(fixture, contact)),
    );
    obj.insert("id".to_string(), Value::String(contact.id.clone()));
    obj.insert(
        "parentFolderId".to_string(),
        Value::String(contact.folder_id.clone()),
    );
    for (key, date) in [
        ("createdDateTime", contact.created_at),
        ("lastModifiedDateTime", contact.updated_at),
    ] {
        if let Some(date) = date {
            obj.insert(key.into(), Value::String(date.to_string()));
        }
    }
    if let Some(name) = &contact.display_name {
        obj.insert("displayName".to_string(), Value::String(name.clone()));
    }
    let emails: Vec<Value> = contact
        .emails
        .iter()
        .map(|e| {
            let mut em = Map::new();
            em.insert("address".to_string(), Value::String(e.address.clone()));
            if let Some(n) = &e.name {
                em.insert("name".to_string(), Value::String(n.clone()));
            }
            Value::Object(em)
        })
        .collect();
    obj.insert("emailAddresses".to_string(), Value::Array(emails));

    // Phones fan out by kind into the Outlook contact shape: `mobile`
    // -> the single `mobilePhone`, `work`/`business` -> `businessPhones`,
    // everything else -> `homePhones`. This is the inverse of
    // `parse_graph_phones` so a written phone round-trips.
    let mut home_phones: Vec<Value> = Vec::new();
    let mut business_phones: Vec<Value> = Vec::new();
    let mut mobile_phone: Option<String> = None;
    for p in &contact.phones {
        match phone_bucket(p.kind.as_deref()) {
            // Graph holds one mobile; a second stored mobile number
            // surfaces under homePhones rather than vanishing.
            PhoneBucket::Mobile if mobile_phone.is_none() => {
                mobile_phone = Some(p.number.clone());
            }
            PhoneBucket::Business => business_phones.push(Value::String(p.number.clone())),
            _ => home_phones.push(Value::String(p.number.clone())),
        }
    }
    obj.insert("homePhones".to_string(), Value::Array(home_phones));
    obj.insert("businessPhones".to_string(), Value::Array(business_phones));
    if let Some(mobile) = mobile_phone {
        obj.insert("mobilePhone".to_string(), Value::String(mobile));
    }

    if let Some(org) = contact.organizations.first() {
        for (k, v) in [
            ("companyName", &org.name),
            ("jobTitle", &org.title),
            ("department", &org.department),
        ] {
            if let Some(v) = v {
                obj.insert(k.to_string(), Value::String(v.clone()));
            }
        }
    }
    for slot in AddressSlot::ALL {
        if let Some(a) = contact.addresses.iter().find(|a| slot.matches(a)) {
            obj.insert(slot.key().to_string(), serialize_physical_address(a));
        }
    }
    if let Some(notes) = &contact.notes {
        obj.insert("personalNotes".to_string(), Value::String(notes.clone()));
    }
    Value::Object(obj)
}

fn graph_contact_tombstone(id: &str) -> Value {
    json!({
        "id": id,
        "@removed": { "reason": "deleted" },
    })
}

/// Look up a folder by id (within the named account), by
/// `is_default = true` ("default" alias), or by lower-case display
/// name. Scoping to one account prevents the `default` alias from
/// resolving across accounts.
fn resolve_folder<'a>(
    fixture: &'a Fixture,
    key: &str,
    account_id: &'a str,
) -> Option<&'a ContactFolder> {
    if key == "default" {
        return fixture
            .contact_folders_for(account_id)
            .find(|f| f.is_default);
    }
    fixture
        .contact_folders_for(account_id)
        .find(|f| f.id == key)
}

fn host_or_default(headers: &HeaderMap) -> String {
    headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("graph.microsoft.com")
        .to_string()
}
