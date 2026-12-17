//! Microsoft Graph mail-sync endpoints.
//!
//! Implements the subset of `/v1.0/me/mailFolders/...` and the
//! parallel `/v1.0/users/{userId}/mailFolders/...` paths
//! ratatoskr's Graph client exercises during initial and delta
//! sync. See `reference/ratatoskr-graph-surface.md`.
//!
//! Stage 3 of the multi-account refactor introduces per-account
//! routing on the Graph mail surface: `/v1.0/me/...` continues to
//! scope to the primary account (matching every v0 single-account
//! fixture); `/v1.0/users/{userId}/...` scopes to the
//! `userId`-named declared account (`me` is accepted as an alias
//! for the primary). Unknown `userId` returns 404
//! `ResourceNotFound`. The same set of inner `*_impl` handlers
//! powers both paths.

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::Response,
    routing::{get, post},
};
use serde_json::{Map, Value, json};

use axum::body::Body as AxumBody;
use axum::http::header;
use axum::response::IntoResponse;

use super::extended_properties as xprops;
use super::{AppState, error, odata, ok_json, search};
use crate::fixture::{
    Address, Attachment, Body, Disposition, Email, Fixture, GraphImportance, Mailbox, MemberPolicy,
    MutationDiff, Role,
};

/// Default page size for messages, matching ratatoskr's BATCH_SIZE.
const MESSAGES_DEFAULT_TOP: u32 = 50;
const MESSAGES_MAX_TOP: u32 = 256;
/// Default page size for folder enumeration.
const FOLDERS_DEFAULT_TOP: u32 = 250;
const FOLDERS_MAX_TOP: u32 = 250;

pub fn router() -> Router<AppState> {
    Router::new()
        // /v1.0/me/...
        .route(
            "/v1.0/me/mailFolders",
            get(list_folders_me).post(create_folder_me),
        )
        .route(
            "/v1.0/me/mailFolders/{folder}",
            get(get_folder_me)
                .patch(rename_folder_me)
                .delete(delete_folder_me),
        )
        .route(
            "/v1.0/me/mailFolders/{folder}/childFolders",
            get(list_child_folders_me).post(create_child_folder_me),
        )
        .route("/v1.0/me/mailFolders/{folder}/move", post(move_folder_me))
        .route(
            "/v1.0/me/mailFolders/{folder}/messages",
            get(list_messages_me),
        )
        .route(
            "/v1.0/me/mailFolders/{folder}/messages/delta",
            get(delta_messages_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}/attachments",
            get(list_message_attachments_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}/attachments/{attachment_id}",
            get(get_message_attachment_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}/attachments/{attachment_id}/$value",
            get(get_message_attachment_value_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}/$value",
            get(get_message_value_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}/singleValueExtendedProperties",
            get(get_message_extended_properties_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}/singleValueExtendedProperties/{property_id}",
            axum::routing::delete(delete_message_extended_property_me),
        )
        .route(
            "/v1.0/me/messages/{message_id}",
            get(get_message_me)
                .patch(patch_message_me)
                .delete(delete_message_me),
        )
        .route("/v1.0/me/messages/{message_id}/move", post(move_message_me))
        .route("/v1.0/me/messages/{message_id}/send", post(send_message_me))
        .route(
            "/v1.0/me/messages",
            get(list_messages_collection_me).post(create_draft_me),
        )
        // JSON batching. bifrost hydrates message metadata by batching
        // per-id GET /me/messages/{id} sub-requests through here.
        .route("/v1.0/$batch", post(batch))
        // /v1.0/users/{userId}/...
        .route(
            "/v1.0/users/{user}/mailFolders",
            get(list_folders_user).post(create_folder_user),
        )
        .route(
            "/v1.0/users/{user}/mailFolders/{folder}",
            get(get_folder_user)
                .patch(rename_folder_user)
                .delete(delete_folder_user),
        )
        .route(
            "/v1.0/users/{user}/mailFolders/{folder}/childFolders",
            get(list_child_folders_user).post(create_child_folder_user),
        )
        .route(
            "/v1.0/users/{user}/mailFolders/{folder}/move",
            post(move_folder_user),
        )
        .route(
            "/v1.0/users/{user}/mailFolders/{folder}/messages",
            get(list_messages_user),
        )
        .route(
            "/v1.0/users/{user}/mailFolders/{folder}/messages/delta",
            get(delta_messages_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/attachments",
            get(list_message_attachments_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/attachments/{attachment_id}",
            get(get_message_attachment_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/attachments/{attachment_id}/$value",
            get(get_message_attachment_value_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/$value",
            get(get_message_value_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/singleValueExtendedProperties",
            get(get_message_extended_properties_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/singleValueExtendedProperties/{property_id}",
            axum::routing::delete(delete_message_extended_property_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}",
            get(get_message_user)
                .patch(patch_message_user)
                .delete(delete_message_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/move",
            post(move_message_user),
        )
        .route(
            "/v1.0/users/{user}/messages/{message_id}/send",
            post(send_message_user),
        )
        .route(
            "/v1.0/users/{user}/messages",
            get(list_messages_collection_user).post(create_draft_user),
        )
}

// ── /me/ route wrappers ─────────────────────────────────────────────

async fn list_folders_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_folders_impl(state, &account_id, headers, raw, /*me_path=*/ true).await
}

async fn get_folder_me(State(state): State<AppState>, Path(folder): Path<String>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_folder_impl(state, &account_id, &folder, /*me_path=*/ true).await
}

async fn list_child_folders_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_child_folders_impl(state, &account_id, &folder, headers, raw, true).await
}

async fn list_messages_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_messages_impl(state, &account_id, &folder, headers, raw, true).await
}

async fn delta_messages_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delta_messages_impl(state, &account_id, &folder, headers, raw, true).await
}

async fn list_message_attachments_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_message_attachments_impl(state, &account_id, &message_id).await
}

async fn get_message_attachment_me(
    State(state): State<AppState>,
    Path((message_id, attachment_id)): Path<(String, String)>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_message_attachment_impl(state, &account_id, &message_id, &attachment_id).await
}

async fn get_message_attachment_value_me(
    State(state): State<AppState>,
    Path((message_id, attachment_id)): Path<(String, String)>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_message_attachment_value_impl(state, &account_id, &message_id, &attachment_id).await
}

async fn get_message_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_message_impl(state, &account_id, &message_id, raw).await
}

async fn get_message_extended_properties_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_message_extended_properties_impl(state, &account_id, &message_id, raw).await
}

async fn delete_message_extended_property_me(
    State(state): State<AppState>,
    Path((message_id, property_id)): Path<(String, String)>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delete_message_extended_property_impl(&state, &account_id, &message_id, &property_id)
}

/// Routed twin of the `$batch` property-clear arm. bifrost only ever
/// sends this batched, but every other message verb is served on both
/// paths through one core, and a surface that exists on only one of
/// them is the kind of asymmetry that hides a bug.
fn delete_message_extended_property_impl(
    state: &AppState,
    account_id: &str,
    message_id: &str,
    property_id: &str,
) -> Response {
    let outcome = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        delete_extended_property_core(&mut fix, account_id, message_id, property_id)
    };
    write_outcome_response(outcome, message_id, StatusCode::NO_CONTENT)
}

async fn get_message_value_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    get_message_value_impl(state, &account_id, &message_id).await
}

async fn patch_message_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    patch_message_impl(
        state,
        &account_id,
        &message_id,
        if_match_header(&headers),
        body,
    )
    .await
}

async fn delete_message_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delete_message_impl(state, &account_id, &message_id, if_match_header(&headers)).await
}

async fn move_message_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    move_message_impl(
        state,
        &account_id,
        &message_id,
        if_match_header(&headers),
        body,
    )
    .await
}

async fn list_messages_collection_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    list_messages_collection_impl(state, &account_id, headers, raw, true).await
}

// ── /users/{user}/ route wrappers ───────────────────────────────────

async fn list_folders_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_folders_impl(state, &account_id, headers, raw, false).await
}

async fn get_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_folder_impl(state, &account_id, &folder, false).await
}

async fn list_child_folders_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_child_folders_impl(state, &account_id, &folder, headers, raw, false).await
}

async fn list_messages_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_messages_impl(state, &account_id, &folder, headers, raw, false).await
}

async fn delta_messages_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delta_messages_impl(state, &account_id, &folder, headers, raw, false).await
}

async fn list_message_attachments_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_message_attachments_impl(state, &account_id, &message_id).await
}

async fn get_message_attachment_user(
    State(state): State<AppState>,
    Path((user, message_id, attachment_id)): Path<(String, String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_message_attachment_impl(state, &account_id, &message_id, &attachment_id).await
}

async fn get_message_attachment_value_user(
    State(state): State<AppState>,
    Path((user, message_id, attachment_id)): Path<(String, String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_message_attachment_value_impl(state, &account_id, &message_id, &attachment_id).await
}

async fn get_message_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_message_impl(state, &account_id, &message_id, raw).await
}

async fn get_message_extended_properties_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_message_extended_properties_impl(state, &account_id, &message_id, raw).await
}

async fn delete_message_extended_property_user(
    State(state): State<AppState>,
    Path((user, message_id, property_id)): Path<(String, String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delete_message_extended_property_impl(&state, &account_id, &message_id, &property_id)
}

async fn get_message_value_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    get_message_value_impl(state, &account_id, &message_id).await
}

async fn patch_message_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    patch_message_impl(
        state,
        &account_id,
        &message_id,
        if_match_header(&headers),
        body,
    )
    .await
}

async fn delete_message_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delete_message_impl(state, &account_id, &message_id, if_match_header(&headers)).await
}

async fn move_message_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    move_message_impl(
        state,
        &account_id,
        &message_id,
        if_match_header(&headers),
        body,
    )
    .await
}

async fn list_messages_collection_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    list_messages_collection_impl(state, &account_id, headers, raw, false).await
}

// ── Inner handlers (account-scoped) ─────────────────────────────────

async fn list_folders_impl(
    state: AppState,
    account_id: &str,
    headers: HeaderMap,
    raw: Option<String>,
    me_path: bool,
) -> Response {
    if let Some(r) = super::maybe_override(&state, "list_folders", |_s| Ok(())) {
        return r;
    }
    let q = odata::OdataQuery::parse(raw.as_deref());
    let host = host_or_default(&headers);

    let fixture = state.fixture();
    let folders: Vec<&Mailbox> = fixture
        .mailboxes_for(account_id)
        .filter(|m| m.parent_id.is_none())
        .collect();

    let total = folders.len() as u64;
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
    let page: Vec<Value> = folders
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|m| folder_value(&fixture, m))
        .collect();

    let base_path = if me_path {
        "/v1.0/me/mailFolders".to_string()
    } else {
        format!("/v1.0/users/{account_id}/mailFolders")
    };
    let next_link = next_offset(offset, top, total)
        .map(|next| odata::build_next_link(&host, &base_path, raw.as_deref(), next));
    let count = q.count.unwrap_or(false).then_some(total);

    ok_json(odata::collection_envelope(
        "https://graph.microsoft.com/v1.0/$metadata#me/mailFolders",
        page,
        next_link,
        None,
        count,
    ))
}

async fn get_folder_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    _me_path: bool,
) -> Response {
    let folder_owned = folder.to_string();
    if let Some(r) = super::maybe_override(&state, "get_folder", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return r;
    }
    let fixture = state.fixture();
    let Some(m) = resolve_folder(&fixture, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let mut v = folder_value(&fixture, m);
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "@odata.context".to_string(),
            Value::String(
                "https://graph.microsoft.com/v1.0/$metadata#me/mailFolders/$entity".to_string(),
            ),
        );
    }
    ok_json(v)
}

