//! CalDAV mock listener.
//!
//! Serves the WebDAV / CalDAV verb surface the bifrost CalDAV client
//! (`bifrost-caldav`) exercises over plain HTTP: `PROPFIND`, `REPORT`
//! (calendar-multiget, calendar-query, RFC 6578 sync-collection),
//! `GET`, `PUT`, `DELETE`, `MOVE`, `MKCALENDAR`, and the scheduling
//! outbox `POST`.
//!
//! The mock binds its own port (separate from the JMAP / Graph /
//! Gmail HTTP listeners) because CalDAV uses non-standard HTTP
//! verbs (`PROPFIND`, `REPORT`) that some intermediaries refuse to
//! pipe through, and clients identify the listener by its DAV-
//! namespaced response shape rather than a path prefix on a shared
//! host.
//!
//! Calendar collections and events project from the existing
//! `[[calendar]]` / `[[event]]` fixture entries the Graph calendar
//! surface already uses, so a single fixture exercises both
//! backends. Mutations (`PUT` / `DELETE`) route through
//! `Fixture::mutate` so the change_log lights up in the same way
//! Graph `POST /events` / `PATCH` / `DELETE` does. A subsequent
//! Graph `calendarView/delta` walk observes the CalDAV write
//! through the same `event_*` id sets, and vice versa.
//!
//! See `reference/ratatoskr-caldav-surface.md` for the wire shape.

pub(crate) mod etag;
pub mod ical;
mod query;
mod sync;
pub mod xml;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;

use crate::shared::SharedHandles;
use etag::{IfMatchOutcome, if_match as if_match_matches};

#[derive(Clone)]
pub struct AppState {
    pub shared: SharedHandles,
}

impl AppState {
    pub fn for_test(shared: SharedHandles) -> Self {
        Self { shared }
    }
}

/// Build the CalDAV router. CalDAV uses HTTP verbs (`PROPFIND`,
/// `REPORT`) that axum's `MethodFilter` doesn't enumerate, so we
/// install a single `any` fallback that dispatches internally on
/// `(method, path)`. The verb name is matched textually so the
/// extension verbs flow through without a custom `MethodFilter`.
///
/// Bearer enforcement layers in front of dispatch when
/// `fixture.oauth.enforce` is true, mirroring the Graph / Gmail /
/// JMAP listeners. CalDAV has no shared error-envelope schema; the
/// rejection is the bare class status and `WWW-Authenticate`
/// challenge (see `crate::oauth::BearerFailure`), with an empty body.
/// Without the layer, a fixture that flips bearer enforcement on would
/// still let CalDAV `PUT` / `DELETE` mutate state with no token.
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .route("/", any(dispatch))
        .route("/{*rest}", any(dispatch))
        .with_state(state);
    crate::listener::with_bearer(inner, &shared, crate::listener::empty_deny)
}

/// Method-name constants. Axum's `Method::PROPFIND` / `Method::REPORT`
/// aren't compile-time constants; we match on `as_str()` against
/// these uppercase strings. The HTTP spec requires methods are
/// case-sensitive uppercase tokens, and reqwest (ratatoskr's HTTP
/// stack) emits them that way.
const PROPFIND: &str = "PROPFIND";
const REPORT: &str = "REPORT";
const MKCALENDAR: &str = "MKCALENDAR";
const MOVE: &str = "MOVE";

/// Every verb the listener models: the `OPTIONS` `Allow` value and the
/// `Allow` on a 405 for any other verb.
const ALLOW: &str = "OPTIONS, PROPFIND, REPORT, GET, PUT, POST, DELETE, MKCALENDAR, MOVE";

/// Resolve the requesting principal from an `Authorization: Basic`
/// header. Returns `Some(account_id)` when the decoded username matches
/// a declared fixture account by id, else `None`. Multi-account CalDAV
/// fixtures rely on this to route the bootstrap PROPFIND on `/` to the
/// authenticating principal rather than always to the fixture's
/// primary - real CalDAV servers identify the user from the credential.
fn account_from_basic_auth(
    fixture: &crate::fixture::Fixture,
    headers: &HeaderMap,
) -> Option<String> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let b64 = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))?;
    let decoded = crate::imap::sasl_decode_b64(b64.trim())?;
    let creds = std::str::from_utf8(&decoded).ok()?;
    let (user, _pass) = creds.split_once(':')?;
    fixture.account(user).map(|a| a.id.clone())
}

async fn dispatch(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: Bytes,
) -> Response {
    let path = uri.path();

    // Record into the cross-protocol request log so
    // `GET /test/requests` covers CalDAV the same way it covers
    // Graph + Gmail. Query strings are stripped from `command` and
    // surfaced in `detail.query` to match the existing convention.
    state.shared.request_log.record_with_conn(
        "caldav",
        format!("{method} {path}"),
        json!({ "query": uri.query() }),
        connection_id,
    );
    state.shared.latency.sleep_for("caldav").await;

    let m = method.as_str();
    if m == PROPFIND {
        return handle_propfind(&state, path, &headers, &body);
    }
    if m == REPORT {
        return handle_report(&state, path, &headers, &body);
    }
    if m == MKCALENDAR {
        return handle_mkcalendar(&state, path, &body);
    }
    match method {
        Method::GET => handle_get(&state, path),
        Method::PUT => handle_put(&state, path, &headers, &body),
        Method::DELETE => handle_delete(&state, path, &headers),
        Method::POST => handle_post(&state, path, &headers, &body, connection_id),
        Method::OPTIONS => handle_options(),
        _ if m == MOVE => handle_move(&state, path, &headers),
        _ => method_not_allowed(ALLOW),
    }
}

// ── PROPFIND ────────────────────────────────────────────────────────

fn handle_propfind(state: &AppState, path: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let depth = depth_header(headers);
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");

    let auth_user = account_from_basic_auth(&fixture, headers);
    match parse_path(&fixture, path) {
        ResourcePath::Root => propfind_root(&fixture, auth_user.as_deref(), body_str),
        ResourcePath::WellKnown => propfind_root(&fixture, auth_user.as_deref(), body_str),
        ResourcePath::Principal { user } => propfind_principal(&fixture, &user, body_str),
        ResourcePath::CalendarHome { user } => {
            propfind_calendar_home(&fixture, &user, body_str, depth)
        }
        ResourcePath::Calendar { user, calendar_id } => {
            propfind_calendar(&fixture, &user, &calendar_id, body_str, depth)
        }
        ResourcePath::Event {
            user,
            calendar_id,
            event_id,
        } => propfind_event(&fixture, &user, &calendar_id, &event_id, body_str),
        // A PROPFIND on the outbox collection itself is not part of the
        // RSVP flow (bifrost only POSTs there); v0 treats it as absent.
        ResourcePath::ScheduleOutbox => not_found(path),
        ResourcePath::Unknown => not_found(path),
    }
}

/// What kind of CalDAV resource a request URL refers to. Parsing is
/// permissive about a trailing slash because real clients send both
/// `/calendars/{user}` and `/calendars/{user}/`.
#[derive(Debug)]
enum ResourcePath {
    Root,
    WellKnown,
    Principal {
        user: String,
    },
    CalendarHome {
        user: String,
    },
    Calendar {
        user: String,
        calendar_id: String,
    },
    Event {
        user: String,
        calendar_id: String,
        event_id: String,
    },
    /// RFC 6638 scheduling outbox (`/calendars/{user}/outbox/`).
    /// bifrost POSTs the iTIP REPLY here during an RSVP.
    ScheduleOutbox,
    Unknown,
}

