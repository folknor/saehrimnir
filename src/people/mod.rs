//! Google People API mock.
//!
//! axum router serving `/v1/people/me/connections` and
//! `/v1/otherContacts` over plain HTTP. Real Google People API
//! lives on a separate host (`https://people.googleapis.com/v1`)
//! from Gmail, so this is a sibling listener, not a path-prefix
//! mount on the Gmail one - keeps the protocol separation clean
//! and lets ratatoskr's eventual `RATATOSKR_TEST_PEOPLE_ENDPOINT`
//! override point at exactly this listener.
//!
//! Surface scope:
//!
//! - `GET /v1/people/me/connections` (paged list with sync-token
//!   recovery). Each Person carries the enriched fixture columns:
//!   names, emails, `phoneNumbers`, `organizations`, `biographies`,
//!   and `memberships` (contact-group membership).
//! - `GET /v1/contactGroups` (the fixture's `[[contact_group]]`
//!   rows; empty-but-200 when none). bifrost-google fetches this
//!   unconditionally during `address_books_list`, so a 404 breaks
//!   the entire Google contact pull.
//! - `GET /v1/otherContacts` (pages the fixture's `[[other_contact]]`
//!   auto-collected corpus with readMask / pageToken) and
//!   `GET /v1/otherContacts/{id}` (one of them).
//! - `people:listDirectoryPeople` / `people:searchDirectoryPeople`
//!   (organization directory / GAL search over the fixture's
//!   `[[directory_person]]` rows; an account with no directory
//!   people answers 403, a terminal refusal in bifrost).
//! - `people:searchContacts` (phrase-prefix search of the personal
//!   contacts) and `POST /v1/people:createContact`.
//! - `PATCH /v1/people/{id}:updateContact?updatePersonFields=...`
//!   (write-back of the selected fields behind an etag precondition,
//!   plus records `contact_updated`).
//! - Every Person-emitting route enforces its `personFields` /
//!   `readMask`; writes store or refuse each field. The photo verbs
//!   are refused (the fixture has no photo to store).
//! - `DELETE /v1/people/{id}:deleteContact` (write-back delete;
//!   removes the contact and records a `contact_destroyed`
//!   transition so the next delta emits a `metadata.deleted`
//!   tombstone).

pub mod contacts;

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};

use crate::oauth::BearerDecision;
use crate::shared::SharedHandles;

#[derive(Clone)]
pub struct AppState {
    pub shared: SharedHandles,
}

impl AppState {
    pub fn for_test(fixture: crate::shared::FixtureHandle) -> Self {
        Self {
            shared: SharedHandles::for_test(fixture),
        }
    }

    pub(crate) fn fixture(&self) -> std::sync::RwLockReadGuard<'_, crate::fixture::Fixture> {
        self.shared.fixture.read().expect("fixture lock poisoned")
    }

    /// Replace the request log on the shared handle bag. Mirrors
    /// `gmail::AppState::with_request_log` for parity.
    pub fn with_request_log(mut self, log: crate::request_log::RequestLog) -> Self {
        self.shared.request_log = log;
        self
    }

    /// Attach a Lua dispatcher.
    pub fn with_dispatcher(mut self, dispatcher: Arc<crate::lua::Dispatcher>) -> Self {
        self.shared.dispatcher = Some(dispatcher);
        self
    }
}

pub fn maybe_override(
    state: &AppState,
    command: &str,
    build_req: impl FnOnce(&mut dellingr::State) -> dellingr::Result<()>,
) -> Option<Response> {
    let d = state.shared.dispatcher.as_ref()?;
    match d.dispatch("people", command, build_req) {
        crate::lua::Override::Tagged { status, message } => {
            Some(error(StatusCode::BAD_REQUEST, &message, &status))
        }
        crate::lua::Override::None => None,
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(contacts::router())
        .fallback(any(not_implemented))
        .layer(middleware::from_fn_with_state(state.clone(), log_request))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_bearer_middleware,
        ))
        .with_state(state)
}

async fn enforce_bearer_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let decision = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        crate::oauth::check_bearer(&fixture, &state.shared.token_store, req.headers())
    };
    match decision {
        BearerDecision::Allow => next.run(req).await,
        BearerDecision::Deny(reason) => error(StatusCode::UNAUTHORIZED, &reason, "authError"),
    }
}

async fn log_request(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let conn_id = req
        .extensions()
        .get::<axum::extract::ConnectInfo<crate::connection_id::ConnInfo>>()
        .map(|c| c.id);
    // See `graph::log_request` / `crate::announce`.
    crate::announce::fire_for_request(&state.shared, "people", &format!("{method} {path}"));
    state.shared.request_log.record_with_conn(
        "people",
        format!("{method} {path}"),
        json!({ "query": query }),
        conn_id,
    );
    state.shared.latency.sleep_for("people").await;
    next.run(req).await
}

/// People API error envelope. Mirrors the Gmail shape; the People
/// API uses the same Google Cloud error contract. Args are
/// `(http_status, human_message, errors[0].reason)` - Google
/// family convention. See `graph::error` for the OData reverse.
pub fn error(status: StatusCode, message: &str, reason: &str) -> Response {
    // Google's canonical `error.status`, derived from the HTTP status
    // (and, for a 400, the reason that distinguishes a precondition
    // failure from a malformed request).
    let canonical = match (status.as_u16(), reason) {
        (400, "failedPrecondition") => "FAILED_PRECONDITION",
        (400, _) => "INVALID_ARGUMENT",
        (401, _) => "UNAUTHENTICATED",
        (403, _) => "PERMISSION_DENIED",
        (404, _) => "NOT_FOUND",
        // Statuses with no single canonical spelling carry none.
        _ => "",
    };
    let mut body = json!({
        "error": {
            "code": status.as_u16(),
            "message": message,
            "errors": [{
                "domain": "global",
                "reason": reason,
                "message": message,
            }],
        }
    });
    if !canonical.is_empty() {
        body["error"]["status"] = Value::String(canonical.into());
    }
    (status, Json(body)).into_response()
}

async fn not_implemented(req: Request) -> Response {
    let path = req.uri().path().to_string();
    error(
        StatusCode::NOT_FOUND,
        &format!("v0 mock does not implement {} {path}", req.method()),
        "notFound",
    )
}

pub fn ok_json(v: Value) -> Response {
    (StatusCode::OK, Json(v)).into_response()
}

/// Async listener entry. Mirrors the shape of `gmail::serve` so
/// `main.rs` can spawn it identically. Kept as `serve` for
/// consistency even though the body is just `axum::serve`.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: AppState,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let app = router(state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<crate::connection_id::ConnInfo>(),
    )
    .with_graceful_shutdown(async move {
        while shutdown_rx.changed().await.is_ok() {
            if *shutdown_rx.borrow() {
                return;
            }
        }
    })
    .await
}
