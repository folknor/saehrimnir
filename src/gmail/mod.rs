//! Gmail REST API mock.
//!
//! HTTP router serving `/gmail/v1/users/me/...` over plain HTTP.
//! Mail sync (`mail.rs`) plus Google Drive attachment hosting
//! (`drive.rs`, co-mounted here because the Google client's Drive base is
//! configurable and a listener of its own would need a sentinel name the
//! harness rejects); everything else falls through to the Gmail error
//! envelope on 404. See `docs/protocols/gmail.md`.

mod drafts;
pub mod drive;
pub mod mail;
pub mod search;
pub(crate) mod settings;

use std::sync::Arc;

use crate::web::{Request, Response, Router, any, get, post};
use http::StatusCode;

use crate::oauth::BearerFailure;
use crate::shared::SharedHandles;

/// Fixture opt-ins under `[quirks.gmail]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub silent_watch: bool,
    pub unfiltered_watch: bool,
    pub search_by_label_id: bool,
    pub ignore_label_ids: bool,
    pub drop_invalid_colors: bool,
}

#[derive(Clone)]
pub struct AppState {
    /// Shared handle bag: fixture, dispatcher, request log,
    /// token store. See `crate::shared::SharedHandles`.
    pub shared: SharedHandles,
}

impl AppState {
    /// Build an `AppState` using the test scenario's shared handles.
    pub fn for_test(shared: SharedHandles) -> Self {
        Self { shared }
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
/// a tagged override or dispatch failure into a Gmail error response.
/// Returns `None` when the default operation should run.
pub fn maybe_override(
    state: &AppState,
    command: &str,
    build_req: impl FnOnce(&mut dellingr::State) -> dellingr::Result<()>,
) -> Option<Response> {
    use crate::lua::{Override, OverrideReason};

    let d = state.shared.dispatcher.as_ref()?;
    match d.dispatch("gmail", command, build_req) {
        Override::Tagged {
            status,
            message,
            reason,
        } => {
            let code = status
                .parse::<u16>()
                .ok()
                .filter(|code| (400..=599).contains(code))
                .and_then(|code| StatusCode::from_u16(code).ok());
            let reason = match &reason {
                OverrideReason::Explicit(reason) => reason,
                OverrideReason::Omitted => match code.map(|code| code.as_u16()) {
                    Some(401) => "authError",
                    Some(403) => "forbidden",
                    Some(404) => "notFound",
                    Some(409) => "conflict",
                    Some(429) => "rateLimitExceeded",
                    Some(500..=599) => "backendError",
                    Some(_) => "badRequest",
                    None => &status,
                },
                OverrideReason::Malformed => {
                    let diagnostic = format!(
                        "Lua override for gmail {command}: reason must be a non-blank UTF-8 string"
                    );
                    eprintln!("saehrimnir: {diagnostic}");
                    return Some(error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &diagnostic,
                        "internalError",
                    ));
                }
            };
            Some(error(
                code.unwrap_or(StatusCode::BAD_REQUEST),
                &message,
                reason,
            ))
        }
        Override::Failed => Some(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::lua::DISPATCH_FAILURE_MESSAGE,
            "internalError",
        )),
        // `drop` is SMTP-only.
        Override::None | Override::Drop { .. } => None,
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
        .route("/gmail/v1/users/me/drafts", post(drafts::create))
        .route(
            "/gmail/v1/users/me/drafts/{id}",
            get(drafts::get).put(drafts::update).delete(drafts::delete),
        )
        .route("/gmail/v1/users/me/drafts/send", post(drafts::send))
        .route(
            "/gmail/v1/users/me/settings/filters",
            get(settings::list_filters).post(settings::create_filter),
        )
        .route(
            "/gmail/v1/users/me/settings/filters/{id}",
            crate::web::delete(settings::delete_filter),
        )
        .route(
            "/gmail/v1/users/me/settings/vacation",
            get(settings::get_vacation).put(settings::update_vacation),
        )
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