fn parse_path(fixture: &crate::fixture::Fixture, path: &str) -> ResourcePath {
    if path == "/" {
        return ResourcePath::Root;
    }
    if path == "/.well-known/caldav" || path == "/.well-known/caldav/" {
        return ResourcePath::WellKnown;
    }
    // Reject paths with empty segments (`//`, `/calendars//cal/`).
    // Pre-fix the segment-filter swallowed them, so the request log
    // and per-resource caches couldn't tell `/calendars/u/cal/`
    // apart from `/calendars//u///cal//`. This is also defence-in-
    // depth against any future filesystem-touching code path.
    let trimmed = path.trim_end_matches('/');
    if trimmed.split('/').skip(1).any(str::is_empty) {
        return ResourcePath::Unknown;
    }
    // Percent-decode each segment so calendar / event ids that
    // round-trip through real clients carrying `%`-encoded
    // characters (Apple Calendar happily emits them) match the
    // fixture-declared id. Decode failures fall back to the raw
    // bytes so a deliberately-malformed segment still routes to
    // Unknown without panicking.
    let segments: Vec<String> = trimmed
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect();
    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
    // The `{user}` segment in `/principals/{user}/` and
    // `/calendars/{user}/...` names a declared account by id. Multi-
    // account fixtures hand each principal its own URL space; pre-fix
    // we only accepted the primary id, which left secondary
    // principals 404 even when the fixture declared them.
    match segs.as_slice() {
        ["principals", u] if fixture.account(u).is_some() => ResourcePath::Principal {
            user: (*u).to_string(),
        },
        ["calendars", u] if fixture.account(u).is_some() => ResourcePath::CalendarHome {
            user: (*u).to_string(),
        },
        // The scheduling outbox lives at `/calendars/{user}/outbox/`.
        // Match it before the generic calendar arm so a POST there
        // routes to the schedule-reply handler rather than being read
        // as a calendar named "outbox" (no fixture declares one).
        // Gated on the same fixture switch that advertises it. A
        // scheduling-less server must not merely stop ADVERTISING the
        // outbox while still honouring a POST to it - a consumer that
        // guessed the conventional URL would then succeed against a
        // server that reported no scheduling, and the fixture would be
        // staging a shape no real server has.
        ["calendars", u, "outbox"] if fixture.caldav.scheduling && fixture.account(u).is_some() => {
            ResourcePath::ScheduleOutbox
        }
        ["calendars", u, cal] if fixture.account(u).is_some() => ResourcePath::Calendar {
            user: (*u).to_string(),
            calendar_id: (*cal).to_string(),
        },
        ["calendars", u, cal, event] if fixture.account(u).is_some() => {
            let event_id = event.strip_suffix(".ics").unwrap_or(event).to_string();
            ResourcePath::Event {
                user: (*u).to_string(),
                calendar_id: (*cal).to_string(),
                event_id,
            }
        }
        _ => ResourcePath::Unknown,
    }
}

/// Decode percent-escapes (`%XX`) in a single URL path segment.
/// Slashes inside encoded form (`%2F`) decode to literal `/`,
/// which is the right answer for a single segment - the slash
/// split that produced this segment already happened. Malformed
/// escapes (`%X`, `%`, non-hex) pass through verbatim so a
/// deliberately-broken path still routes deterministically.
pub(crate) fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            // hi/lo are <= 0xF; the OR fits in u8.
            out.push(u8::try_from((hi << 4) | lo).expect("hex pair fits in u8"));
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| {
        // Non-UTF-8 percent-decoded bytes: fall back to the raw
        // input. A real client wouldn't send these for an
        // ASCII-id fixture; defensive only.
        String::from_utf8_lossy(e.as_bytes()).into_owned()
    })
}

/// PROPFIND on `/` (or `/.well-known/caldav`): return the
/// `current-user-principal` URL. Some clients ask for additional
/// properties on the root resource; we honour
/// `current-user-principal` and silently drop anything else (a
/// truly conformant server would emit them under a 404 propstat).
fn propfind_root(
    fixture: &crate::fixture::Fixture,
    auth_user: Option<&str>,
    body: &str,
) -> Response {
    let requested = xml::requested_props(body);
    // Multi-account fixtures want the bootstrap PROPFIND to surface
    // the authenticating principal, not the fixture-level primary -
    // otherwise a secondary account would discover the primary's
    // principal URL and import the primary's calendars. Fall back to
    // the primary id when no usable Basic Auth header is present so
    // single-account fixtures (which never send credentials in tests)
    // keep working.
    let primary_id = fixture.primary_account().id.clone();
    let user = auth_user.unwrap_or(&primary_id);
    let principal_url = format!("/principals/{user}/");
    let mut props = String::new();
    if requested.contains("current-user-principal") {
        props.push_str(&format!(
            "<D:current-user-principal><D:href>{}</D:href></D:current-user-principal>",
            xml::escape(&principal_url),
        ));
    }
    if requested.contains("principal-URL") {
        // Older clients ask for D:principal-URL alongside (or instead
        // of) current-user-principal. Same value.
        props.push_str(&format!(
            "<D:principal-URL><D:href>{}</D:href></D:principal-URL>",
            xml::escape(&principal_url),
        ));
    }
    let mut ms = Multistatus::new();
    ms.ok("/", &props);
    ms.respond()
}

/// PROPFIND on `/principals/{user}/`: return the
/// `calendar-home-set` URL.
fn propfind_principal(fixture: &crate::fixture::Fixture, user: &str, body: &str) -> Response {
    let requested = xml::requested_props(body);
    let home_url = format!("/calendars/{user}/");
    let mut props = String::new();
    if requested.contains("calendar-home-set") {
        props.push_str(&format!(
            "<C:calendar-home-set><D:href>{}</D:href></C:calendar-home-set>",
            xml::escape(&home_url),
        ));
    }
    if requested.contains("current-user-principal") {
        props.push_str(&format!(
            "<D:current-user-principal><D:href>/principals/{}/</D:href></D:current-user-principal>",
            xml::escape(user),
        ));
    }
    if requested.contains("displayname") {
        let account = fixture
            .account(user)
            .expect("principal account validated by parse_path");
        props.push_str(&format!(
            "<D:displayname>{}</D:displayname>",
            xml::escape(&account.name),
        ));
    }
    // RFC 6638 scheduling discovery gates the client RSVP capability.
    // `calendar-user-address-set` is the principal's own address (a
    // `mailto:` of `account.name` by the fixture convention). `schedule-outbox-URL`
    // points at the collection bifrost POSTs the iTIP REPLY to during an
    // RSVP.
    //
    // A client may DERIVE its RSVP capability from these rather than
    // hardcoding it (bifrost's `scheduling_available` requires both
    // non-empty), so what this block emits decides whether the
    // consumer reports RSVP as supported at all. `[caldav] scheduling
    // = false` omits both, which is how a fixture stages a plain
    // RFC 4791 store - the FALSE branch of that derivation, and the
    // case the derivation exists for. Omission is deliberate over
    // emitting an empty element: a 207 that carries the property with
    // no href is a half-answer real servers do not give, and it would
    // conflate "no scheduling" with "scheduling, address unknown".
    if fixture.caldav.scheduling {
        if requested.contains("calendar-user-address-set") {
            props.push_str(&format!(
                "<C:calendar-user-address-set><D:href>mailto:{}</D:href></C:calendar-user-address-set>",
                xml::escape(&principal_email(fixture, user)),
            ));
        }
        if requested.contains("schedule-outbox-URL") {
            props.push_str(&format!(
                "<C:schedule-outbox-URL><D:href>/calendars/{user}/outbox/</D:href></C:schedule-outbox-URL>",
            ));
        }
    }
    let mut ms = Multistatus::new();
    ms.ok(&format!("/principals/{}/", segment(user)), &props);
    ms.respond()
}

/// The principal's own email address for `calendar-user-address-set`.
/// The fixture convention is that `account.name` is the account's
/// email (the Graph `mail` projection derives from it too); fall back
/// to a deterministic `<id>@saehrimnir.test` when the account is
/// unknown or its name is not email-shaped.
fn principal_email(fixture: &crate::fixture::Fixture, user: &str) -> String {
    match fixture.account(user) {
        Some(a) if a.name.contains('@') => a.name.clone(),
        _ => format!("{user}@saehrimnir.test"),
    }
}

/// PROPFIND on `/calendars/{user}/`. Depth=0 returns just the home
/// collection; Depth=1 lists every calendar plus the home. The
/// listing is account-scoped to `user`'s principal so a multi-account
/// fixture's secondary principal does not surface the primary's
/// calendars (or vice versa).
fn propfind_calendar_home(
    fixture: &crate::fixture::Fixture,
    user: &str,
    body: &str,
    depth: u8,
) -> Response {
    let requested = xml::requested_props(body);
    let mut ms = Multistatus::new();
    ms.ok(
        &format!("/calendars/{}/", segment(user)),
        &home_collection_props(&requested),
    );
    if depth >= 1 {
        for cal in fixture.calendars_for(user) {
            ms.ok(
                &calendar_href(user, &cal.id),
                &calendar_props(fixture, cal, &requested),
            );
        }
    }
    ms.respond()
}

