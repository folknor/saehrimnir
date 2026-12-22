//! Microsoft Graph mock.
//!
//! HTTP router serving `/v1.0/me/...` and `/v1.0/users/{id}/...` over
//! plain HTTP: mail, calendar, contacts, categories, groups, profile
//! and settings, one sibling file per resource family; the wire
//! contract is `docs/protocols/graph.md`. A new family is a
//! new file merged in [`router`].
//! A path no route models falls through to a Graph-shaped 404
//! `ResourceNotImplemented`. That stays 404, not 501: it is what real
//! Graph answers for an unknown resource, while an unmodelled METHOD
//! on a modelled `$batch` message path answers 501 so an
//! absence-tolerant consumer cannot mistake it for "already gone".
//!
//! Bearer enforcement (fixture `[oauth] enforce`) wraps the request tap,
//! so a denied request is neither logged nor fires an announce trigger;
//! the OneDrive upload-session routes sit outside the bearer layer
//! because their `uploadUrl` is a pre-authenticated credential (see
//! [`router`]). The EWS router is merged into this listener by `run.rs`
//! and carries its own bearer layer, since the merged routes sit outside
//! Graph's layers.
//!
//! `me` aliases the bearer-resolved primary account; `users/{id}` twins
//! exist per resource family, and an unknown id answers 404
//! `ResourceNotFound`. Mutations write through `Fixture::mutate` and
//! record the same transitions the other protocols observe. Module map:
//! `mail` (folders, messages, `$batch`, drafts, delta), `search`
//! (message `$filter` / KQL `$search`), `calendar`, `contacts`,
//! `label_sync` (master categories), `group_sync` (read-only groups),
//! `profile` (`/me`, the first call a Graph account makes),
//! `directory` (GAL search), `settings` (accept-and-ignore stubs),
//! `drive` (OneDrive hosting over `crate::cloud`), `exchange_ids`
//! (`translateExchangeIds`) and `extended_properties` (modelled
//! `singleValueExtendedProperties`: reactions, reply threading, last
//! verb). `calendarView/delta` state lives in `crate::delta_rounds`.

pub mod calendar;
pub mod contacts;
mod directory;
pub mod drive;
pub mod exchange_ids;
mod extended_properties;
pub mod group_sync;
pub mod label_sync;
pub mod mail;
pub mod odata;
pub mod profile;
pub mod search;
pub mod settings;
mod version;

use std::sync::Arc;

use crate::web::{IntoResponse, Json, Request, Response, Router, any};
use http::StatusCode;
use serde_json::{Value, json};

use crate::oauth::BearerFailure;
use crate::shared::SharedHandles;

/// Fixture opt-ins under `[quirks.graph]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub client_category_ids: bool,
    pub rename_categories: bool,
    pub lossy_message_categories: bool,
    pub lossy_attendees: bool,
    pub reversed_timed_events: bool,
    pub lenient_recurrence: bool,
    pub unbounded_numbered_range: bool,
    pub yearly_day_in_every_month: bool,
    pub omit_calendar_top: bool,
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

    /// Acquire a brief read guard on the shared fixture. Caller-side
    /// helpers (`folder_value`, `resolve_folder`, ...) want `&Fixture`
    /// and the read guard derefs to it. Drop the guard before any
    /// `.await` or dispatcher call - middleware and `maybe_override`
    /// must run first.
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

/// Consult the Lua dispatcher for `("graph", command)` and convert
/// a tagged override or dispatch failure into a Graph error response.
/// Returns `None` when the default operation should run.
///
/// `build_req` populates the `req` table with command-specific
/// fields. The dispatcher pre-populates `call_index`.
pub fn maybe_override(
    state: &AppState,
    command: &str,
    build_req: impl FnOnce(&mut dellingr::State) -> dellingr::Result<()>,
) -> Option<Response> {
    override_error(state, command, build_req).map(IntoResponse::into_response)
}

fn override_error(
    state: &AppState,
    command: &str,
    build_req: impl FnOnce(&mut dellingr::State) -> dellingr::Result<()>,
) -> Option<(StatusCode, Json<Value>)> {
    let d = state.shared.dispatcher.as_ref()?;
    match d.dispatch("graph", command, build_req) {
        crate::lua::Override::Tagged {
            status, message, ..
        } => {
            let code = if command == "list_users" && status == "Authorization_RequestDenied" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            Some((code, Json(error_body(&status, &message))))
        }
        crate::lua::Override::Failed => Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_body(
                "ErrorInternalServerError",
                crate::lua::DISPATCH_FAILURE_MESSAGE,
            )),
        )),
        // The dispatcher rejects `drop` outside SMTP.
        crate::lua::Override::None | crate::lua::Override::Drop { .. } => None,
    }
}

