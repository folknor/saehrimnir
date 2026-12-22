//! Google Calendar v3 API mock.
//!
//! HTTP router serving `/calendar/v3/users/me/calendarList` and
//! `/calendar/v3/calendars/{id}/events[/...]` over plain HTTP.
//! Real Google Calendar lives at
//! `https://www.googleapis.com/calendar/v3` - shares the
//! `googleapis.com` host with several other Google services but is
//! prefixed by `/calendar/v3`. Its dedicated listener is selected with
//! `--gcal-port`.
//!
//! v0 surface scope:
//!
//! - `GET /calendar/v3/users/me/calendarList`.
//! - `GET /calendar/v3/calendars/{id}/events` (`syncToken` /
//!   `pageToken` / `timeMin` / `timeMax` / `singleEvents` /
//!   `maxResults`).
//! - `POST /calendar/v3/calendars/{id}/events`.
//! - `PATCH /calendar/v3/calendars/{id}/events/{eid}`.
//! - `DELETE /calendar/v3/calendars/{id}/events/{eid}`.
//!
//! Mutations land through `Fixture::mutate` and record the same
//! `event_*` transitions Graph / CalDAV / JMAP write, so a Google
//! Calendar create surfaces in a Graph `calendarView/delta` follow-
//! up. An unknown or evicted sync token returns HTTP 410 Gone.
//!
//! Also served: `GET .../events/{eid}` and
//! `POST .../events/{eid}/move?destination=` (Google `events.move`: the id
//! is kept, one `event_updated` is recorded).
//!
//! The readiness sentinel carries a `GCAL <port>` line, which the
//! harness maps to `RATATOSKR_TEST_GCAL_ENDPOINT`, the base URL the
//! Google Calendar client takes (parallel to the Gmail endpoint).
//! Unmatched paths get the Google error envelope (404). Details of the handlers (sync
//! tokens, roles, etags, recurrence) are in `events.rs`.

pub mod events;

use std::sync::Arc;

use crate::web::{Request, Response, Router, any};
use http::StatusCode;

use crate::oauth::BearerFailure;
use crate::shared::SharedHandles;

/// Fixture opt-ins under `[quirks.gcal]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub allow_reversed_spans: bool,
    pub allow_zero_day_events: bool,
    pub skip_invalid_attendees: bool,
    pub ignore_non_array_attendees: bool,
    pub drop_invalid_organizer: bool,
}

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
    match d.dispatch("gcal", command, build_req) {
        crate::lua::Override::Tagged {
            status, message, ..
        } => {
            let (code, reason) = override_status(&status);
            Some(error(code, &message, reason.unwrap_or(&status)))
        }
        crate::lua::Override::Failed => Some(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::lua::DISPATCH_FAILURE_MESSAGE,
            "backendError",
        )),
        // `drop` is SMTP-only.
        crate::lua::Override::None | crate::lua::Override::Drop { .. } => None,
    }
}

/// Map a Lua override `status` onto the HTTP answer. A quoted 4xx / 5xx
/// code (`status = "429"`) becomes that HTTP status with the Google
/// error reason real Calendar sends for it, so a script can drive the
/// client's rate-limit, auth and conflict recovery rather than only its
/// malformed-request path. Anything else (a non-numeric string, or a
/// code outside 400..=599, where an error envelope on a 2xx could read
/// as success) keeps the original contract: HTTP 400 with `status` as
/// the reason. The returned reason is `None` in that case.
fn override_status(status: &str) -> (StatusCode, Option<&'static str>) {
    let Some(code) = status
        .parse::<u16>()
        .ok()
        .filter(|c| (400..=599).contains(c))
        .and_then(|c| StatusCode::from_u16(c).ok())
    else {
        return (StatusCode::BAD_REQUEST, None);
    };
    let reason = match code.as_u16() {
        401 => "authError",
        403 => "forbidden",
        404 => "notFound",
        409 => "conflict",
        410 => "fullSyncRequired",
        412 => "conditionNotMet",
        429 => "rateLimitExceeded",
        500..=599 => "backendError",
        _ => "badRequest",
    };
    (code, Some(reason))
}

/// Build the Google Calendar router; same layering as `gmail::router`
/// (see `crate::listener`).
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .merge(events::router())
        .fallback(any(not_implemented))
        .with_state(state);
    crate::listener::with_bearer(
        crate::listener::with_request_tap(inner, &shared, "gcal"),
        &shared,
        deny,
    )
}

fn deny(failure: BearerFailure) -> Response {
    error(failure.status(), failure.message(), "authError")
}

/// Google Calendar error envelope (the shape the Google Calendar client
/// reads back); see `crate::listener::google_error`.
pub fn error(status: StatusCode, message: &str, reason: &str) -> Response {
    crate::listener::google_error(status, message, reason, false)
}

async fn not_implemented(req: Request) -> Response {
    crate::listener::google_not_implemented(&req, false)
}

pub use crate::listener::ok_json;