/// PROPFIND on `/calendars/{user}/{cal}/`. Depth=0 returns just
/// the calendar's own props; Depth=1 also lists each event resource.
/// The calendar must belong to the `{user}` principal - a request
/// for another account's calendar through this principal's URL
/// returns 404 so principals stay isolated.
fn propfind_calendar(
    fixture: &crate::fixture::Fixture,
    user: &str,
    calendar_id: &str,
    body: &str,
    depth: u8,
) -> Response {
    let requested = xml::requested_props(body);
    let cal = match fixture.calendars_for(user).find(|c| c.id == calendar_id) {
        Some(c) => c,
        None => return not_found(&format!("/calendars/{user}/{calendar_id}/")),
    };
    let mut ms = Multistatus::new();
    ms.ok(
        &calendar_href(user, calendar_id),
        &calendar_props(fixture, cal, &requested),
    );
    if depth >= 1 {
        for ev in calendar_events(fixture, user, calendar_id) {
            ms.ok(
                &event_href(user, calendar_id, &ev.id),
                &event_resource_props(fixture, ev, &requested),
            );
        }
    }
    ms.respond()
}

/// The events served as members of `{user}`'s calendar `calendar_id`.
/// Scoped by owner as well as calendar id: a deleted calendar keeps its
/// events (a later MKCALENDAR restores them), and the owner is what
/// keeps those retained events out of a same-named collection under
/// another principal.
fn calendar_events<'a>(
    fixture: &'a crate::fixture::Fixture,
    user: &'a str,
    calendar_id: &'a str,
) -> impl Iterator<Item = &'a crate::fixture::Event> + use<'a> {
    fixture
        .events
        .iter()
        .filter(move |e| e.calendar_id == calendar_id && e.account_id == user)
}

/// Percent-encode one URL path segment: everything outside RFC 3986
/// `unreserved` is escaped, so an id carrying `/`, `%`, `?` or `#`
/// round-trips through a client's href resolution to the same resource
/// (`parse_path` decodes each segment).
pub(crate) fn segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Href of `{user}`'s calendar collection. Every emitted calendar href
/// goes through here.
fn calendar_href(user: &str, calendar_id: &str) -> String {
    format!("/calendars/{}/{}/", segment(user), segment(calendar_id))
}

/// Href of an event resource. Every emitted event href goes through
/// here, so listing, query and sync name a resource identically.
fn event_href(user: &str, calendar_id: &str, event_id: &str) -> String {
    format!(
        "/calendars/{}/{}/{}.ics",
        segment(user),
        segment(calendar_id),
        segment(event_id)
    )
}

/// PROPFIND on a single event resource. Used rarely; ratatoskr
/// prefers `REPORT calendar-multiget` for the bulk fetch path. The
/// event's calendar must belong to `{user}` - a cross-account lookup
/// through this principal's URL 404s.
fn propfind_event(
    fixture: &crate::fixture::Fixture,
    user: &str,
    calendar_id: &str,
    event_id: &str,
    body: &str,
) -> Response {
    let requested = xml::requested_props(body);
    let calendar_in_account = fixture.calendars_for(user).any(|c| c.id == calendar_id);
    if !calendar_in_account {
        return not_found(&format!("/calendars/{user}/{calendar_id}/{event_id}.ics"));
    }
    let href = event_href(user, calendar_id, event_id);
    let Some(ev) = calendar_events(fixture, user, calendar_id).find(|e| e.id == event_id) else {
        return not_found(&href);
    };
    let mut ms = Multistatus::new();
    ms.ok(&href, &event_resource_props(fixture, ev, &requested));
    ms.respond()
}

// ── Property serialisation helpers ──────────────────────────────────

/// Properties for the calendar-home collection itself.
fn home_collection_props(requested: &std::collections::HashSet<String>) -> String {
    let mut props = String::new();
    if requested.contains("resourcetype") {
        props.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
    }
    if requested.contains("displayname") {
        props.push_str("<D:displayname>Calendars</D:displayname>");
    }
    props
}

/// The `current-user-privilege-set` a calendar role projects. bifrost
/// reads `write` in it as its event-write capability, and every event
/// write the set withholds is refused `need-privileges`. A reader keeps
/// `read`; a free/busy reader holds only `C:read-free-busy` in the set,
/// though reads are not gated by role (the role simulates write
/// capability, not free/busy isolation).
fn privilege_set(role: crate::fixture::CalendarRole) -> &'static str {
    use crate::fixture::CalendarRole;
    match role {
        CalendarRole::Owner | CalendarRole::Writer => {
            "<D:current-user-privilege-set>\
                <D:privilege><D:read/></D:privilege>\
                <D:privilege><D:write/></D:privilege>\
                <D:privilege><D:write-properties/></D:privilege>\
                <D:privilege><D:write-content/></D:privilege>\
                <D:privilege><D:read-current-user-privilege-set/></D:privilege>\
            </D:current-user-privilege-set>"
        }
        CalendarRole::Reader => {
            "<D:current-user-privilege-set>\
                <D:privilege><D:read/></D:privilege>\
                <D:privilege><D:read-current-user-privilege-set/></D:privilege>\
            </D:current-user-privilege-set>"
        }
        CalendarRole::FreeBusyReader => {
            "<D:current-user-privilege-set>\
                <D:privilege><C:read-free-busy/></D:privilege>\
            </D:current-user-privilege-set>"
        }
    }
}

/// Properties for a calendar collection. Includes the Apple
/// `calendar-color`, the CalendarServer `getctag`, the role's
/// `current-user-privilege-set` (`privilege_set`) and a
/// MKCALENDAR-submitted `calendar-timezone`.
fn calendar_props(
    fixture: &crate::fixture::Fixture,
    cal: &crate::fixture::Calendar,
    requested: &std::collections::HashSet<String>,
) -> String {
    let mut props = String::new();
    if requested.contains("resourcetype") {
        props.push_str("<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>");
    }
    if requested.contains("displayname") {
        props.push_str(&format!(
            "<D:displayname>{}</D:displayname>",
            xml::escape(&cal.name),
        ));
    }
    if requested.contains("getctag") {
        props.push_str(&format!(
            "<CS:getctag>{}</CS:getctag>",
            xml::escape(&calendar_ctag(fixture, &cal.id)),
        ));
    }
    if let Some(color) = &cal.color
        && requested.contains("calendar-color")
    {
        props.push_str(&format!(
            "<IC:calendar-color>{}</IC:calendar-color>",
            xml::escape(color),
        ));
    }
    if requested.contains("current-user-privilege-set") {
        props.push_str(privilege_set(cal.access_role));
    }
    // RFC 4791 5.2.2: served only as a MKCALENDAR submitted it (the
    // fixture zone of an authored calendar is a server default, not this
    // property; the mock synthesizes no VTIMEZONE).
    if let Some(tz) = &cal.caldav_timezone
        && requested.contains("calendar-timezone")
    {
        props.push_str(&format!(
            "<C:calendar-timezone>{}</C:calendar-timezone>",
            xml::escape(tz),
        ));
    }
    if requested.contains("supported-calendar-component-set") {
        props.push_str(
            "<C:supported-calendar-component-set>\
                <C:comp name=\"VEVENT\"/>\
            </C:supported-calendar-component-set>",
        );
    }
    // RFC 6578. A `caldav_empty_report` calendar stages the consumer's
    // empty-pull deletion guard, which lives on the tokenless snapshot
    // path; a token would move the consumer onto deltas seeded from that
    // deliberately empty listing. So such a calendar advertises neither
    // the token nor the report.
    if !cal.caldav_empty_report && requested.contains("sync-token") {
        props.push_str(&format!(
            "<D:sync-token>{}</D:sync-token>",
            xml::escape(&sync::current_token(fixture, cal)),
        ));
    }
    if requested.contains("supported-report-set") {
        props.push_str("<D:supported-report-set>");
        let sync_report = (!cal.caldav_empty_report).then_some("<D:sync-collection/>");
        for report in ["<C:calendar-multiget/>", "<C:calendar-query/>"]
            .into_iter()
            .chain(sync_report)
        {
            props.push_str(&format!(
                "<D:supported-report><D:report>{report}</D:report></D:supported-report>"
            ));
        }
        props.push_str("</D:supported-report-set>");
    }
    props
}