/// Build the Graph router. v0 mounts mail handlers under
/// `/v1.0/me/`; everything else is caught by [`not_implemented`].
///
/// Bearer enforcement wraps the request tap, so a denied request
/// skips the request-log ring (tests asserting "no extra calls
/// happened" cannot see denied probes; the response sink still does).
/// The fallback sits inside both, so an authorised 404 is logged. See
/// `crate::listener`.
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .merge(profile::router())
        .merge(directory::router())
        .merge(mail::router())
        .merge(calendar::router())
        .merge(contacts::router())
        .merge(label_sync::router())
        .merge(group_sync::router())
        .merge(settings::router())
        .merge(drive::router())
        .merge(exchange_ids::router())
        .fallback(any(not_implemented))
        .with_state(state.clone());
    // OneDrive upload sessions: the `uploadUrl` is a pre-authenticated
    // credential the client PUTs to without a token, so these routes sit
    // outside the bearer layer (still tapped, so they are logged).
    let uploads = crate::listener::with_request_tap(
        drive::upload_router().with_state(state),
        &shared,
        "graph",
    );
    crate::listener::with_bearer(
        crate::listener::with_request_tap(inner, &shared, "graph"),
        &shared,
        deny,
    )
    .merge(uploads)
}

/// The Graph error envelope for a bearer refusal; the class status
/// and `WWW-Authenticate` challenge come from `BearerFailure::apply`.
fn deny(failure: BearerFailure) -> Response {
    error(
        failure.status(),
        "InvalidAuthenticationToken",
        failure.message(),
    )
}

/// Graph error envelope, RFC 7807 / Microsoft Graph error format.
/// Args are `(http_status, odata_code, human_message)`. Reverse
/// order from the Google-family `error(status, message, reason)`
/// in `gmail/gcal/people` because the OData `code` field is named
/// differently from Google's `errors[0].reason` and each signature
/// orders its params to match the wire field it populates.
pub fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(error_body(code, message))).into_response()
}

fn error_body(code: &str, message: &str) -> Value {
    json!({
        "error": {
            "code": code,
            "message": message,
        }
    })
}

/// Catchall for any path we haven't implemented yet. Returns the
/// canonical Graph error shape so the client gets a uniform "not
/// implemented in v0" response.
async fn not_implemented(req: Request) -> Response {
    let path = req.uri().path().to_string();
    error(
        StatusCode::NOT_FOUND,
        "ResourceNotImplemented",
        &format!("v0 mock does not implement {} {path}", req.method()),
    )
}

/// Surface a value-wrapped OData collection. Exposed for tests and
/// for handlers in the resource modules.
pub fn ok_json(v: Value) -> Response {
    (StatusCode::OK, Json(v)).into_response()
}

/// The declared account a Graph `users/{user}` segment names. Real
/// Graph takes either the user's object id or its userPrincipalName
/// there, so `{user}` is the account id (exact) or, failing that, the
/// account `name` (its address, compared case-insensitively like every
/// other name lookup); `me` aliases the primary. The loader rejects an
/// account id that equals another account's name, so the id-first
/// order never decides between two accounts.
///
/// The one resolver for every Graph `users/{user}` shape: the routed
/// `/v1.0/users/{user}/...` twins, the hand-parsed `$batch`
/// sub-request URLs, and a `users/{user}/...` subscription resource.
pub(crate) fn graph_user<'a>(
    fixture: &'a crate::fixture::Fixture,
    user: &str,
) -> Option<&'a crate::fixture::Account> {
    if user == "me" {
        return Some(fixture.primary_account());
    }
    fixture.account(user).or_else(|| {
        fixture
            .accounts
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(user))
    })
}

/// Resolve the `{user}` path segment from `/v1.0/users/{user}/...`
/// to the matching declared `account_id` through [`graph_user`].
/// Returns `Err(Response)` (HTTP 404 with
/// `{"error": {"code": "ResourceNotFound"}}`) for an unknown user so
/// each handler can early-return with one line.
///
/// Used by the per-account routing layer in `mail.rs`,
/// `calendar.rs`, `contacts.rs`, and `label_sync.rs`. Lives here
/// so the four resource modules don't redeclare it.
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_user_account(
    fixture: &crate::fixture::Fixture,
    user: &str,
) -> Result<String, Response> {
    match graph_user(fixture, user) {
        Some(a) => Ok(a.id.clone()),
        None => Err(error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            &format!("user {user:?} not found"),
        )),
    }
}