async fn list_child_folders_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    headers: HeaderMap,
    raw: Option<String>,
    me_path: bool,
) -> Response {
    let folder_owned = folder.to_string();
    if let Some(r) = super::maybe_override(&state, "list_child_folders", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return r;
    }
    let fixture = state.fixture();
    let Some(parent) = resolve_folder(&fixture, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let q = odata::OdataQuery::parse(raw.as_deref());
    let host = host_or_default(&headers);

    let children: Vec<&Mailbox> = fixture
        .mailboxes_for(account_id)
        .filter(|m| m.parent_id.as_deref() == Some(parent.id.as_str()))
        .collect();
    let total = children.len() as u64;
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
    let page: Vec<Value> = children
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|m| folder_value(&fixture, m))
        .collect();

    let path = if me_path {
        format!("/v1.0/me/mailFolders/{}/childFolders", parent.id)
    } else {
        format!(
            "/v1.0/users/{account_id}/mailFolders/{}/childFolders",
            parent.id
        )
    };
    let next_link = next_offset(offset, top, total)
        .map(|next| odata::build_next_link(&host, &path, raw.as_deref(), next));

    ok_json(odata::collection_envelope(
        "https://graph.microsoft.com/v1.0/$metadata#me/mailFolders('...')/childFolders",
        page,
        next_link,
        None,
        q.count.unwrap_or(false).then_some(total),
    ))
}

async fn list_messages_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    headers: HeaderMap,
    raw: Option<String>,
    me_path: bool,
) -> Response {
    let folder_owned = folder.to_string();
    if let Some(r) = super::maybe_override(&state, "list_messages", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return r;
    }
    let fixture = state.fixture();
    let Some(m) = resolve_folder(&fixture, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let q = odata::OdataQuery::parse(raw.as_deref());
    let host = host_or_default(&headers);
    let expand = match Expand::parse(q.expand.as_deref()) {
        Ok(x) => x,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };

    let list = match search::ListQuery::parse(&q) {
        Ok(l) => l,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };
    let mut messages = fixture
        .inventory_emails_for(account_id)
        .filter(|e| e.mailbox_ids.contains(&m.id) && list.matches(e, &m.id))
        .collect();
    list.finish(&mut messages);
    let total = messages.len() as u64;
    let top = q.page_size(MESSAGES_DEFAULT_TOP, MESSAGES_MAX_TOP);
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
    let page: Vec<Value> = messages
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|e| message_value_for(&fixture, e, &m.id, expand))
        .collect();

    let path = if me_path {
        format!("/v1.0/me/mailFolders/{}/messages", m.id)
    } else {
        format!("/v1.0/users/{account_id}/mailFolders/{}/messages", m.id)
    };
    let next_link = next_offset(offset, top, total)
        .map(|next| odata::build_next_link(&host, &path, raw.as_deref(), next));

    ok_json(odata::collection_envelope(
        "https://graph.microsoft.com/v1.0/$metadata#message",
        page,
        next_link,
        None,
        q.count.unwrap_or(false).then_some(total),
    ))
}

/// `GET /v1.0/me/messages` (account-wide, not folder-scoped). bifrost
/// fetches a whole conversation here via `$filter=conversationId eq
/// '<thread>'` (`pim.rs::message_values_for_thread`) and runs message
/// search via `$filter` or `$search`, both evaluated by
/// `super::search` (an unmodelled shape is a 400, never the full
/// list). Paginates with `$top` / `$skiptoken` like the folder-scoped
/// listing.
async fn list_messages_collection_impl(
    state: AppState,
    account_id: &str,
    headers: HeaderMap,
    raw: Option<String>,
    me_path: bool,
) -> Response {
    if let Some(r) = super::maybe_override(&state, "list_messages", |_| Ok(())) {
        return r;
    }
    let fixture = state.fixture();
    let q = odata::OdataQuery::parse(raw.as_deref());
    let host = host_or_default(&headers);
    let expand = match Expand::parse(q.expand.as_deref()) {
        Ok(x) => x,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };

    let list = match search::ListQuery::parse(&q) {
        Ok(l) => l,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };
    let mut messages: Vec<&Email> = fixture
        .emails_for(account_id)
        .filter(|e| list.matches(e, collection_parent(e)))
        .collect();
    list.finish(&mut messages);

    let total = messages.len() as u64;
    let top = q.page_size(MESSAGES_DEFAULT_TOP, MESSAGES_MAX_TOP);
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
    let page: Vec<Value> = messages
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|e| message_value_for(&fixture, e, collection_parent(e), expand))
        .collect();

    let path = if me_path {
        "/v1.0/me/messages".to_string()
    } else {
        format!("/v1.0/users/{account_id}/messages")
    };
    let next_link = next_offset(offset, top, total)
        .map(|next| odata::build_next_link(&host, &path, raw.as_deref(), next));

    ok_json(odata::collection_envelope(
        "https://graph.microsoft.com/v1.0/$metadata#message",
        page,
        next_link,
        None,
        q.count.unwrap_or(false).then_some(total),
    ))
}

/// The `parentFolderId` the account-wide collection projects a message
/// under (its first mailbox), so a `$filter` on it agrees with the row.
fn collection_parent(e: &Email) -> &str {
    e.mailbox_ids.first().map(String::as_str).unwrap_or("")
}

async fn delta_messages_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    headers: HeaderMap,
    raw: Option<String>,
    me_path: bool,
) -> Response {
    let folder_owned = folder.to_string();
    if let Some(r) = super::maybe_override(&state, "delta_messages", move |s| {
        crate::lua::req_set_str(s, "folder", &folder_owned)
    }) {
        return r;
    }
    let fixture = state.fixture();
    let Some(m) = resolve_folder(&fixture, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let q = odata::OdataQuery::parse(raw.as_deref());
    let host = host_or_default(&headers);
    let expand = match Expand::parse(q.expand.as_deref()) {
        Ok(x) => x,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };
    let path = if me_path {
        format!("/v1.0/me/mailFolders/{}/messages/delta", m.id)
    } else {
        format!(
            "/v1.0/users/{account_id}/mailFolders/{}/messages/delta",
            m.id
        )
    };

    if q.deltatoken.as_deref() == Some("latest") {
        return ok_json(odata::collection_envelope(
            "https://graph.microsoft.com/v1.0/$metadata#message",
            vec![],
            None,
            Some(odata::build_delta_link(
                &host,
                &path,
                raw.as_deref(),
                fixture.state_for(account_id),
            )),
            None,
        ));
    }

    // Follow-up delta: walk the account's change log between the
    // client-supplied `$deltatoken` and the current state (the same
    // walk `calendarView/delta` does). Created / updated ids whose live
    // email currently lives in this folder project as full message
    // bodies; destroyed ids become Graph `@removed` tombstones. An
    // unknown / evicted token (`graph_message_delta_since_account` ->
    // `None`) falls through to a full bootstrap dump below. Ids are
    // Graph item ids (`Email::graph_id`), so a draft content edit, which
    // replaces the email under the item, is one updated row.
    //
    // Note: an email update that *moved* the message out of this folder
    // is not surfaced as an `@removed` here - the change log records no
    // per-mailbox parent for email updates (only for destroys), so the
    // walker can only filter created / updated against the live folder
    // membership. A move shows up as the message appearing in the
    // destination folder's delta; the source folder's delta drops it
    // silently. JMAP `Email/changes` has the same coarseness.
    if let Some(token) = q.deltatoken.as_deref() {
        let since = odata::decode_deltatoken(token).unwrap_or("");
        if let Some(delta) = fixture.graph_message_delta_since_account(since, account_id) {
            let by_id: std::collections::HashMap<&str, &Email> = fixture
                .emails_for(account_id)
                .filter(|e| e.mailbox_ids.iter().any(|id| id == &m.id))
                .map(|e| (e.graph_id(), e))
                .collect();
            let mut value: Vec<Value> = Vec::new();
            for id in delta.created.iter().chain(delta.updated.iter()) {
                if let Some(e) = by_id.get(id.as_str()) {
                    value.push(message_value_for(&fixture, e, &m.id, expand));
                }
            }
            for id in &delta.destroyed {
                value.push(graph_message_tombstone(id));
            }
            return ok_json(odata::collection_envelope(
                "https://graph.microsoft.com/v1.0/$metadata#message",
                value,
                None,
                Some(odata::build_delta_link(
                    &host,
                    &path,
                    raw.as_deref(),
                    fixture.state_for(account_id),
                )),
                None,
            ));
        }
    }

    // Tokenless delta is also bifrost's inventory walk. Tokened
    // delta (including its bootstrap fallback) uses live rows only.
    let mut messages = if q.deltatoken.is_none() {
        folder_messages(fixture.inventory_emails_for(account_id), &m.id)
    } else {
        folder_messages(fixture.emails_for(account_id), &m.id)
    };
    messages.sort_by(|a, b| {
        b.received_at
            .cmp(&a.received_at)
            .then_with(|| a.graph_id().cmp(b.graph_id()))
    });
    let total = messages.len() as u64;
    let top = q.page_size(MESSAGES_DEFAULT_TOP, MESSAGES_MAX_TOP);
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
    let page: Vec<Value> = messages
        .iter()
        .skip(offset as usize)
        .take(top as usize)
        .map(|e| message_value_for(&fixture, e, &m.id, expand))
        .collect();

    let (next_link, delta_link) = match next_offset(offset, top, total) {
        Some(next) => (
            Some(odata::build_next_link(&host, &path, raw.as_deref(), next)),
            None,
        ),
        None => (
            None,
            Some(odata::build_delta_link(
                &host,
                &path,
                raw.as_deref(),
                fixture.state_for(account_id),
            )),
        ),
    };

    ok_json(odata::collection_envelope(
        "https://graph.microsoft.com/v1.0/$metadata#message",
        page,
        next_link,
        delta_link,
        None,
    ))
}

async fn list_message_attachments_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
) -> Response {
    let fixture = state.fixture();
    let Some(email) = fixture.graph_email(account_id, message_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("message {message_id:?} not found"),
        );
    };
    let value: Vec<Value> = email
        .attachments
        .iter()
        .map(|a| graph_attachment_value(email.graph_id(), a, true))
        .collect();
    ok_json(odata::collection_envelope(
        &format!("$metadata#users('me')/messages('{message_id}')/attachments"),
        value,
        None,
        None,
        None,
    ))
}

async fn get_message_attachment_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    attachment_id: &str,
) -> Response {
    state
        .shared
        .latency
        .sleep_for_attachment(attachment_id)
        .await;
    let fixture = state.fixture();
    let Some((email, att)) =
        find_email_with_attachment(&fixture, account_id, message_id, attachment_id)
    else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("attachment {attachment_id:?} on message {message_id:?} not found"),
        );
    };
    ok_json(graph_attachment_value(email.graph_id(), att, true))
}

async fn get_message_attachment_value_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    attachment_id: &str,
) -> Response {
    state
        .shared
        .latency
        .sleep_for_attachment(attachment_id)
        .await;
    let fixture = state.fixture();
    let Some((_, att)) =
        find_email_with_attachment(&fixture, account_id, message_id, attachment_id)
    else {
        return error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("attachment {attachment_id:?} on message {message_id:?} not found"),
        );
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, att.content_type.clone())],
        AxumBody::from(att.data.clone()),
    )
        .into_response()
}

// ── Folder projection ───────────────────────────────────────────────

/// Resolve `folder` against the named account's mailbox set. Accepts
/// either the literal mailbox id or a well-known role alias
/// (`inbox`, `drafts`, ...). Scoped to one account so that a
/// shared-mailbox request that names "inbox" doesn't accidentally
/// resolve to the primary account's inbox.
fn resolve_folder<'a>(
    fixture: &'a Fixture,
    folder: &str,
    account_id: &'a str,
) -> Option<&'a Mailbox> {
    if let Some(m) = fixture.mailboxes_for(account_id).find(|m| m.id == folder) {
        return Some(m);
    }
    let role = role_from_alias(folder)?;
    fixture
        .mailboxes_for(account_id)
        .find(|m| m.role == Some(role))
}

fn role_from_alias(alias: &str) -> Option<Role> {
    Some(match alias.to_ascii_lowercase().as_str() {
        "inbox" => Role::Inbox,
        "drafts" => Role::Drafts,
        "sentitems" => Role::Sent,
        "deleteditems" => Role::Trash,
        "junkemail" => Role::Junk,
        "archive" => Role::Archive,
        _ => return None,
    })
}

fn well_known_name_for(role: Option<Role>) -> Option<&'static str> {
    Some(match role? {
        Role::Inbox => "inbox",
        Role::Drafts => "drafts",
        Role::Sent => "sentItems",
        Role::Trash => "deletedItems",
        Role::Junk => "junkEmail",
        Role::Archive => "archive",
        Role::Important => return None,
    })
}