/// Properties for a VEVENT resource. Used by PROPFIND Depth=1 on a
/// calendar collection (the inner event listing) and by direct
/// PROPFIND on an event URL.
fn event_resource_props(
    fixture: &crate::fixture::Fixture,
    ev: &crate::fixture::Event,
    requested: &std::collections::HashSet<String>,
) -> String {
    let mut props = String::new();
    if requested.contains("resourcetype") {
        // Resources (as opposed to collections) emit an empty
        // `<D:resourcetype/>`. Ratatoskr's parser distinguishes
        // collections from resources by the presence of children
        // here.
        props.push_str("<D:resourcetype/>");
    }
    if requested.contains("getetag") {
        props.push_str(&format!(
            "<D:getetag>{}</D:getetag>",
            xml::escape(&event_etag(fixture, &ev.id)),
        ));
    }
    if requested.contains("getcontenttype") {
        props.push_str("<D:getcontenttype>text/calendar; component=vevent</D:getcontenttype>");
    }
    props
}

/// A 207 Multi-Status body written row by row into one buffer. Three
/// row shapes: properties found (a 200 propstat, plus a 404 propstat
/// naming requested properties the resource does not have), and a
/// status-only row (a multiget href that names nothing, a sync-collection
/// member that is gone). Hrefs are XML-escaped here; callers pass them
/// already percent-encoded.
pub(crate) struct Multistatus {
    out: String,
}

impl Multistatus {
    fn new() -> Self {
        let mut out = String::new();
        out.push_str(r#"<?xml version="1.0" encoding="utf-8"?>"#);
        out.push('\n');
        out.push_str(
            r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:CS="http://calendarserver.org/ns/" xmlns:IC="http://apple.com/ns/ical/">"#,
        );
        Self { out }
    }

    fn ok(&mut self, href: &str, props: &str) {
        self.props(href, props, "");
    }

    fn props(&mut self, href: &str, found: &str, missing: &str) {
        self.out.push_str("<D:response><D:href>");
        self.out.push_str(&xml::escape(href));
        self.out.push_str("</D:href><D:propstat><D:prop>");
        self.out.push_str(found);
        self.out
            .push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
        if !missing.is_empty() {
            self.out.push_str("<D:propstat><D:prop>");
            self.out.push_str(missing);
            self.out
                .push_str("</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>");
        }
        self.out.push_str("</D:response>");
    }

    fn status(&mut self, href: &str, status: &str) {
        self.out.push_str("<D:response><D:href>");
        self.out.push_str(&xml::escape(href));
        self.out.push_str("</D:href><D:status>");
        self.out.push_str(status);
        self.out.push_str("</D:status></D:response>");
    }

    /// Close the envelope after a trailing document-level element (the
    /// sync-collection `<D:sync-token>`).
    fn respond_with(mut self, trailer: &str) -> Response {
        self.out.push_str(trailer);
        self.respond()
    }

    fn respond(mut self) -> Response {
        self.out.push_str("</D:multistatus>");
        multistatus(self.out)
    }
}

/// A DAV precondition / postcondition error body (RFC 4918 16):
/// `<D:error>` around one condition element, e.g.
/// `<D:valid-sync-token/>` or `<C:supported-collation/>`.
pub(crate) fn dav_error(status: StatusCode, condition: &str) -> Response {
    Response::builder()
        .status(status)
        .header(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )
        .body(Body::from(format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<D:error xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">{condition}</D:error>"#
        )))
        .expect("static DAV error response builds")
}

/// 403 `DAV:need-privileges` (RFC 3744 7.1.1) naming the resource and
/// the privilege the account's calendar role lacks. Judged under the
/// write guard after the target resolves and before the preconditions,
/// which RFC 9110 13.2.1 evaluates only for a request that would
/// otherwise succeed.
fn need_privileges(href: &str, privilege: &str) -> Response {
    dav_error(
        StatusCode::FORBIDDEN,
        &format!(
            "<D:need-privileges><D:resource><D:href>{}</D:href>\
             <D:privilege><D:{privilege}/></D:privilege></D:resource></D:need-privileges>",
            xml::escape(href),
        ),
    )
}

/// What an event write does to the resource tree, which decides the
/// privilege a refusal names (RFC 3744 3.3 / 3.9 / 3.10): changing an
/// existing event's content is `write-content` on the event; adding a
/// member (a PUT create, a MOVE's destination) is `bind` on its
/// calendar; removing one (a DELETE, a MOVE's source) is `unbind` on its
/// calendar.
#[derive(Clone, Copy)]
enum EventWrite {
    Content,
    Bind,
    Unbind,
}

/// `need_privileges` for an event write in a calendar the role does not
/// let the account write (`CalendarRole::can_write_events`, the one rule
/// the privilege set projects; the set withholds all three privileges
/// together).
#[allow(clippy::result_large_err)]
fn require_event_write(
    fixture: &crate::fixture::Fixture,
    user: &str,
    calendar_id: &str,
    event_path: &str,
    write: EventWrite,
) -> Result<(), Response> {
    if fixture.calendar_writes_events(user, calendar_id) {
        return Ok(());
    }
    Err(match write {
        EventWrite::Content => need_privileges(event_path, "write-content"),
        EventWrite::Bind => need_privileges(&calendar_href(user, calendar_id), "bind"),
        EventWrite::Unbind => need_privileges(&calendar_href(user, calendar_id), "unbind"),
    })
}

/// Deterministic CTag for a calendar: `Fixture::dav_collection_tag`
/// over the calendar's own lifecycle and every event placed in it at
/// either end of a transition. Scoped per calendar, so an unrelated
/// mailbox change does not make a client re-walk every calendar, and
/// read from the durable touch maps rather than the bounded change-log
/// ring, so it never falls back to its load-time value after eviction.
fn calendar_ctag(fixture: &crate::fixture::Fixture, calendar_id: &str) -> String {
    let account = fixture
        .calendars
        .iter()
        .find(|c| c.id == calendar_id)
        .map_or("", |c| c.account_id.as_str());
    fixture.dav_collection_tag(
        account,
        crate::fixture::RecordKind::Calendar,
        crate::fixture::RecordKind::Event,
        calendar_id,
    )
}

/// Deterministic strong ETag for an event: `Fixture::dav_record_tag`,
/// which moves on every transition that touches the event (through any
/// protocol) and survives change-log eviction. bifrost only checks
/// byte equality, so the format is free to evolve.
fn event_etag(fixture: &crate::fixture::Fixture, event_id: &str) -> String {
    let account = fixture
        .events
        .iter()
        .find(|e| e.id == event_id)
        .and_then(|e| fixture.calendars.iter().find(|c| c.id == e.calendar_id))
        .map_or("", |c| c.account_id.as_str());
    let tag = fixture.dav_record_tag(account, crate::fixture::RecordKind::Event, event_id);
    format!("\"{tag}\"")
}

fn handle_report(state: &AppState, path: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Parsed strictly, and dispatched on the expanded name of the actual
    // root: a REPORT is told apart by its root element, not by whether
    // some element of that name appears anywhere in the body.
    let root = match xml::parse_tree(body_str) {
        Ok(root) => root,
        Err(e) => return bad_request(&format!("REPORT body: {e}")),
    };
    // One read guard for the whole report: membership, change walk and
    // the token it hands back all describe one fixture state.
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    let (user, calendar_id) = match parse_path(&fixture, path) {
        ResourcePath::Calendar { user, calendar_id } => (user, calendar_id),
        // REPORT on the home collection (cross-calendar queries) is not
        // modelled.
        _ => return not_found(path),
    };
    let Some(cal) = fixture.calendars_for(&user).find(|c| c.id == calendar_id) else {
        return not_found(path);
    };
    if root.is(xml::CALDAV, "calendar-multiget") {
        return report_multiget(&fixture, &user, &calendar_id, &root);
    }
    if root.is(xml::CALDAV, "calendar-query") {
        return query::report(&fixture, &user, cal, &root);
    }
    if root.is(xml::DAV, "sync-collection") {
        return sync::report(&fixture, &user, cal, &root, headers);
    }
    dav_error(StatusCode::FORBIDDEN, "<D:supported-report/>")
}

