//! Microsoft Graph mock.
//!
//! axum router serving `/v1.0/me/...` and `/v1.0/users/{id}/...` over
//! plain HTTP: mail, calendar, contacts, categories, groups, profile
//! and settings, one sibling file per resource family (see the
//! resource-category table in `reference/ratatoskr-graph-surface.md`).
//! A path no route models falls through to a Graph-shaped 404
//! `ResourceNotImplemented`. That stays 404, not 501: it is what real
//! Graph answers for an unknown resource, while an unmodelled METHOD
//! on a modelled `$batch` message path answers 501 so an
//! absence-tolerant consumer cannot mistake it for "already gone".

pub mod calendar;
pub mod contacts;
pub mod group_sync;
pub mod label_sync;
pub mod mail;
pub mod odata;
pub mod profile;
pub mod search;
pub mod settings;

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
/// any `Override::Tagged` into a Graph 400 error response. Returns
/// `None` when no override fired (caller proceeds with default
/// behaviour).
///
/// `build_req` populates the `req` table with command-specific
/// fields. The dispatcher pre-populates `call_index`.
pub fn maybe_override(
    state: &AppState,
    command: &str,
    build_req: impl FnOnce(&mut dellingr::State) -> dellingr::Result<()>,
) -> Option<Response> {
    let d = state.shared.dispatcher.as_ref()?;
    match d.dispatch("graph", command, build_req) {
        crate::lua::Override::Tagged { status, message } => {
            Some(error(StatusCode::BAD_REQUEST, &status, &message))
        }
        crate::lua::Override::None => None,
    }
}

/// Build the Graph router. v0 mounts mail handlers under
/// `/v1.0/me/`; everything else is caught by [`not_implemented`].
///
/// Layer order matters: axum applies layers in reverse declaration
/// order ("onion" semantics), so the bearer-enforcement layer ends
/// up *outermost* and `log_request` runs only for allowed requests.
/// That is intentional - denied requests skip the request log
/// entirely, no auth-bypassed-but-logged paradox - but tests
/// asserting "no extra calls happened" cannot see denied probes.
/// (Observed during 2026-05-09 review.) The `not_implemented`
/// fallback is *inside* both layers, so 404s still get logged when
/// auth allows them through.
pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(profile::router())
        .merge(mail::router())
        .merge(calendar::router())
        .merge(contacts::router())
        .merge(label_sync::router())
        .merge(group_sync::router())
        .merge(settings::router())
        .fallback(any(not_implemented))
        .layer(middleware::from_fn_with_state(state.clone(), log_request))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_bearer_middleware,
        ))
        .with_state(state)
}

/// When `fixture.oauth.enforce` is true, reject requests without a
/// valid `Authorization: Bearer` header before the route handler
/// runs. Returns the standard Graph error envelope on rejection so
/// the wire shape matches the rest of the surface.
async fn enforce_bearer_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    // Scope the fixture read guard so it drops before `next.run`
    // awaits the inner handler chain. Holding a read lock across the
    // await would back up any concurrent writer (`Email/set` /
    // `Mailbox/set` on the JMAP listener) for the duration of the
    // chained handler, even though we no longer need the fixture
    // ourselves.
    let decision = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        crate::oauth::check_bearer(&fixture, &state.shared.token_store, req.headers())
    };
    match decision {
        BearerDecision::Allow => next.run(req).await,
        BearerDecision::Deny(reason) => error(
            StatusCode::UNAUTHORIZED,
            "InvalidAuthenticationToken",
            &reason,
        ),
    }
}

/// Per-request middleware that records `(method, path)` into the
/// shared request log before the handler runs. Query strings are
/// dropped so `?$top=10` and `?$top=20` collapse to the same entry
/// for assertion purposes; tests that need the query string can
/// look in `detail.query`.
async fn log_request(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let conn_id = req
        .extensions()
        .get::<axum::extract::ConnectInfo<crate::connection_id::ConnInfo>>()
        .map(|c| c.id);
    // Fixture-declared announce triggers fire HERE: before the handler
    // runs, so the change and its push are strictly ordered ahead of
    // the response this request is about to produce. That ordering is
    // the whole point - see `crate::announce`. The trigger's own log
    // row lands ahead of this request's row for the same reason.
    crate::announce::fire_for_request(&state.shared, "graph", &format!("{method} {path}"));
    state.shared.request_log.record_with_conn(
        "graph",
        format!("{method} {path}"),
        json!({ "query": query }),
        conn_id,
    );
    state.shared.latency.sleep_for("graph").await;
    next.run(req).await
}

/// Graph error envelope, RFC 7807 / Microsoft Graph error format.
/// Args are `(http_status, odata_code, human_message)`. Reverse
/// order from the Google-family `error(status, message, reason)`
/// in `gmail/gcal/people` because the OData `code` field is named
/// differently from Google's `errors[0].reason` and each signature
/// orders its params to match the wire field it populates.
pub fn error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({
        "error": {
            "code": code,
            "message": message,
        }
    });
    (status, Json(body)).into_response()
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