// ── mailFolder mutation (create / rename / move / delete) ───────────
//
// bifrost's container pipeline (pim.rs): create POST .../mailFolders
// [/{parent}/childFolders] {displayName}; rename PATCH
// .../mailFolders/{id} {displayName}; move POST .../mailFolders/{id}/
// move {destinationId} (the literal `msgfolderroot` means top level);
// delete DELETE .../mailFolders/{id}. Mutations land on the shared
// `Mailbox` set through `Fixture::mutate`, recording `mailbox_*`
// transitions so JMAP `Mailbox/changes` observes them. v0 folder
// delete removes the folder only - it does not cascade to the
// messages that referenced it.

async fn create_folder_me(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    create_folder_impl(state, &account_id, None, body).await
}

async fn create_child_folder_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    create_folder_impl(state, &account_id, Some(folder), body).await
}

async fn rename_folder_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    rename_folder_impl(state, &account_id, &folder, body).await
}

async fn move_folder_me(
    State(state): State<AppState>,
    Path(folder): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    move_folder_impl(state, &account_id, &folder, body).await
}

async fn delete_folder_me(State(state): State<AppState>, Path(folder): Path<String>) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    delete_folder_impl(state, &account_id, &folder).await
}

async fn create_folder_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    create_folder_impl(state, &account_id, None, body).await
}

async fn create_child_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    create_folder_impl(state, &account_id, Some(folder), body).await
}

async fn rename_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    rename_folder_impl(state, &account_id, &folder, body).await
}

async fn move_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    move_folder_impl(state, &account_id, &folder, body).await
}

async fn delete_folder_user(
    State(state): State<AppState>,
    Path((user, folder)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    delete_folder_impl(state, &account_id, &folder).await
}

async fn create_folder_impl(
    state: AppState,
    account_id: &str,
    parent: Option<String>,
    body: Value,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "create_folder", |_| Ok(())) {
        return o;
    }
    let Some(name) = body
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "mailFolder create requires a non-empty displayName",
        );
    };
    let name = name.to_string();
    // Resolve the parent (childFolders) to its real id, or 404.
    let parent_id = match &parent {
        Some(p) => {
            let fixture = state.fixture();
            match resolve_folder(&fixture, p, account_id) {
                Some(m) => Some(m.id.clone()),
                None => {
                    return error(
                        StatusCode::NOT_FOUND,
                        "ErrorItemNotFound",
                        &format!("parent mailFolder {p:?} not found"),
                    );
                }
            }
        }
        None => None,
    };
    let folder = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        create_folder_core(&mut fix, account_id, parent_id, name)
    };
    (StatusCode::CREATED, axum::Json(folder)).into_response()
}

async fn rename_folder_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    body: Value,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "rename_folder", |_| Ok(())) {
        return o;
    }
    let Some(name) = body.get("displayName").and_then(Value::as_str) else {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "mailFolder rename requires a displayName",
        );
    };
    let Some(folder_id) = resolve_folder_id(&state, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let projected = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        rename_folder_core(&mut fix, account_id, &folder_id, name)
    };
    match projected {
        Some(v) => ok_json(v),
        None => error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            "mailFolder vanished",
        ),
    }
}

async fn move_folder_impl(
    state: AppState,
    account_id: &str,
    folder: &str,
    body: Value,
) -> Response {
    if let Some(o) = super::maybe_override(&state, "move_folder", |_| Ok(())) {
        return o;
    }
    let Some(dest) = body
        .get("destinationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "move requires a non-empty destinationId",
        );
    };
    // The well-known root sentinel re-parents to top level.
    let new_parent = if dest.eq_ignore_ascii_case("msgfolderroot") {
        None
    } else {
        Some(dest.to_string())
    };
    let Some(folder_id) = resolve_folder_id(&state, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let projected = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        move_folder_core(&mut fix, account_id, &folder_id, new_parent.as_deref())
    };
    match projected {
        Some(v) => ok_json(v),
        None => error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            "mailFolder vanished",
        ),
    }
}

async fn delete_folder_impl(state: AppState, account_id: &str, folder: &str) -> Response {
    if let Some(o) = super::maybe_override(&state, "delete_folder", |_| Ok(())) {
        return o;
    }
    let Some(folder_id) = resolve_folder_id(&state, folder, account_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("mailFolder {folder:?} not found"),
        );
    };
    let outcome = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        delete_folder_core(&mut fix, account_id, &folder_id)
    };
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err((status, code, message)) => error(status, code, &message),
    }
}

/// Resolve a folder id-or-alias to its real mailbox id under a brief
/// read guard (dropped before any subsequent write).
fn resolve_folder_id(state: &AppState, folder: &str, account_id: &str) -> Option<String> {
    let fixture = state.fixture();
    resolve_folder(&fixture, folder, account_id).map(|m| m.id.clone())
}

fn create_folder_core(
    fix: &mut Fixture,
    account_id: &str,
    parent_id: Option<String>,
    name: String,
) -> Value {
    let new_id = fix.mint_mailbox_id();
    let mailbox = Mailbox {
        id: new_id.clone(),
        account_id: account_id.to_string(),
        name,
        role: None,
        parent_id,
        sort_order: None,
        is_subscribed: true,
    };
    let mut projected = Value::Null;
    let _ = fix.mutate(|f| {
        f.mailboxes.push(mailbox.clone());
        projected = folder_value(f, &mailbox);
        MutationDiff {
            mailbox_created: vec![new_id.clone()],
            ..Default::default()
        }
    });
    projected
}

fn rename_folder_core(
    fix: &mut Fixture,
    account_id: &str,
    folder_id: &str,
    name: &str,
) -> Option<Value> {
    let acct = account_id.to_string();
    let fid = folder_id.to_string();
    let mut projected = None;
    let _ = fix.mutate(|f| {
        let Some(idx) = f
            .mailboxes
            .iter()
            .position(|m| m.account_id == acct && m.id == fid)
        else {
            return MutationDiff::default();
        };
        f.mailboxes[idx].name = name.to_string();
        let m = f.mailboxes[idx].clone();
        projected = Some(folder_value(f, &m));
        MutationDiff {
            mailbox_updated: vec![fid.clone()],
            ..Default::default()
        }
    });
    projected
}

fn move_folder_core(
    fix: &mut Fixture,
    account_id: &str,
    folder_id: &str,
    new_parent: Option<&str>,
) -> Option<Value> {
    let acct = account_id.to_string();
    let fid = folder_id.to_string();
    let mut projected = None;
    let _ = fix.mutate(|f| {
        let Some(idx) = f
            .mailboxes
            .iter()
            .position(|m| m.account_id == acct && m.id == fid)
        else {
            return MutationDiff::default();
        };
        f.mailboxes[idx].parent_id = new_parent.map(str::to_string);
        let m = f.mailboxes[idx].clone();
        projected = Some(folder_value(f, &m));
        MutationDiff {
            mailbox_updated: vec![fid.clone()],
            ..Default::default()
        }
    });
    projected
}

/// `DELETE mailFolders/{id}` with Exchange's folder lifecycle:
///
/// - A default (role-bearing) folder cannot be deleted, and neither can a
///   folder with one in its subtree: `ErrorDeleteDistinguishedFolder`
///   (the EWS code; Graph documents no specific code, so this is the
///   mock's chosen shape).
/// - Outside Deleted Items, delete is RECOVERABLE: the folder moves under
///   Deleted Items with its subtree and messages untouched, a plain
///   `mailbox_updated`.
/// - Inside Deleted Items it is permanent: the whole subtree goes, leaves
///   first, and every message in it is destroyed
///   (`MemberPolicy::DestroyAll`).
/// - An account with no `role = "trash"` mailbox cannot express the
///   recoverable branch, so the delete is refused as a fixture gap rather
///   than silently made permanent.
fn delete_folder_core(
    fix: &mut Fixture,
    account_id: &str,
    folder_id: &str,
) -> Result<(), (StatusCode, &'static str, String)> {
    if !fix
        .mailboxes
        .iter()
        .any(|m| m.account_id == account_id && m.id == folder_id)
    {
        return Err((
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            format!("mailFolder {folder_id:?} not found"),
        ));
    }
    // Subtree, parents before children; reversed it is leaves first.
    let mut subtree = vec![folder_id.to_string()];
    let mut i = 0;
    while i < subtree.len() {
        let parent = subtree[i].clone();
        subtree.extend(
            fix.mailboxes
                .iter()
                .filter(|m| m.parent_id.as_deref() == Some(parent.as_str()))
                .map(|m| m.id.clone()),
        );
        i += 1;
    }
    if let Some(m) = fix
        .mailboxes
        .iter()
        .find(|m| subtree.contains(&m.id) && m.role.is_some())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "ErrorDeleteDistinguishedFolder",
            format!(
                "mailFolder {:?} is a default folder and cannot be deleted",
                m.id
            ),
        ));
    }
    let Some(trash) = fix
        .mailboxes_for(account_id)
        .find(|m| m.role == Some(Role::Trash))
        .map(|m| m.id.clone())
    else {
        return Err((
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "folder delete moves the folder to Deleted Items, but the account declares \
             no `role = \"trash\"` mailbox; add one to the fixture"
                .to_string(),
        ));
    };
    let mut inside_trash = false;
    let mut cur = fix
        .mailbox_by_id(folder_id)
        .and_then(|m| m.parent_id.clone());
    while let Some(p) = cur {
        if p == trash {
            inside_trash = true;
            break;
        }
        cur = fix.mailbox_by_id(&p).and_then(|m| m.parent_id.clone());
    }
    let fid = folder_id.to_string();
    let _ = fix.mutate(move |f| {
        let mut diff = MutationDiff::default();
        if inside_trash {
            for id in subtree.iter().rev() {
                f.destroy_mailbox_cascade(id, MemberPolicy::DestroyAll, &mut diff);
            }
        } else if let Some(m) = f.mailboxes.iter_mut().find(|m| m.id == fid) {
            m.parent_id = Some(trash);
            diff.mailbox_updated.push(fid.clone());
        }
        diff
    });
    Ok(())
}

fn folder_value(fixture: &Fixture, m: &Mailbox) -> Value {
    let messages_in = fixture
        .emails_for(&m.account_id)
        .filter(|e| e.mailbox_ids.iter().any(|id| id == &m.id))
        .collect::<Vec<_>>();
    let total = messages_in.len() as u64;
    let unread = messages_in
        .iter()
        .filter(|e| !e.keywords.iter().any(|k| k == "$seen"))
        .count() as u64;
    let child_count = fixture
        .mailboxes_for(&m.account_id)
        .filter(|c| c.parent_id.as_deref() == Some(m.id.as_str()))
        .count() as u64;

    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(m.id.clone()));
    obj.insert("displayName".to_string(), Value::String(m.name.clone()));
    obj.insert(
        "parentFolderId".to_string(),
        match &m.parent_id {
            Some(p) => Value::String(p.clone()),
            None => Value::Null,
        },
    );
    obj.insert("childFolderCount".to_string(), json!(child_count));
    obj.insert("unreadItemCount".to_string(), json!(unread));
    obj.insert("totalItemCount".to_string(), json!(total));
    obj.insert(
        "wellKnownName".to_string(),
        match well_known_name_for(m.role) {
            Some(name) => Value::String(name.to_string()),
            None => Value::Null,
        },
    );
    Value::Object(obj)
}

// ── Message projection ──────────────────────────────────────────────

/// Graph-style deletion stub for `messages/delta`. Mirrors the
/// `events/delta` tombstone shape (`graph_event_tombstone`): a bare
/// `{ id, @removed }` so a delta consumer prunes the message from its
/// cache.
fn graph_message_tombstone(id: &str) -> Value {
    json!({
        "id": id,
        "@removed": { "reason": "deleted" },
    })
}

fn folder_messages<'a>(
    emails: impl Iterator<Item = &'a Email>,
    mailbox_id: &str,
) -> Vec<&'a Email> {
    emails
        .filter(|email| email.mailbox_ids.iter().any(|id| id == mailbox_id))
        .collect()
}