/// Which properties a REPORT's `<D:prop>` asked for, among the three a
/// calendar member serves. Anything else requested is collected into
/// `missing` for the 404 propstat, echoed under its own namespace.
pub(crate) struct ReportProps {
    pub etag: bool,
    pub content_type: bool,
    pub data: bool,
    pub missing: String,
}

impl ReportProps {
    /// Read the root's `<D:prop>`; `None` when the body names none,
    /// `Err` when it names two.
    pub(crate) fn from_root(root: &xml::Element) -> Result<Option<Self>, String> {
        let Some(prop) = root.sole_child(xml::DAV, "prop")? else {
            return Ok(None);
        };
        let mut out = Self {
            etag: false,
            content_type: false,
            data: false,
            missing: String::new(),
        };
        for p in &prop.children {
            if p.is(xml::DAV, "getetag") {
                out.etag = true;
            } else if p.is(xml::DAV, "getcontenttype") {
                out.content_type = true;
            } else if p.is(xml::CALDAV, "calendar-data") {
                out.data = true;
            } else {
                out.missing.push_str(&format!(
                    r#"<{} xmlns="{}"/>"#,
                    p.local,
                    xml::escape(p.ns.as_deref().unwrap_or("")),
                ));
            }
        }
        Ok(Some(out))
    }

    /// The legacy shape for a REPORT body with no `<D:prop>`: the etag
    /// and the iCalendar body.
    pub(crate) fn etag_and_data() -> Self {
        Self {
            etag: true,
            content_type: false,
            data: true,
            missing: String::new(),
        }
    }

    /// Write `ev`'s row: the requested properties it has, and a 404
    /// propstat for the ones no member has.
    pub(crate) fn write_row(
        &self,
        ms: &mut Multistatus,
        fixture: &crate::fixture::Fixture,
        href: &str,
        ev: &crate::fixture::Event,
    ) {
        let mut found = String::new();
        if self.etag {
            found.push_str(&format!(
                "<D:getetag>{}</D:getetag>",
                xml::escape(&event_etag(fixture, &ev.id))
            ));
        }
        if self.content_type {
            found.push_str("<D:getcontenttype>text/calendar; component=vevent</D:getcontenttype>");
        }
        if self.data {
            found.push_str(&format!(
                "<C:calendar-data>{}</C:calendar-data>",
                xml::escape(&event_body(ev))
            ));
        }
        ms.props(href, &found, &self.missing);
    }
}

/// `calendar-multiget`: the root's `<D:href>` children name the
/// resources wanted. One `<response>` per href, echoing the href as
/// sent; an href naming no member of this calendar gets a status-only
/// 404 so the client can prune its copy.
fn report_multiget(
    fixture: &crate::fixture::Fixture,
    user: &str,
    calendar_id: &str,
    root: &xml::Element,
) -> Response {
    let props = match ReportProps::from_root(root) {
        Ok(p) => p.unwrap_or_else(ReportProps::etag_and_data),
        Err(msg) => return bad_request(&format!("calendar-multiget: {msg}")),
    };
    let mut ms = Multistatus::new();
    for href in root.children_named(xml::DAV, "href") {
        let href = match href.pcdata() {
            Ok(text) => text.trim(),
            Err(msg) => return bad_request(&format!("calendar-multiget: {msg}")),
        };
        // bifrost may send resolved absolute-URI hrefs; match on the path.
        let event = match parse_path(fixture, xml::href_path(href)) {
            ResourcePath::Event {
                user: u,
                calendar_id: c,
                event_id,
            } if u == user && c == calendar_id => {
                calendar_events(fixture, user, calendar_id).find(|e| e.id == event_id)
            }
            _ => None,
        };
        match event {
            Some(ev) => props.write_row(&mut ms, fixture, href, ev),
            None => ms.status(href, "HTTP/1.1 404 Not Found"),
        }
    }
    ms.respond()
}

/// The iCalendar body a CalDAV read serves for `ev`: the fixture's
/// verbatim `raw_ical` override when present (a multi-VEVENT resource,
/// or a deliberately malformed body staging a per-resource parse
/// failure), otherwise the structured projection through
/// `ical::event_to_ical`.
fn event_body(ev: &crate::fixture::Event) -> String {
    ev.raw_ical
        .clone()
        .unwrap_or_else(|| ical::event_to_ical(ev))
}

fn handle_get(state: &AppState, path: &str) -> Response {
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    match parse_path(&fixture, path) {
        // The calendar must be listed: a deleted calendar's retained
        // events are not resources until MKCALENDAR restores it.
        ResourcePath::Event {
            user,
            calendar_id,
            event_id,
        } if fixture.calendars_for(&user).any(|c| c.id == calendar_id) => {
            match calendar_events(&fixture, &user, &calendar_id).find(|e| e.id == event_id) {
                Some(ev) => {
                    let body = event_body(ev);
                    let etag = event_etag(&fixture, &ev.id);
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(
                            axum::http::header::CONTENT_TYPE,
                            HeaderValue::from_static("text/calendar; charset=utf-8"),
                        )
                        .header("ETag", etag)
                        .body(Body::from(body))
                        .expect("static GET response builds")
                }
                None => not_found(path),
            }
        }
        _ => not_found(path),
    }
}

