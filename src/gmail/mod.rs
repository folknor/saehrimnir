//! Gmail REST API mock.
//!
//! axum router serving `/gmail/v1/users/me/...` over plain HTTP.
//! Mail sync (`mail.rs`) plus Google Drive attachment hosting
//! (`drive.rs`, co-mounted here because bifrost's Drive base is
//! configurable and a listener of its own would need a sentinel name the
//! harness rejects); everything else falls through to the Gmail error
//! envelope on 404. See `reference/ratatoskr-gmail-surface.md`.

pub mod drive;
pub mod mail;

use std::sync::Arc;

use axum::{Router, extract::Request, http::StatusCode, response::Response, routing::any};

use crate::oauth::BearerFailure;
use crate::shared::SharedHandles;

#[derive(Clone)]
pub struct AppState {
    /// Shared handle bag: fixture, dispatcher, request log,
    /// token store. See `crate::shared::SharedHandles`.
    pub shared: SharedHandles,
}

impl AppState {
    /// Build an `AppState` around `fixture` with fresh, default
    /// shared handles.
    pub fn for_test(fixture: crate::shared::FixtureHandle) -> Self {
        Self {
            shared: SharedHandles::for_test(fixture),
        }
    }

    /// Acquire a brief read guard on the shared fixture. See
    /// `graph::AppState::fixture` for the rationale.
    pub(crate) fn fixture(&self) -> std::sync::RwLockReadGuard<'_, crate::fixture::Fixture> {
        self.shared.fixture.read().expect("fixture lock poisoned")
    }

    /// Replace the request log on the shared handle bag.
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

/// Consult the Lua dispatcher for `("gmail", command)` and convert
/// any `Override::Tagged` into a Gmail 400 error response. Returns
/// `None` when no override fired.
pub fn maybe_override(
    state: &AppState,
    command: &str,
    build_req: impl FnOnce(&mut dellingr::State) -> dellingr::Result<()>,
) -> Option<Response> {
    let d = state.shared.dispatcher.as_ref()?;
    match d.dispatch("gmail", command, build_req) {
        crate::lua::Override::Tagged { status, message } => {
            Some(error(StatusCode::BAD_REQUEST, &message, &status))
        }
        crate::lua::Override::None => None,
    }
}

/// Build the Gmail router. v0 mounts mail handlers under
/// `/gmail/v1/users/me/`; everything else is caught by the Google
/// `notFound` fallback. Bearer enforcement wraps the request tap (see
/// `crate::listener` for the layer-order contract).
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .merge(mail::router())
        .merge(drive::router())
        .fallback(any(not_implemented))
        .with_state(state.clone());
    // Drive session URIs are pre-authenticated: no bearer, still tapped.
    let uploads = crate::listener::with_request_tap(
        drive::upload_router().with_state(state),
        &shared,
        "gmail",
    );
    crate::listener::with_bearer(
        crate::listener::with_request_tap(inner, &shared, "gmail"),
        &shared,
        deny,
    )
    .merge(uploads)
}

fn deny(failure: BearerFailure) -> Response {
    error(failure.status(), failure.message(), "authError")
}

/// Gmail error envelope; see `crate::listener::google_error`. Args are
/// `(http_status, human_message, errors[0].reason)`.
pub fn error(status: StatusCode, message: &str, reason: &str) -> Response {
    crate::listener::google_error(status, message, reason, false)
}

async fn not_implemented(req: Request) -> Response {
    crate::listener::google_not_implemented(&req, false)
}

pub use crate::listener::ok_json;