/// `GET /v1.0/me/messages/{id}` (and the `/users/{user}` twin).
/// bifrost reads single messages here both directly and - via the
/// `$batch` envelope - for metadata hydration of every id surfaced by
/// `messages/delta`. Without it the bare `/me/messages/{id}` path
/// fell to the catchall 404 and hydration could not complete.
async fn get_message_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    raw: Option<String>,
) -> Response {
    let message_owned = message_id.to_string();
    if let Some(r) = super::maybe_override(&state, "get_message", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_owned)
    }) {
        return r;
    }
    let fixture = state.fixture();
    let q = odata::OdataQuery::parse(raw.as_deref());
    let expand = match Expand::parse(q.expand.as_deref()) {
        Ok(x) => x,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };
    match message_get_value(&fixture, account_id, message_id, expand) {
        Some(mut v) => {
            // Real Graph also returns the etag in an `ETag` HTTP header
            // on a single-resource GET; mirror it alongside the
            // `@odata.etag` body field bifrost actually reads.
            let etag = v
                .get("@odata.etag")
                .and_then(Value::as_str)
                .map(String::from);
            if let Value::Object(ref mut m) = v {
                m.insert(
                    "@odata.context".to_string(),
                    Value::String(
                        "https://graph.microsoft.com/v1.0/$metadata#message/$entity".into(),
                    ),
                );
            }
            let mut resp = ok_json(v);
            if let Some(etag) = etag
                && let Ok(hv) = HeaderValue::from_str(&etag)
            {
                resp.headers_mut().insert(axum::http::header::ETAG, hv);
            }
            resp
        }
        None => error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("message {message_id:?} not found"),
        ),
    }
}

/// `GET /v1.0/me/messages/{id}/singleValueExtendedProperties` (and the
/// `/users/{user}` twin) - the nested-collection form of the extended
/// property read. bifrost drives this shape batched; the direct route
/// exists so the surface is reachable unbatched too and the two share
/// one projection.
async fn get_message_extended_properties_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    raw: Option<String>,
) -> Response {
    let fixture = state.fixture();
    let q = odata::OdataQuery::parse(raw.as_deref());
    let selection = match collection_selection(q.filter.as_deref()) {
        Ok(s) => s,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BadRequest", &e),
    };
    match message_extended_properties_value(&fixture, account_id, message_id, selection) {
        Some(v) => ok_json(v),
        None => error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("message {message_id:?} not found"),
        ),
    }
}

/// `GET /v1.0/me/messages/{id}/$value` - the assembled RFC 822
/// message bytes. bifrost's `open_raw_rfc822` (blob.rs) defers real
/// body bytes to this endpoint after metadata hydration. Reuses the
/// IMAP module's `assembled_rfc822` so the Graph and IMAP body
/// surfaces agree byte-for-byte (multipart/mixed when the email
/// carries attachments).
async fn get_message_value_impl(state: AppState, account_id: &str, message_id: &str) -> Response {
    let message_owned = message_id.to_string();
    if let Some(r) = super::maybe_override(&state, "get_message_value", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_owned)
    }) {
        return r;
    }
    let fixture = state.fixture();
    let Some(e) = fixture.graph_email(account_id, message_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("message {message_id:?} not found"),
        );
    };
    let bytes = crate::imap::assembled_rfc822(e);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain".to_string())],
        AxumBody::from(bytes),
    )
        .into_response()
}

/// `PATCH /v1.0/me/messages/{id}` - the message-flag writeback
/// bifrost's mutation pipeline drives (mark read, flag/star,
/// categorize, set importance), both directly and as `$batch`
/// sub-requests. Maps the Graph fields onto fixture keywords:
/// `isRead` <-> `$seen`, `flag.flagStatus: flagged` <-> `$flagged`,
/// `categories[]` <-> the email's non-`$` (user) keywords.
/// `importance` is stored as Graph metadata, independently of MIME.
/// Records an `email_updated` transition so the change surfaces in
/// the next `messages/delta`. The optional `If-Match` precondition is
/// honoured against the message's `@odata.etag` (see [`email_etag`] /
/// [`check_if_match`]): a wildcard or matching etag proceeds, a
/// mismatch returns 412 `ErrorPreconditionFailed`.
async fn patch_message_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    if_match: Option<String>,
    body: Value,
) -> Response {
    let message_owned = message_id.to_string();
    if let Some(o) = super::maybe_override(&state, "patch_message", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_owned)
    }) {
        return o;
    }
    let outcome = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        patch_message_core(
            &mut fix,
            account_id,
            message_id,
            &body,
            if_match.as_deref(),
            true,
        )
    };
    // Scheduled-send acknowledgement: bifrost's Graph deferred send
    // PATCHes `PidTagDeferredSendTime` (`SystemTime 0x3FEF`) directly
    // onto the draft for send and reschedule. The batch core refuses
    // this property. The mock has no scheduler, so it accepts and
    // acknowledges the hold time, recording it as a distinct request-log
    // entry so a harness can gate the delegated scheduled path on the
    // exact hold-until value transmitted. Recorded only once the PATCH
    // applied: a refused or failed one acknowledged nothing.
    if matches!(outcome, WriteOutcome::Applied(_))
        && let Some(hold_until) = deferred_send_time(&body)
    {
        state.shared.request_log.record_with_conn(
            "graph",
            "deferred-send".to_string(),
            json!({ "message_id": message_id, "hold_until": hold_until }),
            None,
        );
    }
    write_outcome_response(outcome, message_id, StatusCode::OK)
}

/// Shape a [`WriteOutcome`] into the direct-HTTP wire response.
/// `success_status` is the 2xx the applied path returns when it
/// carries a projected body (200 for PATCH, 201 for move).
fn write_outcome_response(
    outcome: WriteOutcome,
    message_id: &str,
    success_status: StatusCode,
) -> Response {
    match outcome {
        WriteOutcome::Applied(Some(v)) => (success_status, Json(v)).into_response(),
        WriteOutcome::Applied(None) => StatusCode::NO_CONTENT.into_response(),
        WriteOutcome::NotFound => error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("message {message_id:?} not found"),
        ),
        WriteOutcome::PreconditionFailed => error(
            StatusCode::PRECONDITION_FAILED,
            "ErrorPreconditionFailed",
            &format!("If-Match precondition failed for message {message_id:?}"),
        ),
        WriteOutcome::Refused(r) => error(StatusCode::BAD_REQUEST, r.code, &r.message),
    }
}

// ── Message mutation cores ──────────────────────────────────────────
//
// Sync helpers operating on `&mut Fixture`, shared by the direct
// PATCH/DELETE/move handlers and the `$batch` write path (bifrost
// routes message writes through `$batch`, so the batch path is the
// one it actually exercises). Each runs the mutation under
// `Fixture::mutate` to record the change-log transition. Returning
// the projection (or a found flag) lets the caller shape the wire
// response (direct HTTP vs batch sub-response).

/// Outcome of a Graph message mutation core after the optional
/// `If-Match` precondition is evaluated.
enum WriteOutcome {
    /// Mutation applied. Carries the projected message body for PATCH
    /// / move; `None` for DELETE (204, no body).
    Applied(Option<Value>),
    /// No message with that id in the account (404 `ErrorItemNotFound`).
    NotFound,
    /// `If-Match` was present and did not match the message's current
    /// etag (Graph 412 `ErrorPreconditionFailed`). bifrost maps a 412
    /// to a concurrency conflict (never a silent skip).
    PreconditionFailed,
    /// The request names a write the mock refuses rather than store
    /// inexactly (a reply-threading value or target it cannot hold; see
    /// `super::extended_properties`). 400 with the refusal's code;
    /// nothing was changed.
    Refused(xprops::Refusal),
}

/// Read an `If-Match` value from an axum request header map. HTTP
/// header names are case-insensitive, so `HeaderMap::get` already
/// normalizes; an absent header means "no precondition".
fn if_match_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Read an `If-Match` value from a `$batch` sub-request's `headers`
/// JSON object. bifrost serializes the key as `"If-Match"`; match it
/// case-insensitively to be liberal in what we accept.
fn if_match_json(headers: Option<&Value>) -> Option<String> {
    headers?
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("if-match"))
        .and_then(|(_, v)| v.as_str())
        .map(str::to_string)
}

/// Evaluate an optional `If-Match` precondition against the message's
/// current etag. `Some(_)` short-circuits the caller (NotFound /
/// PreconditionFailed); `None` means "proceed with the mutation".
/// `If-Match: *` matches any existing resource (RFC 7232 wildcard).
fn check_if_match(
    fix: &Fixture,
    account_id: &str,
    message_id: &str,
    if_match: Option<&str>,
) -> Option<WriteOutcome> {
    if fix.graph_email(account_id, message_id).is_none() {
        return Some(WriteOutcome::NotFound);
    }
    if let Some(req) = if_match {
        let req = req.trim();
        if req != "*" && req != email_etag(fix, account_id, message_id) {
            return Some(WriteOutcome::PreconditionFailed);
        }
    }
    None
}

/// Apply a Graph message PATCH, honouring the optional `If-Match`
/// precondition bifrost's `SetFlags` mutation always supplies.
///
/// The reply-threading extended properties (`String 0x1042` /
/// `String 0x1039`, bifrost's `draft_update`) are validated and gated
/// against the stored message before anything applies, so a refused
/// PATCH changes nothing; every other extended property in the body is
/// ignored, as every other unmodelled PATCH field is.
fn patch_message_core(
    fix: &mut Fixture,
    account_id: &str,
    message_id: &str,
    body: &Value,
    if_match: Option<&str>,
    allow_deferred_send: bool,
) -> WriteOutcome {
    if let Some(outcome) = check_if_match(fix, account_id, message_id, if_match) {
        return outcome;
    }
    let acct = account_id.to_string();
    let mid = message_id.to_string();
    let Some(idx) = fix.graph_email_index(&acct, &mid) else {
        return WriteOutcome::NotFound;
    };
    let (writes, properties) = match body_extended_properties(body).and_then(xprops::plan) {
        Ok(planned) => planned,
        Err(r) => return WriteOutcome::Refused(r),
    };
    let mut deferred_seen = false;
    for (id, _) in &properties {
        if xprops::Property::parse_id(id).is_some() {
            continue;
        }
        if allow_deferred_send && is_deferred_send_property(id) && !deferred_seen {
            deferred_seen = true;
            continue;
        }
        return WriteOutcome::Refused(xprops::Refusal::invalid(format!(
            "singleValueExtendedProperties PATCH does not support {id}"
        )));
    }
    let stored = &fix.emails[idx];
    if let Err(r) = xprops::check(stored, &writes) {
        return WriteOutcome::Refused(r);
    }
    let mut email = stored.clone();
    if let Some(value) = body.get("importance") {
        let Some(importance) = value.as_str().and_then(GraphImportance::parse) else {
            return WriteOutcome::Refused(xprops::Refusal::invalid(
                "importance must be low, normal, or high".to_string(),
            ));
        };
        email.graph_importance = importance;
    }
    if let Err(r) = apply_draft_content_patch(&mut email, body) {
        return WriteOutcome::Refused(r);
    }
    writes.apply(&mut email);
    // A content change replaces the email under the Graph item (see
    // `Fixture::replace_email_content`); a replayed edit, or one that
    // only touches flags, keeps the email, its id and its UIDs.
    let content_changed = !stored.same_content(&email);
    apply_graph_message_patch(&mut email, body);
    let mut projected = None;
    let _ = fix.mutate(|f| {
        let mut diff = MutationDiff::default();
        if content_changed {
            f.replace_email_content(idx, email, &mut diff);
        } else {
            f.emails[idx] = email;
            diff.email_updated.push(f.emails[idx].id.clone());
        }
        let email = &f.emails[idx];
        let parent = email.mailbox_ids.first().cloned().unwrap_or_default();
        let etag = email_etag(f, &acct, &mid);
        projected = Some(message_value(email, &parent, Expand::default(), &etag));
        diff
    });
    WriteOutcome::Applied(projected)
}

/// Permanently delete a message, honouring the optional `If-Match`
/// precondition (bifrost's `Destroy` sends one only when it has a
/// cached etag). Retires the message's UID slots and records
/// `email_destroyed`.
fn delete_message_core(
    fix: &mut Fixture,
    account_id: &str,
    message_id: &str,
    if_match: Option<&str>,
) -> WriteOutcome {
    if let Some(outcome) = check_if_match(fix, account_id, message_id, if_match) {
        return outcome;
    }
    let acct = account_id.to_string();
    let Some((mid, mailboxes, owner)) = fix
        .graph_email(&acct, message_id)
        .map(|e| (e.id.clone(), e.mailbox_ids.clone(), e.account_id.clone()))
    else {
        return WriteOutcome::NotFound;
    };
    let _ = fix.mutate(move |f| {
        f.emails.retain(|e| !(e.account_id == acct && e.id == mid));
        for mb in &mailboxes {
            f.retire_uid(mb, &mid);
        }
        MutationDiff {
            email_destroyed: vec![mid.clone()],
            email_destroyed_accounts: vec![owner.clone()],
            ..Default::default()
        }
    });
    WriteOutcome::Applied(None)
}