fn handle_put(state: &AppState, path: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let if_match_field = etag::if_match_field(headers);
    let if_match = if_match_field.as_deref();
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    // Read-only resolution first so we can early-return without
    // taking the write guard. The fixture image stays read-locked
    // for the duration of the parse + validate; we drop it before
    // re-acquiring as a write.
    let (user, calendar_id, event_id, parsed, detached) = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        let (user, cal, event_id) = match parse_path(&fixture, path) {
            ResourcePath::Event {
                user,
                calendar_id,
                event_id,
            } => (user, calendar_id, event_id),
            _ => return not_found(path),
        };
        if !fixture.calendars_for(&user).any(|c| c.id == cal) {
            return not_found(path);
        }
        // `{id}_YYYYMMDD` / `{id}_YYYYMMDDTHHMMSSZ` names an occurrence
        // of the series `{id}` on the Google and Graph listeners
        // (`recurrence::instance_id`); a stored record of that name would
        // let a stale occurrence id address it.
        if crate::recurrence::is_reserved_instance_id(&event_id) {
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::from(format!(
                    "resource name {event_id:?} is reserved for recurrence instance ids"
                )))
                .expect("static PUT refusal builds");
        }
        let (parsed, detached) = match ical::parse_resource(body_str) {
            Ok(p) => p,
            Err(msg) => return bad_request(&format!("PUT body: {msg}")),
        };
        if let Err(msg) = crate::recurrence::check_series(
            parsed.recurrence_rule.as_deref(),
            parsed.start,
            parsed.is_all_day,
            &parsed.recurrence_exdates,
        ) {
            return bad_request(&format!("PUT body: {msg}"));
        }
        // The URL identifies the resource; the body's UID must
        // either be absent (caller expects us to use the URL id) or
        // match the URL's id exactly. A mismatch would orphan the
        // URL ↔ id mapping (we'd create / update an event whose id
        // is the body's UID, leaving the URL pointing at nothing or
        // at a different event entirely).
        if let Some(body_uid) = parsed.uid.as_deref()
            && body_uid != event_id
        {
            return bad_request(&format!(
                "PUT body UID {body_uid:?} does not match URL event id {event_id:?}"
            ));
        }
        (user, cal, event_id, parsed, detached)
    };

    // Now acquire write. Re-validate the calendar (it might have
    // been destroyed between the read and write guard) and
    // honour If-Match against the current event ETag (or the
    // wildcard `*` against existence). Calendar must still belong
    // to `user`'s principal after any concurrent mutation.
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    if !fixture.calendars_for(&user).any(|c| c.id == calendar_id) {
        return not_found(path);
    }
    let existing_idx = fixture
        .events
        .iter()
        .position(|e| e.id == event_id && e.calendar_id == calendar_id);
    // Checked under the write guard, and before the preconditions:
    // RFC 9110 13.2.1 evaluates them only when the request would
    // otherwise succeed, and this one would not.
    if existing_idx.is_none() && fixture.events.iter().any(|e| e.id == event_id) {
        return id_live_elsewhere(&event_id);
    }
    let write = if existing_idx.is_some() {
        EventWrite::Content
    } else {
        EventWrite::Bind
    };
    if let Err(r) = require_event_write(&fixture, &user, &calendar_id, path, write) {
        return r;
    }
    if let Some(im) = if_match {
        let current = existing_idx.map(|i| event_etag(&fixture, &fixture.events[i].id));
        match if_match_matches(im, current.as_deref()) {
            IfMatchOutcome::Match => {}
            IfMatchOutcome::WildcardNoResource => {
                return precondition_failed("If-Match: * but event does not exist");
            }
            IfMatchOutcome::NoMatch => {
                return precondition_failed("If-Match did not match the current ETag");
            }
        }
    }
    // `If-None-Match: *` is create-only (RFC 9110 13.1.2); bifrost's
    // event create sends it.
    if if_none_match == Some("*") && existing_idx.is_some() {
        return precondition_failed("If-None-Match: * but event exists");
    }

    // Build the new Event from the parsed VEVENT. Preserve any
    // calendar-id-shaped value the client sent under UID, but fall
    // back to the path's event_id so a malformed body still routes
    // to the URL.
    let id = parsed.uid.unwrap_or_else(|| event_id.clone());
    // Derive the event's account from the principal that owns the
    // URL. The calendar exists in this principal's space (we already
    // checked `calendars_for(&user)` above), so `user` is the
    // authoritative source.
    let mut new_event = crate::fixture::Event {
        id: id.clone(),
        account_id: user.clone(),
        calendar_id: calendar_id.clone(),
        subject: parsed.summary.unwrap_or_default(),
        body_preview: None,
        body_text: parsed.description,
        start: parsed.start,
        end: parsed.end,
        location: parsed.location,
        organizer: parsed.organizer,
        attendees: parsed.attendees,
        is_all_day: parsed.is_all_day,
        recurrence_rule: parsed.recurrence_rule,
        recurrence_exdates: parsed.recurrence_exdates,
        time_zone: parsed.time_zone,
        // A DURATION stays a duration and a gap DTSTART keeps its
        // written clock, so occurrences follow what was written.
        duration: parsed.duration,
        start_spelling: parsed.start_spelling,
        end_spelling: parsed.end_spelling,
        written_start: parsed.written_start,
        reminders: parsed.reminders,
        raw_ical: None,
        overrides: Default::default(),
    };
    if let Err(msg) = ical::apply_detached(
        &mut new_event,
        existing_idx.map(|idx| &fixture.events[idx]),
        detached,
    ) {
        return bad_request(&format!("PUT body: {msg}"));
    }
    // RFC 4791 5.3.4: a strong ETag in the PUT response promises that a
    // GET serves the octets just written. The mock stores the parsed
    // record and serves its own projection, so the tag is returned only
    // when that projection IS the request body, byte for byte; otherwise
    // the client must GET (or PROPFIND) for the validator.
    let stored_verbatim = ical::event_to_ical(&new_event) == body_str;
    let was_create = existing_idx.is_none();
    fixture.mutate(|f| match existing_idx {
        Some(idx) => {
            f.events[idx] = new_event.clone();
            crate::fixture::MutationDiff {
                event_updated: vec![id.clone()],
                ..Default::default()
            }
        }
        None => {
            f.events.push(new_event.clone());
            crate::fixture::MutationDiff {
                event_created: vec![id.clone()],
                ..Default::default()
            }
        }
    });
    let status = if was_create {
        StatusCode::CREATED
    } else {
        StatusCode::NO_CONTENT
    };
    let mut response = Response::builder().status(status);
    if stored_verbatim {
        response = response.header("ETag", event_etag(&fixture, &id));
    }
    response
        .body(Body::empty())
        .expect("static PUT response builds")
}

fn handle_delete(state: &AppState, path: &str, headers: &HeaderMap) -> Response {
    let if_match_field = etag::if_match_field(headers);
    let if_match = if_match_field.as_deref();
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let (user, calendar_id, event_id) = match parse_path(&fixture, path) {
        ResourcePath::Event {
            user,
            calendar_id,
            event_id,
        } => (user, calendar_id, event_id),
        // DELETE on a calendar-collection path (RFC 4791 permits it):
        // unlist the calendar so a later discovery PROPFIND on the
        // calendar-home-set no longer enumerates it - the "hide the
        // stale calendar" instrument. Symmetric with MKCALENDAR, which
        // restores it. Events under the calendar are left intact so a
        // later MKCALENDAR restore surfaces them again.
        ResourcePath::Calendar { user, calendar_id } => {
            return delete_calendar(&mut fixture, path, &user, &calendar_id);
        }
        _ => return not_found(path),
    };
    // Cross-account lookups under this principal's URL 404.
    if !fixture.calendars_for(&user).any(|c| c.id == calendar_id) {
        return not_found(path);
    }
    let idx = fixture
        .events
        .iter()
        .position(|e| e.id == event_id && e.calendar_id == calendar_id);
    let Some(idx) = idx else {
        return not_found(path);
    };
    if let Err(r) = require_event_write(&fixture, &user, &calendar_id, path, EventWrite::Unbind) {
        return r;
    }
    if let Some(im) = if_match {
        let current = event_etag(&fixture, &fixture.events[idx].id);
        match if_match_matches(im, Some(&current)) {
            IfMatchOutcome::Match => {}
            // DELETE only fires after `idx` resolved, so the
            // wildcard branch can't take WildcardNoResource here -
            // but we still funnel through the same helper to keep
            // the parsing centralised.
            IfMatchOutcome::WildcardNoResource | IfMatchOutcome::NoMatch => {
                return precondition_failed("If-Match did not match the current ETag");
            }
        }
    }
    let id = fixture.events[idx].id.clone();
    let parent = fixture.events[idx].calendar_id.clone();
    fixture.mutate(|f| {
        f.events.remove(idx);
        crate::fixture::MutationDiff {
            event_destroyed: vec![id.clone()],
            event_destroyed_parents: vec![parent.clone()],
            ..Default::default()
        }
    });
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .expect("static DELETE response builds")
}

/// Remove a calendar collection from the fixture for the resolved
/// principal. Mirrors the account-scoping of the event delete: a
/// cross-principal reference (the calendar exists but under a
/// different account) 404s, and an unknown calendar 404s. On success
/// it records a `calendar_destroyed` transition so the same
/// `Fixture::mutate` change-log that MKCALENDAR / event mutations feed
/// lights up - Graph `/v1.0/me/calendars` (a live read) stops listing
/// the calendar and JMAP `Calendar/changes` walks the destroy.
///
/// If-Match is not honoured on the collection: calendar collections
/// carry a CTag, not an ETag, and the only existing collection-aware
/// verb (MKCALENDAR) takes no precondition either, so a plain DELETE
/// keeps parity. Returns 204 on success.
fn delete_calendar(
    fixture: &mut crate::fixture::Fixture,
    path: &str,
    user: &str,
    calendar_id: &str,
) -> Response {
    // Cross-account lookups under this principal's URL 404, matching
    // the event delete's isolation guarantee.
    if !fixture.calendars_for(user).any(|c| c.id == calendar_id) {
        return not_found(path);
    }
    let Some(idx) = fixture.calendars.iter().position(|c| c.id == calendar_id) else {
        return not_found(path);
    };
    // Deleting the collection is the owner's alone
    // (`CalendarRole::can_delete_calendar`, JMAP `mayDelete`); a writer
    // may change events but not remove the calendar. Removing a member of
    // the calendar home is `unbind` on the home (RFC 3744 3.10).
    if !fixture.calendars[idx].access_role.can_delete_calendar() {
        return need_privileges(&format!("/calendars/{user}/"), "unbind");
    }
    // Capture the owning account before removal. The change-log split
    // resolves a destroyed calendar's account from the parallel
    // `calendar_destroyed_accounts` vector (the calendar is gone from
    // the fixture by split time, so a live lookup would miss it).
    let account_id = fixture.calendars[idx].account_id.clone();
    let cal_id = calendar_id.to_string();
    fixture.mutate(|f| {
        f.calendars.remove(idx);
        crate::fixture::MutationDiff {
            calendar_destroyed: vec![cal_id.clone()],
            calendar_destroyed_accounts: vec![account_id.clone()],
            ..Default::default()
        }
    });
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .expect("static calendar DELETE response builds")
}

