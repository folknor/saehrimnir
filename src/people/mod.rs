//! Google People API mock.
//!
//! axum router serving `/v1/people/me/connections` and
//! `/v1/otherContacts` over plain HTTP. Real Google People API
//! lives on a separate host (`https://people.googleapis.com/v1`)
//! from Gmail, so the mock serves it on a sibling listener.
//!
//! Surface scope:
//!
//! - `GET /v1/people/me/connections` (paged list with sync-token
//!   recovery). Each Person carries the enriched fixture columns:
//!   names, emails, `phoneNumbers`, `organizations`, `biographies`,
//!   and `memberships` (contact-group membership).
//! - `GET /v1/contactGroups` (the fixture's `[[contact_group]]`
//!   rows; empty-but-200 when none). The Google client lists groups
//!   when discovering address books.
//! - `GET /v1/otherContacts` (pages the fixture's `[[other_contact]]`
//!   auto-collected corpus with readMask / pageToken) and
//!   `GET /v1/otherContacts/{id}` (one of them).
//! - `people:listDirectoryPeople` / `people:searchDirectoryPeople`
//!   (organization directory / GAL search over the fixture's
//!   `[[directory_person]]` rows). Access is
//!   `Fixture::directory_permitted` (`[[account]] directory`, else
//!   whether the account has directory people): a refused account
//!   answers 403. A permitted account with no people answers an empty page.
//! - `people:searchContacts` (phrase-prefix search of the personal
//!   contacts) and `POST /v1/people:createContact`.
//! - `PATCH /v1/people/{id}:updateContact?updatePersonFields=...`
//!   (write-back of the selected fields behind an etag precondition,
//!   plus records `contact_updated`).
//! - Every Person-emitting route enforces its `personFields` /
//!   `readMask`; writes store or refuse each field.
//! - `PATCH /v1/people/{id}:updateContactPhoto` stores the sniffed
//!   image bytes on the contact and `DELETE
//!   /v1/people/{id}:deleteContactPhoto` clears them; the photo reads
//!   back as a `data:` URI `photos[].url`.
//! - `DELETE /v1/people/{id}:deleteContact` (write-back delete;
//!   removes the contact and records a `contact_destroyed`
//!   transition so the next delta emits a `metadata.deleted`
//!   tombstone).
//!
//! Anything else falls to a catchall that answers the People error
//! envelope. The readiness sentinel carries a `PEOPLE <port>` line, which
//! the harness maps to the base URL the People client takes. The handler
//! rules (account scoping, etags, sync tokens, masks) are in `contacts.rs`.

pub mod contacts;

use std::sync::Arc;

use axum::{Router, extract::Request, http::StatusCode, response::Response, routing::any};

use crate::oauth::BearerFailure;
use crate::shared::SharedHandles;

#[derive(Clone)]
pub struct AppState {
    pub shared: SharedHandles,
}

impl AppState {
    pub fn for_test(shared: SharedHandles) -> Self {
        Self { shared }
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
        crate::lua::Override::Tagged {
            status, message, ..
        } => Some(error(StatusCode::BAD_REQUEST, &message, &status)),
        crate::lua::Override::Failed => Some(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::lua::DISPATCH_FAILURE_MESSAGE,
            "internalError",
        )),
        // `drop` is SMTP-only.
        crate::lua::Override::None | crate::lua::Override::Drop { .. } => None,
    }
}

/// Build the People router; same layering as `gmail::router` (see
/// `crate::listener`).
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .merge(contacts::router())
        .fallback(any(not_implemented))
        .with_state(state);
    crate::listener::with_bearer(
        crate::listener::with_request_tap(inner, &shared, "people"),
        &shared,
        deny,
    )
}

fn deny(failure: BearerFailure) -> Response {
    error(failure.status(), failure.message(), "authError")
}

/// People API error envelope: the Google shape plus the canonical
/// `error.status`; see `crate::listener::google_error`.
pub fn error(status: StatusCode, message: &str, reason: &str) -> Response {
    crate::listener::google_error(status, message, reason, true)
}

async fn not_implemented(req: Request) -> Response {
    crate::listener::google_not_implemented(&req, true)
}

pub use crate::listener::ok_json;