/// Clear ONE extended property on a message:
/// `DELETE .../messages/{id}/singleValueExtendedProperties/{propertyId}`.
///
/// This is the sub-request bifrost's reaction CLEAR sends
/// (`graph pim.rs::delete_extended_property`, batched with
/// tolerate-404 on). The distinction that matters is 404 vs 501: the
/// consumer treats a 404 as "the property was already absent, nothing
/// to clear" and still resolves the item Ok, but a 501 (what the
/// `$batch` default arm returned before this existed) is an unmodelled
/// method, which lands the item in the failed lane and strands the
/// cached reaction. So every not-applicable case here is deliberately
/// a 404, never an error status.
///
/// Three of those cases exist and all three are real Graph behaviour:
/// the message is not in the account; the property id names nothing
/// the fixture models; or the item does not carry the property (real
/// Graph has no navigation entry to delete, so it 404s). Property ids
/// resolve through `xprops::Property::parse_id`, the same rule the
/// `$filter` read path uses, so a consumer's casing or spacing variant
/// resolves identically on read and clear.
///
/// The reply-threading properties are also cleared here: bifrost's
/// `draft_update` clears In-Reply-To / References by DELETE after its
/// PATCH (an empty value would still be a header), and reads a 404 as
/// "already clear" once a GET shows the draft exists. So a PRESENT
/// threading property the mock may not clear (the message is not a
/// structured draft, see `xprops::check_clear`) is a 400, never a 404:
/// a 404 there would let the consumer report a clear while the header
/// survives.
fn delete_extended_property_core(
    fix: &mut Fixture,
    account_id: &str,
    message_id: &str,
    property_id: &str,
) -> WriteOutcome {
    let Some(idx) = fix.graph_email_index(account_id, message_id) else {
        return WriteOutcome::NotFound;
    };
    let Some(property) = xprops::Property::parse_id(property_id) else {
        return WriteOutcome::NotFound;
    };
    match xprops::check_clear(&fix.emails[idx], property) {
        Ok(true) => {}
        Ok(false) => return WriteOutcome::NotFound,
        Err(r) => return WriteOutcome::Refused(r),
    }
    let _ = fix.mutate(|f| {
        // A reaction clear touches only Graph metadata: the update
        // marker makes the next delta cycle re-hydrate the message
        // (mirrors the `email_reaction` change-script op). A threading
        // clear changes the header block, so the email is replaced
        // under its Graph item.
        let mut diff = MutationDiff::default();
        xprops::clear(f, idx, property, &mut diff);
        diff
    });
    WriteOutcome::Applied(None)
}

/// Move a message to `dest` (single-folder membership replace),
/// honouring the optional `If-Match` precondition bifrost's `Move`
/// mutation always supplies. Returns the projected moved message.
fn move_message_core(
    fix: &mut Fixture,
    account_id: &str,
    message_id: &str,
    dest: &str,
    if_match: Option<&str>,
) -> WriteOutcome {
    if let Some(outcome) = check_if_match(fix, account_id, message_id, if_match) {
        return outcome;
    }
    let acct = account_id.to_string();
    let gid = message_id.to_string();
    let dest = dest.to_string();
    let mut projected = None;
    let _ = fix.mutate(|f| {
        let Some(idx) = f.graph_email_index(&acct, &gid) else {
            return MutationDiff::default();
        };
        let mid = f.emails[idx].id.clone();
        let old = f.emails[idx].mailbox_ids.clone();
        let new = vec![dest.clone()];
        f.emails[idx].mailbox_ids = new.clone();
        f.sync_mailbox_uids(&mid, &old, &new);
        let etag = email_etag(f, &acct, &gid);
        projected = Some(message_value(
            &f.emails[idx],
            &dest,
            Expand::default(),
            &etag,
        ));
        MutationDiff {
            email_updated: vec![mid.clone()],
            ..Default::default()
        }
    });
    WriteOutcome::Applied(projected)
}

/// Apply the Graph message-PATCH fields bifrost sends to a fixture
/// `Email`'s keyword set. See `patch_message_impl` for the mapping.
fn apply_graph_message_patch(email: &mut Email, body: &Value) {
    if let Some(read) = body.get("isRead").and_then(Value::as_bool) {
        set_keyword(&mut email.keywords, "$seen", read);
    }
    if let Some(status) = body
        .get("flag")
        .and_then(|f| f.get("flagStatus"))
        .and_then(Value::as_str)
    {
        set_keyword(
            &mut email.keywords,
            "$flagged",
            status.eq_ignore_ascii_case("flagged"),
        );
    }
    if let Some(cats) = body.get("categories").and_then(Value::as_array) {
        // categories replace the user (non-system) keyword set; the
        // `$`-prefixed system flags ($seen / $flagged / ...) survive.
        email.keywords.retain(|k| k.starts_with('$'));
        for c in cats {
            if let Some(s) = c.as_str()
                && !email.keywords.iter().any(|k| k == s)
            {
                email.keywords.push(s.to_string());
            }
        }
    }
}

/// Validate and apply the draft fields to a proposed copy. All gates
/// run before the keyword patch, using the stored draft status.
fn apply_draft_content_patch(email: &mut Email, patch: &Value) -> Result<bool, xprops::Refusal> {
    if patch.get("attachments").is_some() {
        return Err(xprops::Refusal::invalid(
            "attachments cannot be written through a message PATCH".to_string(),
        ));
    }
    let invalid = |field| xprops::Refusal::invalid(format!("invalid draft {field}"));
    if let Some(value) = patch.get("isReadReceiptRequested") {
        xprops::check_structured_draft(email, "isReadReceiptRequested")?;
        email.graph_read_receipt_requested = value
            .as_bool()
            .ok_or_else(|| invalid("isReadReceiptRequested"))?;
    }
    let mut edited = false;
    if let Some(subject) = patch.get("subject") {
        xprops::check_structured_draft(email, "subject")?;
        xprops::check_header_slot(email, "Subject")?;
        email.subject = Some(
            subject
                .as_str()
                .filter(|s| valid_header_text(s))
                .ok_or_else(|| invalid("subject"))?
                .to_string(),
        );
        edited = true;
    }
    if let Some(body) = patch.get("body") {
        xprops::check_structured_draft(email, "body")?;
        xprops::check_header_slot(email, "Content-Type")?;
        xprops::check_header_slot(email, "Content-Transfer-Encoding")?;
        if body.get("content").and_then(Value::as_str).is_none()
            || !body
                .get("contentType")
                .and_then(Value::as_str)
                .is_some_and(|kind| {
                    kind.eq_ignore_ascii_case("text") || kind.eq_ignore_ascii_case("html")
                })
        {
            return Err(invalid("body"));
        }
        let body = graph_item_body(Some(body));
        if email.body != body {
            email.body = body;
            email.preview = None;
        }
        edited = true;
    }
    for (field, header) in [
        ("from", "From"),
        ("toRecipients", "To"),
        ("ccRecipients", "Cc"),
        ("bccRecipients", "Bcc"),
        ("replyTo", "Reply-To"),
    ] {
        let Some(value) = patch.get(field) else {
            continue;
        };
        xprops::check_structured_draft(email, field)?;
        xprops::check_header_slot(email, header)?;
        let parse = |value: &Value| {
            let address = parse_graph_recipient(Some(value)).ok_or_else(|| invalid(field))?;
            let name = &value["emailAddress"]["name"];
            if address.email.is_empty()
                || !valid_header_text(&address.email)
                || (!name.is_null() && !name.as_str().is_some_and(valid_header_text))
            {
                return Err(invalid(field));
            }
            Ok(address)
        };
        if field == "from" {
            email.from = if value.is_null() {
                Vec::new()
            } else {
                vec![parse(value)?]
            };
        } else {
            let addresses = value
                .as_array()
                .ok_or_else(|| invalid(field))?
                .iter()
                .map(parse)
                .collect::<Result<Vec<_>, _>>()?;
            match field {
                "toRecipients" => email.to = addresses,
                "ccRecipients" => email.cc = addresses,
                "bccRecipients" => email.bcc = addresses,
                _ => email.reply_to = addresses,
            }
        }
        edited = true;
    }
    Ok(edited)
}

fn valid_header_text(value: &str) -> bool {
    !value.chars().any(|c| c.is_control() && c != '\t')
}

fn is_deferred_send_property(id: &str) -> bool {
    let mut parts = id.split_ascii_whitespace();
    parts
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case("SystemTime"))
        && parts
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case("0x3FEF"))
        && parts.next().is_none()
}

/// Extract a `PidTagDeferredSendTime` hold-until value from a Graph
/// message PATCH body, if present. bifrost's scheduled send stamps a
/// `singleValueExtendedProperties` entry whose `id` is the MAPI proptag
/// `SystemTime 0x3FEF`; the value is the ISO-8601 UTC release time. The
/// proptag id is matched case-insensitively by type and tag.
fn deferred_send_time(body: &Value) -> Option<String> {
    let props = body
        .get("singleValueExtendedProperties")
        .and_then(Value::as_array)?;
    for prop in props {
        let id = prop.get("id").and_then(Value::as_str).unwrap_or("");
        if is_deferred_send_property(id) {
            return prop
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }
    None
}

/// Add or remove a single keyword, idempotently.
fn set_keyword(keywords: &mut Vec<String>, kw: &str, present: bool) {
    let has = keywords.iter().any(|k| k == kw);
    if present && !has {
        keywords.push(kw.to_string());
    } else if !present && has {
        keywords.retain(|k| k != kw);
    }
}

/// `DELETE /v1.0/me/messages/{id}` - permanent delete. Mirrors the
/// JMAP `Email/set` destroy path: retires the message's UID slot in
/// every mailbox it belonged to (so IMAP UIDs stay stable) and
/// records an `email_destroyed` transition with the owning account,
/// so the next `messages/delta` emits the tombstone and a
/// multi-account fixture's per-account delta filters correctly. 204
/// on success, 404 `ErrorItemNotFound` on unknown id.
async fn delete_message_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    if_match: Option<String>,
) -> Response {
    let message_owned = message_id.to_string();
    if let Some(o) = super::maybe_override(&state, "delete_message", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_owned)
    }) {
        return o;
    }
    let outcome = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        delete_message_core(&mut fix, account_id, message_id, if_match.as_deref())
    };
    write_outcome_response(outcome, message_id, StatusCode::NO_CONTENT)
}

/// `POST /v1.0/me/messages/{id}/move` - moves the message to the
/// folder named by the body's `destinationId`. The fixture models a
/// single-folder membership, so the move replaces `mailbox_ids` with
/// `[destinationId]`; `sync_mailbox_uids` assigns a UID in the
/// destination and retires the old slots (RFC 3501 UID stability).
/// Records an `email_updated` transition. Returns 201 with the moved
/// message (Graph mints a new id on move; v0 keeps the id stable,
/// which the fixture's deterministic-id contract relies on). 404 on
/// unknown message, 400 on a missing/blank `destinationId`.
async fn move_message_impl(
    state: AppState,
    account_id: &str,
    message_id: &str,
    if_match: Option<String>,
    body: Value,
) -> Response {
    let message_owned = message_id.to_string();
    if let Some(o) = super::maybe_override(&state, "move_message", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_owned)
    }) {
        return o;
    }
    let Some(dest) = body
        .get("destinationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "move requires a non-empty destinationId",
        );
    };
    let outcome = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        move_message_core(&mut fix, account_id, message_id, dest, if_match.as_deref())
    };
    write_outcome_response(outcome, message_id, StatusCode::CREATED)
}

// ── Draft create + send ─────────────────────────────────────────────
//
// bifrost's send path (pim.rs::send_message) creates a draft via
// POST .../messages (reading its id), optionally PATCHes a deferred
// send time, then POSTs .../messages/{id}/send. v0 stores the draft
// as a `$draft`-keyworded Email in the account's Drafts folder (or
// the first mailbox if none has the Drafts role), so the id is real,
// GET/PATCH find it, and a harness can inspect the composed message.
// Send returns 202 and moves the draft into the Sent-role mailbox
// (sentitems) so a follow-up messages/delta reflects the sent copy;
// see `send_message_impl`.

