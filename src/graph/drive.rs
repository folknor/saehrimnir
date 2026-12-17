//! OneDrive attachment hosting.
//!
//! The client hosts an over-limit attachment in the signed-in user's
//! OneDrive (`crates/graph/src/account/cloud.rs`, always through the
//! primary `/me` client): `POST {prefix}/drive/root:/{path}:/createUploadSession`,
//! anonymous ranged `PUT`s to the returned `uploadUrl` (202 with
//! `nextExpectedRanges` until the last chunk, then 200/201 with the
//! driveItem), a best-effort anonymous `DELETE` of the session on
//! failure, then `POST {prefix}/drive/items/{id}/createLink`.
//!
//! The byte-state machine is `crate::cloud`. The session routes
//! ([`upload_router`]) sit outside the bearer layer: the `uploadUrl` is a
//! pre-authenticated credential so a request to it carries no token. The
//! `uploadUrl` is built from the listener's [`crate::cloud::MountBase`],
//! because the client admits a plain-http upload URL only on its configured
//! Graph origin. See `reference/ratatoskr-graph-surface.md` "OneDrive".

use axum::{
    Extension, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{post, put},
};
use serde_json::{Value, json};

use super::{AppState, error, ok_json};
use crate::cloud::{ChunkError, ChunkOutcome, CloudFile, MountBase, NewSession, Provider};

/// The session lifetime OneDrive reports. A constant: the mock keeps no
/// clock, and nothing expires a session.
const SESSION_EXPIRY: &str = "2099-01-01T00:00:00Z";

/// Upper bound on one chunk PUT body. The client sends 5 MiB chunks; axum's
/// 2 MiB default would refuse the first one.
pub const MAX_CHUNK: usize = 64 * 1024 * 1024;

/// The bearer-gated drive routes, `me` and `users/{user}` twins.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1.0/me/drive/{*rest}", post(drive_me))
        .route("/v1.0/users/{user}/drive/{*rest}", post(drive_user))
}

/// The anonymous upload-session routes. Mounted outside the bearer
/// layer by `graph::router`.
pub fn upload_router() -> Router<AppState> {
    Router::new()
        .route(
            "/upload/onedrive/{session}",
            put(put_chunk).delete(cancel_session),
        )
        .layer(DefaultBodyLimit::max(MAX_CHUNK))
}

fn base(ext: Option<Extension<MountBase>>) -> Result<String, Response> {
    ext.map(|Extension(MountBase(b))| b).ok_or_else(|| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "generalException",
            "listener has no mount base configured",
        )
    })
}

async fn drive_me(
    State(state): State<AppState>,
    mount: Option<Extension<MountBase>>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    body: Bytes,
) -> Response {
    let account = {
        let fixture = state.fixture();
        crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, &headers)
    };
    drive(&state, mount, &account, &rest, &body)
}

async fn drive_user(
    State(state): State<AppState>,
    mount: Option<Extension<MountBase>>,
    Path((user, rest)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let account = match super::resolve_user_account(&state.fixture(), &user) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    drive(&state, mount, &account, &rest, &body)
}

/// Dispatch a POST under `{prefix}/drive/`: `root:/{path}:/createUploadSession`
/// or `items/{id}/createLink`. Anything else is the Graph 404 the catchall
/// would give.
fn drive(
    state: &AppState,
    mount: Option<Extension<MountBase>>,
    account: &str,
    rest: &str,
    body: &[u8],
) -> Response {
    let base = match base(mount) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let json: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalidRequest",
                "body must be JSON",
            );
        }
    };
    if let Some(path) = rest
        .strip_prefix("root:/")
        .and_then(|p| p.strip_suffix(":/createUploadSession"))
    {
        return create_upload_session(state, &base, account, path, &json);
    }
    if let Some(id) = rest
        .strip_prefix("items/")
        .and_then(|p| p.strip_suffix("/createLink"))
        .filter(|id| !id.is_empty() && !id.contains('/'))
    {
        return create_link(state, &base, account, id, &json);
    }
    error(
        StatusCode::NOT_FOUND,
        "ResourceNotImplemented",
        &format!("v0 mock does not implement POST drive/{rest}"),
    )
}