/// POST dispatch. The only POST target v0 models is the RFC 6638
/// scheduling outbox (`/calendars/{user}/outbox/`), where bifrost
/// submits an iTIP REPLY during an RSVP.
fn handle_post(
    state: &AppState,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    connection_id: Option<u64>,
) -> Response {
    let is_outbox = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        matches!(parse_path(&fixture, path), ResourcePath::ScheduleOutbox)
    };
    if is_outbox {
        return handle_schedule_outbox(state, path, headers, body, connection_id);
    }
    not_found(path)
}

/// Accept an iTIP REPLY POSTed to the scheduling outbox. bifrost's
/// CalDAV RSVP posts a `text/calendar` REPLY here carrying `Originator`
/// (the replying user) and `Recipient` (the organizer) headers, and
/// checks the HTTP status only - no schedule-response XML, no inbox, no
/// free-busy. v0 records the reply (headers + iTIP body) in the request
/// log for observability and returns a bare 200. The durable
/// participation-status change lands via the follow-up PUT, not here.
fn handle_schedule_outbox(
    state: &AppState,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    connection_id: Option<u64>,
) -> Response {
    let header_str = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let itip = std::str::from_utf8(body).unwrap_or("");
    state.shared.request_log.record_with_conn(
        "caldav",
        format!("POST {path}"),
        json!({
            "schedule_reply": true,
            "originator": header_str("originator"),
            "recipient": header_str("recipient"),
            "itip": itip,
        }),
        connection_id,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )
        .body(Body::empty())
        .expect("static schedule-outbox response builds")
}

fn precondition_failed(msg: &str) -> Response {
    (StatusCode::PRECONDITION_FAILED, msg.to_string()).into_response()
}

/// `OPTIONS *` and `OPTIONS /` advertise the verbs we support plus
/// the DAV class headers ratatoskr's client checks during
/// discovery. v0 advertises class 1 (WebDAV) plus
/// `calendar-access` (RFC 4791); ACLs and free-busy are out of
/// scope.
fn handle_options() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("DAV", "1, calendar-access")
        .header("Allow", ALLOW)
        .body(Body::empty())
        .expect("static OPTIONS response builds")
}

/// `MKCALENDAR` on `/calendars/{user}/{cal}/`. Parses the optional
/// `<D:set><D:prop>...</D:prop></D:set>` block for `displayname` and
/// Apple `calendar-color`, then creates a new fixture `Calendar`
/// bound to the principal's account. Records a `calendar_created`
/// transition so Graph `/v1.0/me/calendars` (which reads live
/// state) and JMAP `Calendar/changes` (which walks the delta) both
/// observe the new calendar.
///
/// RFC 4791 §5.3.1 wire shape:
/// - 201 Created on success
/// - 405 Method Not Allowed if the URL already exists
/// - 409 Conflict for unknown intermediate collections (we 404
///   instead since the URL space is fixed by the principal)
fn handle_mkcalendar(state: &AppState, path: &str, body: &[u8]) -> Response {
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (user, calendar_id) = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        match parse_path(&fixture, path) {
            ResourcePath::Calendar { user, calendar_id } => (user, calendar_id),
            _ => return not_found(path),
        }
    };

    let display_name =
        xml::text_value(body_str, "displayname").unwrap_or_else(|| calendar_id.clone());
    let color = xml::text_value(body_str, "calendar-color");
    // RFC 4791 5.3.1: a `calendar-timezone` that is not a usable
    // definition fails the whole MKCALENDAR (`valid-calendar-data`).
    // Its TZID must name an IANA zone in the bundled tzdb, which is what
    // every read then computes with; the submitted text is kept to serve
    // back as the property.
    let caldav_timezone = match mkcalendar_timezone(body_str) {
        Ok(tz) => tz,
        Err(r) => return r,
    };
    let time_zone = match caldav_timezone.as_deref() {
        None => None,
        Some(text) => match query::vtimezone_zone(text).filter(|(tzid, _)| {
            crate::timeutil::resolve_zone(tzid, crate::timeutil::ZoneIds::Iana).is_some()
        }) {
            Some((tzid, _)) => Some(tzid),
            None => {
                return dav_error(StatusCode::FORBIDDEN, "<C:valid-calendar-data/>");
            }
        },
    };

    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    if fixture.calendars.iter().any(|c| c.id == calendar_id) {
        // Existing calendar at this URL: RFC 4791 §5.3.1.2 (HTTP
        // 405). Real clients fall back to PROPPATCH; we simply
        // refuse the create.
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(Body::from(format!(
                "calendar {calendar_id:?} already exists",
            )))
            .expect("static 405 response builds");
    }
    // A deleted calendar keeps its events so a MKCALENDAR by its owner
    // restores them. The id stays reserved for that owner: another
    // principal creating it would get a collection whose members are
    // someone else's retained events (or, filtered by owner, an empty
    // collection that the restore then cannot reclaim).
    if fixture
        .events
        .iter()
        .any(|e| e.calendar_id == calendar_id && e.account_id != user)
    {
        return forbidden("calendar id is held by another principal's deleted calendar");
    }
    let new_cal = crate::fixture::Calendar {
        id: calendar_id.clone(),
        name: display_name,
        color,
        is_default: false,
        account_id: user.clone(),
        caldav_empty_report: false,
        access_role: crate::fixture::CalendarRole::Owner,
        // The submitted `calendar-timezone`'s zone frames this
        // calendar's all-day dates (CalDAV REPORTs naming no
        // `C:timezone`, Google and Graph reads); none is UTC.
        time_zone,
        caldav_timezone,
    };
    let cal_id_for_diff = calendar_id.clone();
    fixture.mutate(|f| {
        f.calendars.push(new_cal.clone());
        crate::fixture::MutationDiff {
            calendar_created: vec![cal_id_for_diff.clone()],
            ..Default::default()
        }
    });
    Response::builder()
        .status(StatusCode::CREATED)
        .body(Body::empty())
        .expect("static MKCALENDAR response builds")
}

/// The `C:calendar-timezone` a MKCALENDAR body sets, read from the
/// strictly parsed tree (`C:mkcalendar` > `D:set` > `D:prop`), its
/// character data kept exactly as decoded. An element present but
/// empty, given twice, or holding elements is a value that cannot be
/// used, so it is the 403 `valid-calendar-data` the caller answers for
/// a bad definition, never read as absent. A body that is not XML is
/// 400; an empty body sets nothing.
#[allow(clippy::result_large_err)]
fn mkcalendar_timezone(body: &str) -> Result<Option<String>, Response> {
    if body.trim().is_empty() {
        return Ok(None);
    }
    let invalid = || dav_error(StatusCode::FORBIDDEN, "<C:valid-calendar-data/>");
    let root = xml::parse_tree(body).map_err(|m| bad_request(&format!("MKCALENDAR body: {m}")))?;
    if !root.is(xml::CALDAV, "mkcalendar") {
        return Err(bad_request("MKCALENDAR body root must be C:mkcalendar"));
    }
    let mut found = root
        .children_named(xml::DAV, "set")
        .flat_map(|set| set.children_named(xml::DAV, "prop"))
        .flat_map(|prop| prop.children_named(xml::CALDAV, "calendar-timezone"));
    let Some(el) = found.next() else {
        return Ok(None);
    };
    if found.next().is_some() {
        return Err(invalid());
    }
    let text = el.pcdata().map_err(|_| invalid())?;
    if text.trim().is_empty() {
        return Err(invalid());
    }
    Ok(Some(text.to_string()))
}