async fn create_draft_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    create_draft_impl(state, &account_id, &headers, &body).await
}

async fn create_draft_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    create_draft_impl(state, &account_id, &headers, &body).await
}

async fn send_message_me(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
) -> Response {
    let account_id = state.fixture().primary_account().id.clone();
    send_message_impl(state, &account_id, &message_id).await
}

async fn send_message_user(
    State(state): State<AppState>,
    Path((user, message_id)): Path<(String, String)>,
) -> Response {
    let account_id = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(id) => id,
        Err(r) => return r,
    };
    send_message_impl(state, &account_id, &message_id).await
}

async fn create_draft_impl(
    state: AppState,
    account_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    if let Some(o) = super::maybe_override(&state, "create_draft", |_| Ok(())) {
        return o;
    }
    // The Drafts-role mailbox, else the first mailbox of the account.
    let folder_id = {
        let fixture = state.fixture();
        let folder = fixture
            .mailboxes_for(account_id)
            .find(|m| m.role == Some(Role::Drafts))
            .or_else(|| fixture.mailboxes_for(account_id).next());
        match folder {
            Some(m) => m.id.clone(),
            None => {
                return error(
                    StatusCode::NOT_FOUND,
                    "ErrorItemNotFound",
                    "account has no mailbox to hold the draft",
                );
            }
        }
    };

    // bifrost has two POST /messages bodies. The structured-compose path
    // (`Content-Type: application/json`) carries a JSON Message. The
    // raw-MIME import path (`send_raw_message`, the channel ratatoskr's
    // MDN read-receipt dispatch uses) carries `Content-Type: text/plain`
    // with the STANDARD base64 of the RFC822 octets, which Graph imports
    // as a draft the caller then sends. Branch on the content type.
    let is_raw_mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.trim().to_ascii_lowercase().starts_with("text/plain"));

    if is_raw_mime {
        let Ok(b64) = std::str::from_utf8(body) else {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "raw MIME draft body is not UTF-8",
            );
        };
        let Some(raw) = crate::b64::decode_raw_mail(b64) else {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "raw MIME draft body is not valid base64",
            );
        };
        let projected = {
            let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
            create_draft_mime_core(&mut fix, account_id, &folder_id, &raw)
        };
        return (StatusCode::CREATED, axum::Json(projected)).into_response();
    }

    let body: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "draft body is not valid JSON",
            );
        }
    };
    let Some(fields) = body.as_object() else {
        return error(
            StatusCode::BAD_REQUEST,
            "ErrorInvalidRequest",
            "draft body must be an object",
        );
    };
    // Reject unmodelled fields before projecting the draft. Structured
    // reply headers enter through extended properties.
    for field in fields.keys() {
        if !matches!(
            field.as_str(),
            "subject"
                | "body"
                | "from"
                | "toRecipients"
                | "ccRecipients"
                | "bccRecipients"
                | "replyTo"
                | "isReadReceiptRequested"
                | "attachments"
                | SVEP
        ) {
            return error(
                StatusCode::BAD_REQUEST,
                "ErrorInvalidRequest",
                &format!("unsupported draft field {field}"),
            );
        }
    }
    let (threading, properties) = match body_extended_properties(&body).and_then(xprops::plan) {
        Ok(planned) => planned,
        Err(r) => return error(StatusCode::BAD_REQUEST, r.code, &r.message),
    };
    let mut body = body;
    let attachments = match body
        .as_object_mut()
        .and_then(|fields| fields.remove("attachments"))
    {
        Some(value) => match draft_attachments(value) {
            Ok(attachments) => attachments,
            Err(r) => return error(StatusCode::BAD_REQUEST, r.code, &r.message),
        },
        None => Vec::new(),
    };
    let projected = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        create_draft_core(
            &mut fix,
            account_id,
            &folder_id,
            &body,
            threading,
            properties,
            attachments,
        )
    };
    match projected {
        Ok(value) => (StatusCode::CREATED, axum::Json(value)).into_response(),
        Err(r) => error(StatusCode::BAD_REQUEST, r.code, &r.message),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DraftFileAttachment {
    #[serde(rename = "@odata.type")]
    odata_type: String,
    name: String,
    content_type: String,
    content_bytes: String,
    #[serde(default)]
    is_inline: bool,
    content_id: Option<String>,
}

fn draft_attachments(value: Value) -> Result<Vec<Attachment>, xprops::Refusal> {
    let invalid = || xprops::Refusal::invalid("invalid draft file attachment".to_string());
    let files: Vec<DraftFileAttachment> = serde_json::from_value(value).map_err(|_| invalid())?;
    files
        .into_iter()
        .map(|file| {
            let media_type = file.content_type.split(';').next().unwrap_or("").trim();
            if file.odata_type != "#microsoft.graph.fileAttachment"
                || file.name.is_empty()
                || !valid_header_text(&file.name)
                || !valid_header_text(&file.content_type)
                || !media_type
                    .split_once('/')
                    .is_some_and(|(kind, subtype)| !kind.is_empty() && !subtype.is_empty())
                || file.content_id.as_deref().is_some_and(|cid| {
                    cid.is_empty()
                        || !valid_header_text(cid)
                        || cid.contains(['<', '>'])
                        || cid.chars().any(char::is_whitespace)
                })
            {
                return Err(invalid());
            }
            let data = crate::b64::decode(&file.content_bytes).ok_or_else(invalid)?;
            Ok(Attachment {
                blob_id: String::new(),
                name: file.name,
                content_type: file.content_type,
                size: i64::try_from(data.len()).map_err(|_| invalid())?,
                disposition: if file.is_inline {
                    Disposition::Inline
                } else {
                    Disposition::Attachment
                },
                cid: file.content_id,
                data,
            })
        })
        .collect()
}

#[derive(serde::Deserialize)]
struct ExtendedProperty {
    id: String,
    value: String,
}

/// The `singleValueExtendedProperties` pairs of a create or PATCH body,
/// in order (none when the body does not carry the key). Anything but an
/// array of string `id` / `value` pairs is refused before any change.
fn body_extended_properties(body: &Value) -> Result<Vec<(String, String)>, xprops::Refusal> {
    let Some(raw) = body.get(SVEP) else {
        return Ok(Vec::new());
    };
    let properties: Vec<ExtendedProperty> =
        serde_json::from_value(raw.clone()).map_err(|_| xprops::Refusal {
            code: "InvalidRequest",
            message: "singleValueExtendedProperties must be an array of string id and value pairs"
                .to_string(),
        })?;
    Ok(properties.into_iter().map(|p| (p.id, p.value)).collect())
}

/// Build a `$draft`-keyworded `Email` from raw RFC822 octets and file it
/// in `folder_id` (Drafts), projecting the Graph message shape. This is
/// the raw-MIME import half of bifrost's Graph `send_raw_message`: it
/// creates the draft; a follow-up `POST /messages/{id}/send`
/// (`send_message_impl`) moves it into the Sent-role mailbox and drops
/// the `$draft` keyword, so the sent copy (addressed per the MIME `To:`,
/// e.g. the MDN's original sender) surfaces on the next `messages/delta`.
/// Mirrors the JMAP `Email/import` projection (`build_email_from_import`).
fn create_draft_mime_core(
    fix: &mut Fixture,
    account_id: &str,
    folder_id: &str,
    raw: &[u8],
) -> Value {
    let acct = account_id.to_string();
    let fid = folder_id.to_string();
    let mut projected = Value::Null;
    let _ = fix.mutate(|f| {
        let id = f.mint_email_id();
        let received_at = f.delivery_anchor();
        let mut email = Email::from_raw_rfc822(
            id.clone(),
            acct.clone(),
            None,
            vec![fid.clone()],
            vec!["$draft".to_string()],
            received_at,
            raw,
        );
        // Exchange threads server-side: a reply joins its conversation.
        if let Some(thread) = f.reply_thread(&email) {
            email.thread_id = thread;
        }
        f.emails.push(email.clone());
        f.assign_uid(&fid, id.clone());
        let etag = email_etag(f, &acct, &id);
        projected = message_value(&email, &fid, Expand::default(), &etag);
        MutationDiff {
            email_created: vec![id],
            ..Default::default()
        }
    });
    projected
}

async fn send_message_impl(state: AppState, account_id: &str, message_id: &str) -> Response {
    let message_owned = message_id.to_string();
    if let Some(o) = super::maybe_override(&state, "send_message", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_owned)
    }) {
        return o;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    if send_core(&mut fix, account_id, message_id) {
        StatusCode::ACCEPTED.into_response()
    } else {
        error(
            StatusCode::NOT_FOUND,
            "ErrorItemNotFound",
            &format!("message {message_id:?} not found"),
        )
    }
}

/// Real Graph delivers the draft and files the sent copy in sentitems;
/// v0 models that as a move into the Sent-role mailbox that also drops
/// `$draft`, so a follow-up `messages/delta` reflects the sent message.
/// Both halves land in ONE transition under the caller's write guard,
/// with the Sent mailbox resolved under that same guard: a write made
/// after `record_transition` would be missing from the change log's
/// derived entries (the Gmail `DRAFT` label delta, the mailbox counts).
/// When the account has no Sent-role mailbox the draft stays put and the
/// send still succeeds. `false` when the message does not exist.
fn send_core(fix: &mut Fixture, account_id: &str, message_id: &str) -> bool {
    let Some(idx) = fix.graph_email_index(account_id, message_id) else {
        return false;
    };
    let Some(sent) = fix
        .mailboxes_for(account_id)
        .find(|m| m.role == Some(Role::Sent))
        .map(|m| m.id.clone())
    else {
        return true;
    };
    let mid = fix.emails[idx].id.clone();
    let _ = fix.mutate(|f| {
        let old = f.emails[idx].mailbox_ids.clone();
        let new = vec![sent];
        f.emails[idx].mailbox_ids = new.clone();
        f.emails[idx].keywords.retain(|k| k != "$draft");
        f.sync_mailbox_uids(&mid, &old, &new);
        MutationDiff {
            email_updated: vec![mid.clone()],
            ..Default::default()
        }
    });
    true
}