fn create_upload_session(
    state: &AppState,
    base: &str,
    account: &str,
    path: &str,
    body: &Value,
) -> Response {
    if path.is_empty() || path.split('/').any(str::is_empty) {
        return error(
            StatusCode::BAD_REQUEST,
            "invalidRequest",
            "empty path segment",
        );
    }
    // Only `rename` (what the client sends) is modelled; another behaviour
    // would need a commit-time conflict answer the mock does not give.
    let behaviour = body
        .get("@microsoft.graph.conflictBehavior")
        .or_else(|| body.pointer("/item/@microsoft.graph.conflictBehavior"))
        .and_then(Value::as_str);
    if behaviour != Some("rename") {
        return error(
            StatusCode::BAD_REQUEST,
            "invalidRequest",
            "conflictBehavior must be rename, the only modelled behaviour",
        );
    }
    let id = state.shared.cloud.open_session(&NewSession {
        provider: Provider::OneDrive,
        account_id: account,
        name: path,
        mime_type: "application/octet-stream",
        total: None,
    });
    ok_json(json!({
        "uploadUrl": format!("{base}/upload/onedrive/{id}"),
        "expirationDateTime": SESSION_EXPIRY,
        "nextExpectedRanges": ["0-"],
    }))
}

/// The driveItem projection of a stored file: `name` is the last path
/// segment, as OneDrive reports it.
fn drive_item(f: &CloudFile) -> Value {
    let name = f.name.rsplit('/').next().unwrap_or(&f.name);
    json!({
        "id": f.id,
        "name": name,
        "size": f.bytes.len(),
        "file": { "mimeType": f.mime_type },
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
        .put_chunk(Provider::OneDrive, &session, range, &body)
    {
        Ok(ChunkOutcome::Partial { next }) => (
            StatusCode::ACCEPTED,
            axum::Json(json!({
                "expirationDateTime": SESSION_EXPIRY,
                "nextExpectedRanges": [format!("{next}-")],
            })),
        )
            .into_response(),
        Ok(ChunkOutcome::Complete(file)) => {
            (StatusCode::CREATED, axum::Json(drive_item(&file))).into_response()
        }
        Err(ChunkError::UnknownSession) => error(
            StatusCode::NOT_FOUND,
            "itemNotFound",
            "upload session not found",
        ),
        Err(ChunkError::BadRange(m)) => error(StatusCode::BAD_REQUEST, "invalidRequest", &m),
        Err(ChunkError::NotSatisfiable(m)) => {
            error(StatusCode::RANGE_NOT_SATISFIABLE, "invalidRange", &m)
        }
    }
}

async fn cancel_session(State(state): State<AppState>, Path(session): Path<String>) -> Response {
    if state.shared.cloud.cancel(Provider::OneDrive, &session) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(
            StatusCode::NOT_FOUND,
            "itemNotFound",
            "upload session not found",
        )
    }
}

fn create_link(state: &AppState, base: &str, account: &str, id: &str, body: &Value) -> Response {
    let link_type = body.get("type").and_then(Value::as_str);
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("anonymous");
    let role = match link_type {
        Some("view" | "embed") => "read",
        Some("edit") => "write",
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalidRequest",
                "type must be view, edit or embed",
            );
        }
    };
    if !matches!(scope, "anonymous" | "organization" | "users") {
        return error(
            StatusCode::BAD_REQUEST,
            "invalidRequest",
            "scope must be anonymous, organization or users",
        );
    }
    let link_type = link_type.unwrap_or_default();
    let grant = format!("{link_type}:{scope}");
    let Some((n, fresh)) = state
        .shared
        .cloud
        .share(Provider::OneDrive, account, id, grant)
    else {
        return error(
            StatusCode::NOT_FOUND,
            "itemNotFound",
            "drive item not found",
        );
    };
    let status = if fresh {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    (
        status,
        axum::Json(json!({
            "id": format!("{id}-link-{n}"),
            "roles": [role],
            "link": {
                "type": link_type,
                "scope": scope,
                "webUrl": format!("{base}/onedrive/share/{id}/{n}"),
            },
        })),
    )
        .into_response()
}