/// `MOVE` of an event resource to another calendar of the same
/// principal (RFC 4918 section 9.9). This is how bifrost relocates an
/// event between calendars; it only falls back to PUT-then-DELETE on a
/// 405 / 501, and the mock refuses that PUT anyway (see `handle_put`:
/// the model holds one live record per id), so MOVE is the one
/// relocation path.
///
/// The move is one in-place `calendar_id` change inside one
/// `Fixture::mutate` recording `event_updated`; the change log derives
/// the rest from placement (an update account-wide, a tombstone in the
/// calendar it left, a create in the one it joined). What it refuses,
/// and why: a destination under another principal (403 - an account
/// change is a different lifecycle and no consumer drives it), a
/// destination resource name other than the source id (403 - the href
/// name IS the record id here, so a rename would change identity), the
/// source calendar as destination (403, RFC 4918 9.9.4), and a missing
/// destination calendar (409, the RFC's missing-intermediate status).
fn handle_move(state: &AppState, path: &str, headers: &HeaderMap) -> Response {
    let dest = match destination_path(headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let if_match_field = etag::if_match_field(headers);
    let if_match = if_match_field.as_deref();
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let ResourcePath::Event {
        user,
        calendar_id,
        event_id,
    } = parse_path(&fixture, path)
    else {
        return not_found(path);
    };
    if !fixture.calendars_for(&user).any(|c| c.id == calendar_id) {
        return not_found(path);
    }
    let Some(idx) = fixture
        .events
        .iter()
        .position(|e| e.id == event_id && e.calendar_id == calendar_id)
    else {
        return not_found(path);
    };
    let ResourcePath::Event {
        user: dest_user,
        calendar_id: dest_calendar,
        event_id: dest_id,
    } = parse_path(&fixture, &dest)
    else {
        return forbidden("MOVE destination is not an event resource");
    };
    if dest_user != user {
        return forbidden("MOVE across principals is not modelled");
    }
    if dest_id != event_id {
        return forbidden("MOVE destination name must equal the source event id");
    }
    if dest_calendar == calendar_id {
        return forbidden("MOVE source and destination are the same resource");
    }
    if !fixture.calendars_for(&user).any(|c| c.id == dest_calendar) {
        return (
            StatusCode::CONFLICT,
            "MOVE destination calendar does not exist",
        )
            .into_response();
    }
    // A MOVE removes the event from its calendar and adds it to the
    // destination: both must be writable for the role. (An occupied
    // destination is refused below, so there is no overwrite to judge.)
    if let Err(r) = require_event_write(&fixture, &user, &calendar_id, path, EventWrite::Unbind) {
        return r;
    }
    if let Err(r) = require_event_write(&fixture, &user, &dest_calendar, &dest, EventWrite::Bind) {
        return r;
    }
    // Preconditions are evaluated only once the request would otherwise
    // succeed (RFC 9110 13.2.1), so a refusal above is never masked by
    // a stale If-Match.
    if let Some(im) = if_match {
        let current = event_etag(&fixture, &event_id);
        if !matches!(if_match_matches(im, Some(&current)), IfMatchOutcome::Match) {
            return precondition_failed("If-Match did not match the current ETag");
        }
    }
    // An occupied destination would be a second live record under this
    // id, which nothing can create (PUT refuses it), so this is a
    // defensive guard rather than an Overwrite: T replace.
    if fixture
        .events
        .iter()
        .any(|e| e.id == event_id && e.calendar_id == dest_calendar)
    {
        return precondition_failed("MOVE destination exists");
    }
    fixture.mutate(|f| {
        f.events[idx].calendar_id = dest_calendar.clone();
        crate::fixture::MutationDiff {
            event_updated: vec![event_id.clone()],
            ..Default::default()
        }
    });
    let etag = event_etag(&fixture, &event_id);
    Response::builder()
        .status(StatusCode::CREATED)
        .header("ETag", etag)
        // A 201 without Location identifies the request target, which
        // is the source the record just left (RFC 9110 15.3.2).
        .header("Location", dest)
        .body(Body::empty())
        .expect("static MOVE response builds")
}

/// Resolve a WebDAV `Destination` header (RFC 4918 section 10.3) to the
/// local path it names, shared by the CalDAV and CardDAV `MOVE`. A
/// path-absolute value is taken as is; an absolute URI must be `http`
/// on this request's own `Host`, since the listeners serve plain HTTP
/// and a destination on another origin is another server (502, RFC 4918
/// 9.9.4). Matching the origin matters: stripping it unchecked would
/// let a foreign destination with a matching path move a local record.
#[allow(clippy::result_large_err)]
pub(crate) fn destination_path(headers: &HeaderMap) -> Result<String, Response> {
    let Some(raw) = headers.get("destination").and_then(|v| v.to_str().ok()) else {
        return Err(bad_request("MOVE needs a Destination header"));
    };
    let raw = raw.trim();
    let other_server = || {
        (
            StatusCode::BAD_GATEWAY,
            "MOVE Destination names another server",
        )
            .into_response()
    };
    let path = if raw.starts_with('/') {
        raw
    } else {
        // Scheme and host compare case-insensitively (RFC 9110 4.3.1);
        // an omitted port is http's 80.
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(bad_request("MOVE Destination is not a URI"));
        };
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(other_server());
        }
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let with_port = |a: &str| {
            let a = a.to_ascii_lowercase();
            if a.rsplit_once(':')
                .is_some_and(|(_, p)| p.bytes().all(|b| b.is_ascii_digit()))
            {
                a
            } else {
                format!("{a}:80")
            }
        };
        let host = headers.get("host").and_then(|v| v.to_str().ok());
        if host.map(with_port) != Some(with_port(&rest[..authority_end])) {
            return Err(other_server());
        }
        xml::href_path(raw)
    };
    // The listeners address resources by path alone; a query or
    // fragment would be dropped silently, so it is refused instead.
    if path.contains(['?', '#']) {
        return Err(bad_request("MOVE Destination must not carry a query"));
    }
    Ok(path.to_string())
}

/// 405 for a verb the listener does not model, naming the ones it does
/// (RFC 9110 section 15.5.6 requires `Allow`). bifrost reads 405 / 501
/// as "the server does not implement this" and takes its fallback; a
/// 404 would read as a missing resource and fail the operation instead.
pub(crate) fn method_not_allowed(allow: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header("Allow", allow)
        .body(Body::empty())
        .expect("static 405 response builds")
}

pub(crate) fn forbidden(msg: &str) -> Response {
    (StatusCode::FORBIDDEN, msg.to_string()).into_response()
}

/// Refuse a PUT whose id is live at another resource (another calendar
/// or address book, possibly another account's). This is a limit of
/// the mock's model, not an RFC rule: RFC 4791 / 6352 `no-uid-conflict`
/// is scoped to the target collection, so a real server may hold one
/// UID in two collections. Here the record id IS the resource name and
/// the loader, every other protocol and the change log's placement
/// ledger address a record by bare id, so a second live record would
/// collapse into the first. The body names no foreign href on purpose
/// (it may belong to another account), and the response is not
/// dressed as a DAV precondition that the request did not violate.
/// Relocation goes through `MOVE`.
pub(crate) fn id_live_elsewhere(id: &str) -> Response {
    (
        StatusCode::CONFLICT,
        format!(
            "id {id:?} is live at another resource; the mock holds one record per id - use MOVE to relocate"
        ),
    )
        .into_response()
}

fn not_found(what: &str) -> Response {
    let body = format!("not found: {what}");
    (StatusCode::NOT_FOUND, body).into_response()
}

/// Decode the request body as UTF-8. CalDAV XML and iCalendar are
/// both UTF-8 (with explicit `charset=utf-8` on the request); a
/// non-UTF-8 body is a client bug.
#[allow(clippy::result_large_err)]
pub(crate) fn body_to_str(body: &[u8]) -> Result<&str, Response> {
    match std::str::from_utf8(body) {
        Ok(s) => Ok(s),
        Err(_) => Err(bad_request("body must be UTF-8")),
    }
}

pub(crate) fn bad_request(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, msg.to_string()).into_response()
}

/// Read the `Depth:` header. Defaults to `0` per RFC 4918 §10.2.
pub(crate) fn depth_header(headers: &HeaderMap) -> u8 {
    match headers.get("depth").and_then(|v| v.to_str().ok()) {
        Some("0") | None => 0,
        Some("1") => 1,
        // "infinity" requests legitimate for some operations; v0
        // treats them as Depth=1 (the maximum we support) so a
        // recursive PROPFIND still returns one level.
        _ => 1,
    }
}

/// Build a 207 Multi-Status response with the given XML body.
pub(crate) fn multistatus(body: String) -> Response {
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )
        .body(Body::from(body))
        .expect("static multistatus response builds")
}