/// The structured (JSON) draft create.
///
/// Reply threading arrives as the extended properties `String 0x1042`
/// (In-Reply-To) and `String 0x1039` (References) - Graph refuses the
/// standard headers in `internetMessageHeaders`, and `createReply` needs
/// a parent Graph id the consumer does not have - and lands in the
/// canonical `in_reply_to` / `references`, so the draft's header block,
/// and the Sent copy its send files, carry the fields (see
/// `super::extended_properties`). Every other pair is kept verbatim in
/// `graph_extended_properties` for the recovery `$filter`.
///
/// The reply headers and subject choose the conversation at create.
fn create_draft_core(
    fix: &mut Fixture,
    account_id: &str,
    folder_id: &str,
    body: &Value,
    threading: xprops::ThreadingWrites,
    properties: Vec<(String, String)>,
    attachments: Vec<Attachment>,
) -> Result<Value, xprops::Refusal> {
    let (in_reply_to, references) = threading.into_vectors();
    let acct = account_id.to_string();
    let fid = folder_id.to_string();
    let received_at = fix.delivery_anchor();
    let mut email = Email {
        id: String::new(),
        account_id: acct.clone(),
        thread_id: String::new(),
        mailbox_ids: vec![fid.clone()],
        keywords: vec!["$draft".to_string()],
        received_at,
        sent_at: received_at,
        from: Vec::new(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: None,
        preview: None,
        message_id: vec![],
        in_reply_to,
        references,
        has_attachment: !attachments.is_empty(),
        body: Body::text(String::new()),
        attachments,
        raw_bytes: None,
        raw_mime: None,
        import_blob_id: None,
        extra_headers: Vec::new(),
        reaction_type: None,
        gmail_category: None,
        graph_importance: Default::default(),
        graph_read_receipt_requested: false,
        graph_extended_properties: properties,
        graph_id: None,
        reaction_count: None,
    };
    // Validate content with the same rules as draft PATCH before minting
    // an id, allocating a UID or recording a transition.
    apply_draft_content_patch(&mut email, body)?;

    let mut projected = Value::Null;
    let _ = fix.mutate(|f| {
        let id = f.mint_email_id();
        email.id = id.clone();
        email.thread_id = id.clone();
        for (index, part) in email.attachments.iter_mut().enumerate() {
            // Stay outside the generated message/body blob namespace and
            // avoid a fixture-authored attachment with the same id.
            let mut blob_id = format!("graph-attachment-{id}-{index}");
            while f
                .emails
                .iter()
                .flat_map(|e| &e.attachments)
                .any(|a| a.blob_id == blob_id)
            {
                blob_id.push('-');
            }
            part.blob_id = blob_id;
        }
        if let Some(thread) = f.reply_thread(&email) {
            email.thread_id = thread;
        }
        f.emails.push(email.clone());
        f.assign_uid(&fid, id.clone());
        let etag = email_etag(f, &acct, &id);
        projected = message_value(&email, &fid, Expand::default(), &etag);
        MutationDiff {
            email_created: vec![id],
            ..Default::default()
        }
    });
    Ok(projected)
}

/// Graph single recipient (`{ emailAddress: { address, name? } }`)
/// -> fixture `Address`.
fn parse_graph_recipient(v: Option<&Value>) -> Option<Address> {
    let ea = v?.get("emailAddress")?;
    let email = ea.get("address").and_then(Value::as_str)?.to_string();
    let name = ea.get("name").and_then(Value::as_str).map(str::to_string);
    Some(Address { email, name })
}

/// Find a message by id within the account and project it via
/// `message_value`. Shared by the single-message GET route and the
/// `$batch` hydration path. `parentFolderId` is the message's first
/// mailbox membership. Returns `None` when the id is not in the
/// account.
fn message_get_value(
    fixture: &Fixture,
    account_id: &str,
    message_id: &str,
    expand: Expand,
) -> Option<Value> {
    let e = fixture.graph_email(account_id, message_id)?;
    let parent = e.mailbox_ids.first().map(String::as_str).unwrap_or("");
    Some(message_value_for(fixture, e, parent, expand))
}

/// `GET .../messages/{id}/singleValueExtendedProperties?$filter=...`
/// as an OData collection read rather than an `$expand` on the message.
///
/// This is the shape bifrost's reaction refresh actually drives: it
/// batches one nested-collection GET per message id, so the message
/// projection never enters the picture and only the property entries
/// come back. Returns `None` when the id is not in the account (the
/// caller turns that into a per-item 404).
///
/// A message with no staged reaction is a clean 200 with an empty
/// `value` array, NOT an error. The consumer reads an absent property
/// as "no reaction", which is a real answer it acts on; degrading it to
/// a non-2xx would push the item into the failed lane and strand the
/// cached state instead.
fn message_extended_properties_value(
    fixture: &Fixture,
    account_id: &str,
    message_id: &str,
    selection: xprops::Selection,
) -> Option<Value> {
    let e = fixture.graph_email(account_id, message_id)?;
    let props = xprops::project(e, selection);
    Some(json!({
        "@odata.context": format!(
            "https://graph.microsoft.com/v1.0/$metadata#users('{account_id}')\
             /messages('{message_id}')/singleValueExtendedProperties"
        ),
        "value": props,
    }))
}

/// The selection of a nested-collection read: no `$filter` is every
/// modelled property (the same rule as an unfiltered `$expand`), and a
/// `$filter` goes through the one extended-property filter grammar.
fn collection_selection(filter: Option<&str>) -> Result<xprops::Selection, String> {
    match filter {
        None => Ok(xprops::Selection::ALL),
        Some(f) => xprops::parse_filter(f),
    }
}

/// `POST /v1.0/$batch` (Microsoft Graph JSON batching). bifrost
/// hydrates message metadata by batching per-id `GET /me/messages/{id}`
/// sub-requests through here (`client.rs::post_batch`,
/// `account/get.rs`); without it the hydration pass 404'd at the
/// catchall. Every sub-request runs under one write guard through the
/// same message cores the direct routes use: GET hydration, PATCH,
/// DELETE, POST `.../move` and the extended-property GET / DELETE. A
/// sub-request it does not model gets a per-item error (404 for an
/// unknown path, 501 for an unmodelled method on a modelled message
/// path), so a batch degrades per item, never batch-wide.
async fn batch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let requests = body
        .get("requests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // One write guard for the whole batch: sub-requests are a mix of
    // reads (hydration GETs) and writes (bifrost routes its message
    // mutations through `$batch`), all processed synchronously against
    // the same `&mut Fixture` - no await between them, so the guard is
    // never held across a suspension point.
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let responses: Vec<Value> = requests
        .iter()
        .map(|r| batch_sub_response(&mut fix, r))
        .collect();
    drop(fix);
    ok_json(json!({ "responses": responses }))
}

fn batch_sub_response(fix: &mut Fixture, req: &Value) -> Value {
    let id = req
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let url = req.get("url").and_then(Value::as_str).unwrap_or("");
    let (status, body) =
        dispatch_batch_request(fix, &method, url, req.get("body"), req.get("headers"));
    json!({
        "id": id,
        "status": status,
        "headers": { "Content-Type": "application/json" },
        "body": body,
    })
}

/// Route one `$batch` sub-request. v0 services message GET (the
/// hydration path) and the message writes bifrost batches - PATCH,
/// DELETE, and POST `.../move`. Sub-request URLs are relative
/// (`/me/...` or `/users/{u}/...`) and may or may not carry the
/// `/v1.0` prefix.
///
/// The path is split on its RAW `/` separators and each segment is
/// percent-decoded afterwards. Both halves of that order matter.
/// bifrost builds every sub-request URL through
/// `bifrost_net::url::encode_component`, which escapes `@`, `/`, `+`,
/// `=`, `:` and friends - so a shared-mailbox hydration GET arrives as
/// `/users/shared%40contoso.com/messages/AAMk%2Bx%2Fy%3D`. Without
/// decoding, the `/users/{owner}` segment misses `Fixture::account`
/// and the sub-request 404s even though the account is declared.
/// Decoding *before* the split would be worse than not decoding at
/// all: a `%2F` inside a message id would become a segment boundary
/// and the id would be mis-read as an `{id}/{suffix}` pair.
///
/// Only the path is decoded. The query string keeps its own decoding
/// rules (`odata::OdataQuery::parse`), which differ - `+` means a
/// space there and a literal `+` in a path segment does not.
fn dispatch_batch_request(
    fix: &mut Fixture,
    method: &str,
    url: &str,
    body: Option<&Value>,
    headers: Option<&Value>,
) -> (u16, Value) {
    let if_match = if_match_json(headers);
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    let path = path.strip_prefix("/v1.0").unwrap_or(path);
    let segments: Vec<String> = path
        .trim_start_matches('/')
        .split('/')
        .map(odata::decode_path_segment)
        .collect();
    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();

    let not_implemented = || {
        (
            404,
            batch_error(
                "ResourceNotImplemented",
                &format!("v0 $batch does not implement {method} {url}"),
            ),
        )
    };

    // Resolve the account plus the `{id}` and any trailing path
    // segments (`move`, `singleValueExtendedProperties`, ...).
    let (account_id, message_id, rest): (String, &str, &[&str]) = match segs.as_slice() {
        ["me", "messages", id, rest @ ..] => (fix.primary_account().id.clone(), *id, rest),
        ["users", user, "messages", id, rest @ ..] => match super::graph_user(fix, user) {
            Some(a) => (a.id.clone(), *id, rest),
            None => {
                return (
                    404,
                    batch_error("ResourceNotFound", &format!("user {user:?} not found")),
                );
            }
        },
        _ => return not_implemented(),
    };
    if message_id.is_empty() {
        return not_implemented();
    }
    let suffix = if rest.is_empty() {
        None
    } else {
        Some(rest.join("/"))
    };
    let suffix = suffix.as_deref();

    let not_found = || {
        (
            404,
            batch_error(
                "ErrorItemNotFound",
                &format!("message {message_id:?} not found"),
            ),
        )
    };

    // `singleValueExtendedProperties/{propertyId}` - the property-scoped
    // clear (bifrost's reaction remove). Pulled out of the match below
    // because the property id is a trailing path segment, not a fixed
    // suffix, and because bifrost tolerates a 404 here but NOT the 501
    // the default arm would otherwise return.
    if method == "DELETE"
        && let Some(property_id) = suffix
            .and_then(|s| s.strip_prefix(SVEP))
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|p| !p.is_empty())
    {
        let outcome = delete_extended_property_core(fix, &account_id, message_id, property_id);
        return batch_write_outcome(outcome, message_id, 204);
    }

    match (method, suffix) {
        ("GET", None) => {
            let expand = match Expand::parse(odata::OdataQuery::parse(query).expand.as_deref()) {
                Ok(x) => x,
                Err(e) => return (400, batch_error("BadRequest", &e)),
            };
            match message_get_value(fix, &account_id, message_id, expand) {
                Some(v) => (200, v),
                None => not_found(),
            }
        }
        // The reaction refresh's per-message read. bifrost sends it as
        // a nested-collection GET (not an `$expand` on the message), so
        // without this arm every item fell through to the 501 default
        // and the whole read landed in the consumer's failed lane.
        ("GET", Some(SVEP)) => {
            let filter = odata::OdataQuery::parse(query).filter;
            let selection = match collection_selection(filter.as_deref()) {
                Ok(s) => s,
                Err(e) => return (400, batch_error("BadRequest", &e)),
            };
            match message_extended_properties_value(fix, &account_id, message_id, selection) {
                Some(v) => (200, v),
                None => not_found(),
            }
        }
        ("PATCH", None) => {
            let body = body.cloned().unwrap_or(Value::Null);
            let outcome = patch_message_core(
                fix,
                &account_id,
                message_id,
                &body,
                if_match.as_deref(),
                false,
            );
            batch_write_outcome(outcome, message_id, 200)
        }
        ("DELETE", None) => {
            let outcome = delete_message_core(fix, &account_id, message_id, if_match.as_deref());
            batch_write_outcome(outcome, message_id, 204)
        }
        ("POST", Some("move")) => {
            let dest = body
                .and_then(|b| b.get("destinationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let Some(dest) = dest else {
                return (
                    400,
                    batch_error(
                        "ErrorInvalidRequest",
                        "move requires a non-empty destinationId",
                    ),
                );
            };
            let outcome =
                move_message_core(fix, &account_id, message_id, dest, if_match.as_deref());
            batch_write_outcome(outcome, message_id, 201)
        }
        _ => (
            501,
            batch_error(
                "ResourceNotImplemented",
                &format!("v0 $batch does not implement {method} {url}"),
            ),
        ),
    }
}

fn batch_error(code: &str, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

/// Map a [`WriteOutcome`] into a `$batch` sub-response `(status, body)`
/// pair. Mirrors [`write_outcome_response`] for the batched write path
/// bifrost actually drives (it routes message mutations through
/// `$batch`). A 412 degrades this one sub-request, not the whole batch.
fn batch_write_outcome(
    outcome: WriteOutcome,
    message_id: &str,
    success_status: u16,
) -> (u16, Value) {
    match outcome {
        WriteOutcome::Applied(Some(v)) => (success_status, v),
        WriteOutcome::Applied(None) => (204, Value::Null),
        WriteOutcome::NotFound => (
            404,
            batch_error(
                "ErrorItemNotFound",
                &format!("message {message_id:?} not found"),
            ),
        ),
        WriteOutcome::PreconditionFailed => (
            412,
            batch_error(
                "ErrorPreconditionFailed",
                &format!("If-Match precondition failed for message {message_id:?}"),
            ),
        ),
        WriteOutcome::Refused(r) => (400, batch_error(r.code, &r.message)),
    }
}

/// Deterministic Graph weak ETag for a message. bifrost's mutation
/// pipeline reads this through `graph_etag` (which prefers `changeKey`,
/// then `@odata.etag`) and gates its Graph SetFlags / Move / Delete
/// `$batch` sub-requests on it via an `If-Match` precondition;
/// `refresh_missing_etags` / hydration / inventory all hydrate the
/// etag cache from the same projection field. Without an etag on the
/// projection bifrost refuses to build any mutation request, so no
/// Graph mutation reaches the mock. The mock emits only `@odata.etag`
/// (not `changeKey`), so `graph_etag` falls through to it and the
/// `If-Match` bifrost later sends is byte-equal to what
/// [`check_if_match`] recomputes here.
///
/// The etag is derived from the message id alone, i.e. it is stable
/// for the message's lifetime rather than bumping per mutation. That
/// is deliberate: bifrost caches etags at sync time and does NOT
/// refresh `etag_index` from a mutation's response, so two etag-gated
/// ops on the same message within one sync window (e.g. SetFlags then
/// Move for a "mark read + archive" action) both reuse the
/// sync-time etag. A modseq-style etag that advanced on the first
/// mutation would make the second `If-Match` stale and 412 - silently
/// dropping the move. A stable etag still honours `If-Match` (a wrong
/// or missing-message etag fails [`check_if_match`]) while never
/// spuriously rejecting bifrost's cached value. `account_id` is part
/// of the signature for symmetry with the read / check sites even
/// though the id alone keys it. (Note: `Fixture::email_modseq` already
/// backs the IMAP MODSEQ / CONDSTORE surface for the changes-driven
/// case.)
fn email_etag(_fixture: &Fixture, _account_id: &str, email_id: &str) -> String {
    format!("W/\"etag-{email_id}\"")
}

/// Project a message with its `@odata.etag` resolved from the fixture.
/// The read paths bifrost hydrates etags from (single GET, list,
/// `messages/delta`, and the `$batch` GET sub-requests) all route
/// through here so the etag is consistent everywhere.
fn message_value_for(
    fixture: &Fixture,
    e: &Email,
    parent_folder_id: &str,
    expand: Expand,
) -> Value {
    let etag = email_etag(fixture, &e.account_id, e.graph_id());
    message_value(e, parent_folder_id, expand, &etag)
}

fn message_value(e: &Email, parent_folder_id: &str, expand: Expand, etag: &str) -> Value {
    let mut obj = Map::new();
    // The Graph item id, which a draft content edit keeps while the
    // email under it is replaced (see `Email::graph_id`).
    obj.insert("id".to_string(), Value::String(e.graph_id().to_string()));
    // `@odata.etag` is the `If-Match` precondition value bifrost's
    // Graph mutations require; see [`email_etag`].
    obj.insert("@odata.etag".to_string(), Value::String(etag.to_string()));
    obj.insert(
        "conversationId".to_string(),
        Value::String(e.thread_id.clone()),
    );
    obj.insert(
        "subject".to_string(),
        match &e.subject {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    obj.insert(
        "bodyPreview".to_string(),
        match &e.preview {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    obj.insert("body".to_string(), body_value(&e.body));
    obj.insert(
        "from".to_string(),
        match e.from.first() {
            Some(a) => recipient_value(a),
            None => Value::Null,
        },
    );
    obj.insert("toRecipients".to_string(), recipient_array(&e.to));
    obj.insert("ccRecipients".to_string(), recipient_array(&e.cc));
    obj.insert("bccRecipients".to_string(), recipient_array(&e.bcc));
    obj.insert("replyTo".to_string(), recipient_array(&e.reply_to));
    obj.insert(
        "receivedDateTime".to_string(),
        Value::String(format!("{:.0}", e.received_at)),
    );
    obj.insert(
        "sentDateTime".to_string(),
        Value::String(format!("{:.0}", e.sent_at)),
    );
    obj.insert(
        "isRead".to_string(),
        Value::Bool(e.keywords.iter().any(|k| k == "$seen")),
    );
    obj.insert(
        "isDraft".to_string(),
        Value::Bool(e.keywords.iter().any(|k| k == "$draft")),
    );
    obj.insert("hasAttachments".to_string(), Value::Bool(e.has_attachment));
    obj.insert("importance".to_string(), json!(e.graph_importance.as_str()));
    obj.insert(
        "parentFolderId".to_string(),
        Value::String(parent_folder_id.to_string()),
    );
    obj.insert("categories".to_string(), categories_value(&e.keywords));
    obj.insert("flag".to_string(), flag_value(&e.keywords));
    obj.insert(
        "inferenceClassification".to_string(),
        Value::String("focused".into()),
    );
    obj.insert(
        "isReadReceiptRequested".to_string(),
        Value::Bool(e.graph_read_receipt_requested),
    );
    obj.insert(
        "internetMessageHeaders".to_string(),
        internet_message_headers(e),
    );
    obj.insert(
        "internetMessageId".to_string(),
        match e.message_id.first() {
            Some(id) => Value::String(id.clone()),
            None => Value::Null,
        },
    );
    let attachments_array: Vec<Value> = if expand.attachments {
        e.attachments
            .iter()
            .map(|a| graph_attachment_value(e.graph_id(), a, true))
            .collect()
    } else {
        Vec::new()
    };
    obj.insert("attachments".to_string(), Value::Array(attachments_array));
    // The key is always present (an unexpanded read gets an empty
    // array rather than a missing key), so a consumer that reads the
    // field unconditionally never has to special-case its absence.
    obj.insert(
        SVEP.to_string(),
        Value::Array(xprops::project(e, expand.properties)),
    );
    Value::Object(obj)
}

/// Graph's single `body` itemBody: the HTML representation whenever one
/// is stored (empty included), else the plain text, each with its
/// `contentType`. Real Graph serves HTML by default; bifrost's reader
/// (`body_parts_from_graph_body`) routes the content by `contentType`.
fn body_value(body: &Body) -> Value {
    match &body.html {
        Some(html) => json!({
            "contentType": "html",
            "content": html,
        }),
        None => json!({
            "contentType": "text",
            "content": body.plain(),
        }),
    }
}

/// The stored body for a Graph itemBody (`{ contentType, content }`):
/// `html` (case-insensitive, what bifrost sends as `HTML`) stores the
/// HTML representation, anything else the plain text. An absent body
/// stores an empty plain text.
fn graph_item_body(item: Option<&Value>) -> Body {
    let content = item
        .and_then(|b| b.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_html = item
        .and_then(|b| b.get("contentType"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("html"));
    if is_html {
        Body {
            text: None,
            html: Some(content),
        }
    } else {
        Body::text(content)
    }
}

fn recipient_value(a: &Address) -> Value {
    json!({
        "emailAddress": {
            "address": a.email,
            "name": a.name.clone().map(Value::String).unwrap_or(Value::Null),
        }
    })
}

fn recipient_array(xs: &[Address]) -> Value {
    Value::Array(xs.iter().map(recipient_value).collect())
}

fn categories_value(keywords: &[String]) -> Value {
    Value::Array(
        keywords
            .iter()
            .filter(|k| !k.starts_with('$'))
            .map(|k| Value::String(k.clone()))
            .collect(),
    )
}

fn flag_value(keywords: &[String]) -> Value {
    let status = if keywords.iter().any(|k| k == "$flagged") {
        "flagged"
    } else {
        "notFlagged"
    };
    json!({"flagStatus": status})
}

/// Every field of the message's assembled header block, in order: the
/// block IMAP `BODY[HEADER]`, `$value` and JMAP `header:*` read, so the
/// array can never disagree with the wire. For an ordinary fixture email
/// the block is rendered from the canonical fields; for a raw-bytes email
/// it is the raw block verbatim, which is how a fixture stages headers
/// the canonical shape has no slot for (`Authentication-Results`,
/// `List-Unsubscribe`, ...). The convenience properties (`from`,
/// `subject`, `internetMessageId`, ...) stay canonical, as JMAP's do.
fn internet_message_headers(e: &Email) -> Value {
    let block = crate::imap::assembled_rfc822_headers(e);
    Value::Array(
        crate::jmap_headers::unfolded_fields(&block)
            .into_iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect(),
    )
}

// ── Helpers ─────────────────────────────────────────────────────────

fn host_or_default(headers: &HeaderMap) -> String {
    headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1")
        .to_string()
}

fn next_offset(offset: u32, top: u32, total: u64) -> Option<u32> {
    let next = u64::from(offset) + u64::from(top);
    if next < total {
        u32::try_from(next).ok()
    } else {
        None
    }
}

/// Which navigation properties an OData `$expand` clause asked for.
///
/// The clause bifrost sends on initial / delta sync names two:
///
/// ```text
/// $expand=attachments($select=id,name,contentType,size,isInline,contentId,contentBytes),
///         singleValueExtendedProperties($filter=id eq '...' or id eq '...')
/// ```
///
/// Both inner options carry commas, and a quoted property id may carry
/// a parenthesis, so the top-level clause is split on commas outside
/// both parentheses and quoted literals ([`split_expand_clauses`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Expand {
    attachments: bool,
    /// The extended properties a `singleValueExtendedProperties` clause
    /// selected (none when no clause names it).
    properties: xprops::Selection,
}

impl Expand {
    /// Parse a `$expand` value. A navigation clause is recognized by its
    /// exact name; a malformed clause, or a `singleValueExtendedProperties`
    /// option the mock does not model, is an error the caller answers
    /// 400 rather than an empty or a full selection. A navigation
    /// property the mock does not serve is ignored, as before.
    fn parse(expand: Option<&str>) -> Result<Self, String> {
        let mut out = Self::default();
        let Some(expand) = expand else {
            return Ok(out);
        };
        for clause in split_expand_clauses(expand)? {
            let (name, options) = split_clause(clause.trim())?;
            if name == "attachments" {
                out.attachments = true;
            } else if name == SVEP {
                let selected = xprops::parse_expand_options(options)?;
                out.properties = out.properties.union(selected);
            }
        }
        Ok(out)
    }
}

/// Split a `$expand` value on the commas outside parentheses and outside
/// OData string literals (`'...'`, a doubled quote escaping one). An
/// unbalanced parenthesis or an unterminated literal is an error.
fn split_expand_clauses(expand: &str) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut start = 0usize;
    for (i, c) in expand.char_indices() {
        match c {
            // A doubled quote inside a literal toggles twice, so it
            // needs no special case.
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| format!("unbalanced ')' in $expand {expand:?}"))?;
            }
            ',' if !quoted && depth == 0 => {
                out.push(&expand[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    if quoted || depth != 0 {
        return Err(format!("unterminated option in $expand {expand:?}"));
    }
    out.push(&expand[start..]);
    Ok(out)
}

/// One `$expand` clause as `(navigation name, options)`: the options are
/// the text inside the clause's parentheses, `None` when it has none.
/// The clause must end at the parenthesis that closes its options.
fn split_clause(clause: &str) -> Result<(&str, Option<&str>), String> {
    let Some(open) = clause.find('(') else {
        return Ok((clause, None));
    };
    let name = clause[..open].trim_end();
    let inner = clause[open + 1..]
        .strip_suffix(')')
        .ok_or_else(|| format!("$expand clause {clause:?} does not end with its options"))?;
    Ok((name, Some(inner)))
}

/// The `$expand` navigation-property name.
const SVEP: &str = "singleValueExtendedProperties";

fn graph_attachment_value(message_id: &str, a: &Attachment, include_bytes: bool) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "@odata.type".to_string(),
        Value::String("#microsoft.graph.fileAttachment".to_string()),
    );
    obj.insert(
        "@odata.mediaContentType".to_string(),
        Value::String(a.content_type.clone()),
    );
    obj.insert("id".to_string(), Value::String(a.blob_id.clone()));
    obj.insert("name".to_string(), Value::String(a.name.clone()));
    obj.insert(
        "contentType".to_string(),
        Value::String(a.content_type.clone()),
    );
    obj.insert("size".to_string(), Value::Number(a.size.into()));
    obj.insert(
        "isInline".to_string(),
        Value::Bool(matches!(a.disposition, Disposition::Inline)),
    );
    if let Some(cid) = &a.cid {
        obj.insert("contentId".to_string(), Value::String(cid.clone()));
    }
    obj.insert(
        "lastModifiedDateTime".to_string(),
        Value::String("1970-01-01T00:00:00Z".to_string()),
    );
    obj.insert(
        "@odata.id".to_string(),
        Value::String(format!(
            "/v1.0/me/messages/{message_id}/attachments/{}",
            a.blob_id
        )),
    );
    if include_bytes {
        obj.insert(
            "contentBytes".to_string(),
            Value::String(crate::b64::encode(&a.data)),
        );
    }
    Value::Object(obj)
}

fn find_email_with_attachment<'a>(
    fixture: &'a Fixture,
    account_id: &'a str,
    message_id: &str,
    attachment_id: &str,
) -> Option<(&'a Email, &'a Attachment)> {
    let email = fixture.graph_email(account_id, message_id)?;
    let att = email
        .attachments
        .iter()
        .find(|a| a.blob_id == attachment_id)?;
    Some((email, att))
}
