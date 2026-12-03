//! Google Drive attachment hosting, co-mounted on the Gmail listener.
//!
//! bifrost hosts an over-limit Gmail attachment in Drive
//! (`crates/google/src/account/cloud.rs`): a resumable session
//! `POST {drive_base}/upload/drive/v3/files?uploadType=resumable` (bearer,
//! `X-Upload-Content-Type` / `X-Upload-Content-Length`, JSON
//! `{name, mimeType}`) answered with the session URI in `Location`; chunk
//! `PUT`s to that URI (`308` with `Range: bytes=0-N` until the last, then
//! `200` with the file); a `DELETE` cancel on failure (Google answers
//! `499`); then `POST drive/v3/files/{id}/permissions` and
//! `GET drive/v3/files/{id}?fields=webViewLink`.
//!
//! Real Drive lives on its own host. bifrost joins every Drive URL to a
//! configurable `drive_base` (`GoogleAccount::with_drive_api_base`), so
//! the routes share the Gmail listener - the paths do not collide with
//! `/gmail/v1` - instead of a listener whose sentinel name the harness
//! would reject. bifrost admits a session URI only on the `drive_base`
//! origin and under its `upload/drive/v3/files` subtree; the mock's is
//! `{base}/upload/drive/v3/files/session/{id}` (a subpath rather than
//! Google's `?upload_id=` query, so the anonymous session verbs have a
//! path of their own outside the bearer layer). See
//! `reference/ratatoskr-gmail-surface.md` "Drive".

use axum::{
    Extension, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde_json::{Value, json};

use super::{AppState, error, ok_json};
use crate::cloud::{ChunkError, ChunkOutcome, CloudFile, MountBase, NewSession, Provider};

/// The bearer-gated Drive routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/upload/drive/v3/files", post(open_session))
        .route("/drive/v3/files/{id}/permissions", post(create_permission))
        .route("/drive/v3/files/{id}", get(get_file))
}

/// The anonymous session-URI routes, mounted outside the bearer layer
/// by `gmail::router`.
pub fn upload_router() -> Router<AppState> {
    Router::new()
        .route(
            "/upload/drive/v3/files/session/{session}",
            put(put_chunk).delete(cancel_session),
        )
        .layer(DefaultBodyLimit::max(crate::graph::drive::MAX_CHUNK))
}

fn base(ext: Option<Extension<MountBase>>) -> Result<String, Response> {
    ext.map(|Extension(MountBase(b))| b).ok_or_else(|| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "listener has no mount base configured",
            "backendError",
        )
    })
}

fn bearer_account(state: &AppState, headers: &HeaderMap) -> String {
    let fixture = state.fixture();
    crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, headers)
}

fn bad(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, message, "badRequest")
}

async fn open_session(
    State(state): State<AppState>,
    mount: Option<Extension<MountBase>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    let base = match base(mount) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let resumable = query
        .as_deref()
        .unwrap_or_default()
        .split('&')
        .any(|kv| kv == "uploadType=resumable");
    if !resumable {
        return bad("only uploadType=resumable is modelled");
    }
    let header_str = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let total = match header_str("x-upload-content-length").map(str::parse::<u64>) {
        None => None,
        Some(Ok(n)) if n > 0 => Some(n),
        Some(_) => return bad("X-Upload-Content-Length must be a positive integer"),
    };
    let meta: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return bad("metadata body must be JSON"),
        }
    };
    let Some(name) = meta.get("name").and_then(Value::as_str) else {
        return bad("metadata must carry a name");
    };
    let mime = meta
        .get("mimeType")
        .and_then(Value::as_str)
        .or_else(|| header_str("x-upload-content-type"))
        .unwrap_or("application/octet-stream");
    let account = bearer_account(&state, &headers);
    let id = state.shared.cloud.open_session(&NewSession {
        provider: Provider::GoogleDrive,
        account_id: &account,
        name,
        mime_type: mime,
        total,
    });
    (
        StatusCode::OK,
        [(
            header::LOCATION,
            format!("{base}/upload/drive/v3/files/session/{id}"),
        )],
    )
        .into_response()
}

fn file_value(f: &CloudFile) -> Value {
    json!({
        "kind": "drive#file",
        "id": f.id,
        "name": f.name,
        "mimeType": f.mime_type,
    })
}

async fn put_chunk(
    State(state): State<AppState>,
    Path(session): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let range = headers
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok());
    match state
        .shared
        .cloud
        .put_chunk(Provider::GoogleDrive, &session, range, &body)
    {
        // `308 Resume Incomplete`, with no `Location`: bytes 0..next are
        // persisted (`next` is at least 1 here, so the range is never
        // empty).
        Ok(ChunkOutcome::Partial { next }) => (
            StatusCode::PERMANENT_REDIRECT,
            [(header::RANGE, format!("bytes=0-{}", next - 1))],
        )
            .into_response(),
        Ok(ChunkOutcome::Complete(file)) => ok_json(file_value(&file)),
        Err(ChunkError::UnknownSession) => error(
            StatusCode::NOT_FOUND,
            "upload session not found",
            "notFound",
        ),
        Err(ChunkError::BadRange(m) | ChunkError::NotSatisfiable(m)) => bad(&m),
    }
}

/// Google answers an accepted cancel with `499 Client Closed Request`;
/// an unknown or already committed session is a 404.
async fn cancel_session(State(state): State<AppState>, Path(session): Path<String>) -> Response {
    if state.shared.cloud.cancel(Provider::GoogleDrive, &session) {
        StatusCode::from_u16(499)
            .unwrap_or(StatusCode::BAD_REQUEST)
            .into_response()
    } else {
        error(
            StatusCode::NOT_FOUND,
            "upload session not found",
            "notFound",
        )
    }
}

async fn create_permission(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let Ok(perm) = serde_json::from_slice::<Value>(&body) else {
        return bad("permission body must be JSON");
    };
    let role = perm.get("role").and_then(Value::as_str);
    let kind = perm.get("type").and_then(Value::as_str);
    if !matches!(role, Some("reader" | "commenter" | "writer")) {
        return bad("role must be reader, commenter or writer");
    }
    match kind {
        Some("anyone") => {}
        Some("domain") if perm.get("domain").and_then(Value::as_str).is_some() => {}
        Some("user" | "group") if perm.get("emailAddress").and_then(Value::as_str).is_some() => {}
        _ => {
            return bad(
                "type must be anyone, domain with a domain, or user / group with an emailAddress",
            );
        }
    }
    let account = bearer_account(&state, &headers);
    let Some((n, _)) =
        state
            .shared
            .cloud
            .share(Provider::GoogleDrive, &account, &id, perm.to_string())
    else {
        return error(StatusCode::NOT_FOUND, "file not found", "notFound");
    };
    ok_json(json!({ "kind": "drive#permission", "id": format!("{id}-perm-{n}") }))
}

async fn get_file(
    State(state): State<AppState>,
    mount: Option<Extension<MountBase>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let base = match base(mount) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let account = bearer_account(&state, &headers);
    let Some(file) = state
        .shared
        .cloud
        .file(Provider::GoogleDrive, &account, &id)
    else {
        return error(StatusCode::NOT_FOUND, "file not found", "notFound");
    };
    let mut v = file_value(&file);
    v["webViewLink"] = Value::String(format!("{base}/drive/file/{}/view", file.id));
    ok_json(v)
}
