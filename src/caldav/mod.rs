//! CalDAV mock listener.
//!
//! Serves the WebDAV / CalDAV verb surface the CalDAV client
//! exercises over plain HTTP: `PROPFIND`, `REPORT`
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
//! See `docs/protocols/caldav.md` for the wire shape.
//!
//! Layout: this file dispatches and holds PROPFIND discovery, the
//! mutating verbs and MKCALENDAR; `query.rs` is the calendar-query filter
//! grammar, `sync.rs` the RFC 6578 sync-collection, `xml.rs` the strict
//! namespace-resolved request parser, property selection and `Multistatus`
//! writer shared with CardDAV, `etag.rs` the strict `If-Match` matcher
//! shared with Google Calendar, and `ical.rs` the VCALENDAR / VEVENT
//! round trip (its module docs list the modelled subset).
//!
//! Principals: the `{user}` segment of `/principals/{user}/` and
//! `/calendars/{user}/...` resolves against every declared account id,
//! and listings and lookups scope through `Fixture::calendars_for`, so a
//! cross-principal calendar reference 404s, as does an unknown principal.
//! Members are scoped by owner as well as calendar id, so a deleted
//! calendar's retained events never surface under another principal.
//! Discovery is `PROPFIND /` (and `/.well-known/caldav`) to
//! current-user-principal, then calendar-home-set, then the calendar
//! listing (displayname, ctag, Apple `calendar-color`, the role's
//! privilege set, `supported-calendar-component-set` and the
//! `calendar-timezone` a MKCALENDAR submitted, whose zone frames DATE
//! values on REPORTs that name no `C:timezone`). The calendar role is
//! `Calendar::access_role`: event writes it withholds are 403
//! `need-privileges`, and deleting the collection is the owner's alone.
//!
//! Scheduling: the principal PROPFIND selects `calendar-user-address-set`
//! and `schedule-outbox-URL` independently (RFC 6638). `[caldav]
//! scheduling = false` answers an explicit request for either with a 404
//! propstat and refuses an outbox `POST` with 404, staging a plain RFC
//! 4791 store. An outbox `POST` captures the iTIP REPLY, logging
//! `schedule_reply` / `originator` / `recipient` / `itip` to the request
//! log, and answers 200 with `[caldav] schedule_response_xml` (empty by
//! default). The scheduling inbox and delivery are not modelled.
//!
//! Writes: `PUT` stores the VEVENT (TZID zone kept, each VALARM stored
//! line for line) under `Fixture::mutate`, and returns an `ETag` only when
//! the stored projection is the request body byte for byte. It honours
//! `If-Match` (412) and create-only `If-None-Match: *`. A PUT whose id is
//! live at another resource is refused 409 ahead of the preconditions
//! (see [`id_live_elsewhere`]). `MOVE` relocates an event between two
//! calendars of one principal as one `event_updated`; a 405 or 501 on it
//! lets the client fall back to PUT plus source cleanup. `MKCALENDAR`
//! creates a `Calendar` for the principal's account and records
//! `calendar_created` (405 on an existing id, 404 under an unknown
//! principal, 403 for an id another principal's retained events hold).
//! An unmodelled verb is 405 with `Allow`; PROPPATCH and ACLs are not
//! implemented. The CardDAV listener applies the same three rules
//! (MOVE, the 409, 405) to contacts.
//!
//! Validators: ETags and CTags (CalDAV and CardDAV alike) are
//! `Fixture::dav_record_tag` / `dav_collection_tag`: reset epoch, account
//! and the counter of the last transition touching the record (or the
//! collection or any member at either end), read from per-account touch
//! maps kept outside the bounded change ring, so a validator never falls
//! back to an earlier value after eviction. Mutations land on the change
//! log, so a Graph `calendarView/delta` observes a CalDAV write through
//! the same `event_*` id sets.

pub(crate) mod etag;
pub mod ical;
mod query;
mod sync;
pub mod xml;
use xml::{Multistatus, Properties, PropertySelection};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, uri::Authority},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;

use crate::{dav, fixture::CalDavConfig, shared::SharedHandles};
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
const OUTBOX_ALLOW: &str = "POST, OPTIONS";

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

    let is_outbox = {
        let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
        fixture.caldav.scheduling
            && matches!(parse_path(&fixture, path), ResourcePath::ScheduleOutbox)
    };
    if is_outbox {
        return match method {
            Method::POST => handle_schedule_outbox(&state, path, &headers, &body, connection_id),
            Method::OPTIONS => handle_options(OUTBOX_ALLOW),
            _ => method_not_allowed(OUTBOX_ALLOW),
        };
    }

    let m = method.as_str();
    if m == PROPFIND {
        return handle_propfind(&state, path, &headers, &body);
    }
    if m == REPORT {
        return handle_report(&state, &uri, &headers, &body);
    }
    if m == MKCALENDAR {
        return handle_mkcalendar(&state, path, &body);
    }
    match method {
        Method::GET => handle_get(&state, path),
        Method::PUT => handle_put(&state, path, &headers, &body, connection_id),
        Method::DELETE => handle_delete(&state, path, &headers),
        Method::POST => not_found(path),
        Method::OPTIONS => handle_options(ALLOW),
        _ if m == MOVE => handle_move(&state, &uri, &headers),
        _ => method_not_allowed(ALLOW),
    }
}

// ── PROPFIND ────────────────────────────────────────────────────────

fn handle_propfind(state: &AppState, path: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let requested = match PropertySelection::propfind(body_str) {
        Ok(p) => p,
        Err(message) => return bad_request(&message),
    };
    let depth = depth_header(headers);
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");

    match parse_path(&fixture, path) {
        ResourcePath::Root | ResourcePath::WellKnown => {
            let user = dav::requesting_account(&fixture, &state.shared.token_store, headers);
            propfind_root(&user, &requested)
        }
        ResourcePath::Principal { user } => propfind_principal(&fixture, &user, &requested),
        ResourcePath::CalendarHome { user } => {
            propfind_calendar_home(&fixture, &user, &requested, depth)
        }
        ResourcePath::Calendar { user, calendar_id } => {
            propfind_calendar(&fixture, &user, &calendar_id, &requested, depth)
        }
        ResourcePath::Event {
            user,
            calendar_id,
            event_id,
        } => propfind_event(&fixture, &user, &calendar_id, &event_id, &requested),
        ResourcePath::ScheduleOutbox => method_not_allowed(OUTBOX_ALLOW),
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
    /// Explicit scheduling outbox (`/calendars/{user}/outbox/`).
    /// Accepts an iTIP REPLY via POST during an RSVP.
    ScheduleOutbox,
    Unknown,
}

fn parse_path(fixture: &crate::fixture::Fixture, path: &str) -> ResourcePath {
    if path == "/" {
        return ResourcePath::Root;
    }
    let Some(segments) = dav::path_segments(path) else {
        return ResourcePath::Unknown;
    };
    let segs: Vec<&str> = segments.iter().map(AsRef::as_ref).collect();
    // The `{user}` segment in `/principals/{user}/` and
    // `/calendars/{user}/...` names a declared account by id. Multi-
    // account fixtures hand each principal its own URL space; pre-fix
    // we only accepted the primary id, which left secondary
    // principals 404 even when the fixture declared them.
    match segs.as_slice() {
        [".well-known", "caldav"] => ResourcePath::WellKnown,
        ["principals", u] if fixture.account(u).is_some() => ResourcePath::Principal {
            user: (*u).to_string(),
        },
        ["calendars", u] if fixture.account(u).is_some() => ResourcePath::CalendarHome {
            user: (*u).to_string(),
        },
        ["calendars", u, id] if fixture.caldav.is_outbox(id) && fixture.account(u).is_some() => {
            ResourcePath::ScheduleOutbox
        }
        ["calendars", u, cal] if fixture.account(u).is_some() => ResourcePath::Calendar {
            user: (*u).to_string(),
            calendar_id: (*cal).to_string(),
        },
        ["calendars", u, cal, event] if fixture.account(u).is_some() => {
            let Some(event_id) = dav::member_id(path, event, ".ics") else {
                return ResourcePath::Unknown;
            };
            ResourcePath::Event {
                user: (*u).to_string(),
                calendar_id: (*cal).to_string(),
                event_id: event_id.to_owned(),
            }
        }
        _ => ResourcePath::Unknown,
    }
}

/// PROPFIND on the service root resolves the authenticating principal.
fn propfind_root(user: &str, requested: &PropertySelection) -> Response {
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "current-user-principal", || {
        href_property("D:current-user-principal", &principal_href(user))
    });
    props.add(xml::DAV, "principal-URL", || {
        href_property("D:principal-URL", &principal_href(user))
    });
    let mut ms = Multistatus::new(xml::CALDAV);
    props.write(&mut ms, "/");
    ms.respond()
}

pub(crate) fn href_property(name: &str, href: &str) -> String {
    format!("<{name}><D:href>{}</D:href></{name}>", xml::escape(href))
}

fn propfind_principal(
    fixture: &crate::fixture::Fixture,
    user: &str,
    requested: &PropertySelection,
) -> Response {
    let href = principal_href(user);
    let mut props = Properties::new(requested);
    props.add(xml::CALDAV, "calendar-home-set", || {
        href_property("C:calendar-home-set", &calendar_home_href(user))
    });
    props.add(xml::DAV, "current-user-principal", || {
        href_property("D:current-user-principal", &href)
    });
    props.add(xml::DAV, "displayname", || {
        let account = fixture
            .account(user)
            .expect("principal validated by parse_path");
        format!(
            "<D:displayname>{}</D:displayname>",
            xml::escape(&account.name)
        )
    });
    if fixture.caldav.scheduling {
        props.add(xml::CALDAV, "calendar-user-address-set", || {
            href_property(
                "C:calendar-user-address-set",
                &principal_calendar_address(fixture, user),
            )
        });
        props.add(xml::CALDAV, "schedule-outbox-URL", || {
            href_property(
                "C:schedule-outbox-URL",
                &calendar_href(user, CalDavConfig::OUTBOX),
            )
        });
    }
    let mut ms = Multistatus::new(xml::CALDAV);
    props.write(&mut ms, &href);
    ms.respond()
}

/// The principal's calendar address, shared by discovery and email alarms.
fn principal_calendar_address(fixture: &crate::fixture::Fixture, user: &str) -> String {
    match fixture.account(user) {
        Some(account) if account.name.contains('@') => {
            crate::fixture::mailto_address(&account.name)
        }
        _ => crate::fixture::mailto_address(&format!("{user}@saehrimnir.test")),
    }
}

fn propfind_calendar_home(
    fixture: &crate::fixture::Fixture,
    user: &str,
    requested: &PropertySelection,
    depth: u8,
) -> Response {
    let mut ms = Multistatus::new(xml::CALDAV);
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "resourcetype", || {
        "<D:resourcetype><D:collection/></D:resourcetype>".into()
    });
    props.add(xml::DAV, "displayname", || {
        "<D:displayname>Calendars</D:displayname>".into()
    });
    props.write(&mut ms, &calendar_home_href(user));
    if depth >= 1 {
        for cal in fixture.calendars_for(user) {
            calendar_props(fixture, cal, requested).write(&mut ms, &calendar_href(user, &cal.id));
        }
    }
    ms.respond()
}

fn propfind_calendar(
    fixture: &crate::fixture::Fixture,
    user: &str,
    calendar_id: &str,
    requested: &PropertySelection,
    depth: u8,
) -> Response {
    let href = calendar_href(user, calendar_id);
    let Some(cal) = fixture.calendars_for(user).find(|c| c.id == calendar_id) else {
        return not_found(&href);
    };
    let mut ms = Multistatus::new(xml::CALDAV);
    calendar_props(fixture, cal, requested).write(&mut ms, &href);
    if depth >= 1 {
        for ev in calendar_events(fixture, user, calendar_id) {
            event_resource_props(fixture, ev, requested)
                .write(&mut ms, &event_href(user, calendar_id, &ev.id));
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

pub(crate) fn principal_href(user: &str) -> String {
    format!("/principals/{}/", segment(user))
}

fn calendar_home_href(user: &str) -> String {
    format!("/calendars/{}/", segment(user))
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
    requested: &PropertySelection,
) -> Response {
    let href = event_href(user, calendar_id, event_id);
    if !fixture.calendars_for(user).any(|c| c.id == calendar_id) {
        return not_found(&href);
    }
    let Some(ev) = calendar_events(fixture, user, calendar_id).find(|e| e.id == event_id) else {
        return not_found(&href);
    };
    let mut ms = Multistatus::new(xml::CALDAV);
    event_resource_props(fixture, ev, requested).write(&mut ms, &href);
    ms.respond()
}

/// The `current-user-privilege-set` a calendar role projects. The client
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
fn calendar_props<'a>(
    fixture: &crate::fixture::Fixture,
    cal: &crate::fixture::Calendar,
    requested: &'a PropertySelection,
) -> Properties<'a> {
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "resourcetype", || {
        "<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>".into()
    });
    props.add(xml::DAV, "displayname", || {
        format!("<D:displayname>{}</D:displayname>", xml::escape(&cal.name))
    });
    props.add(xml::CALENDARSERVER, "getctag", || {
        format!(
            "<CS:getctag>{}</CS:getctag>",
            xml::escape(&calendar_ctag(fixture, &cal.id))
        )
    });
    if let Some(color) = &cal.color {
        props.add(xml::APPLE_ICAL, "calendar-color", || {
            format!(
                "<IC:calendar-color>{}</IC:calendar-color>",
                xml::escape(color)
            )
        });
    }
    props.add(xml::DAV, "current-user-privilege-set", || {
        privilege_set(cal.access_role).into()
    });
    // The authored calendar zone is a server default, not a VTIMEZONE.
    if let Some(tz) = &cal.caldav_timezone {
        props.add(xml::CALDAV, "calendar-timezone", || {
            format!(
                "<C:calendar-timezone>{}</C:calendar-timezone>",
                xml::escape(tz)
            )
        });
    }
    props.add(xml::CALDAV, "supported-calendar-component-set", || {
        r#"<C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set>"#.into()
    });
    // Empty-report fixtures exercise the tokenless snapshot path.
    if !cal.caldav_empty_report {
        props.add(xml::DAV, "sync-token", || {
            format!(
                "<D:sync-token>{}</D:sync-token>",
                xml::escape(&sync::current_token(fixture, cal))
            )
        });
    }
    props.add(xml::DAV, "supported-report-set", || {
        let mut out = String::from("<D:supported-report-set>");
        let sync_report = (!cal.caldav_empty_report).then_some("<D:sync-collection/>");
        for report in ["<C:calendar-multiget/>", "<C:calendar-query/>"]
            .into_iter()
            .chain(sync_report)
        {
            out.push_str(&format!(
                "<D:supported-report><D:report>{report}</D:report></D:supported-report>"
            ));
        }
        out.push_str("</D:supported-report-set>");
        out
    });
    props
}

fn event_resource_props<'a>(
    fixture: &crate::fixture::Fixture,
    ev: &crate::fixture::Event,
    requested: &'a PropertySelection,
) -> Properties<'a> {
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "resourcetype", || "<D:resourcetype/>".into());
    props.add(xml::DAV, "getetag", || {
        format!(
            "<D:getetag>{}</D:getetag>",
            xml::escape(&event_etag(fixture, &ev.id))
        )
    });
    props.add(xml::DAV, "getcontenttype", || {
        "<D:getcontenttype>text/calendar; component=vevent</D:getcontenttype>".into()
    });
    props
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
/// protocol) and survives change-log eviction. The client only checks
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

fn handle_report(state: &AppState, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Response {
    let path = uri.path();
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
        let origin = dav::request_authority(uri, headers);
        return report_multiget(&fixture, &user, &calendar_id, origin.as_ref(), &root);
    }
    if root.is(xml::CALDAV, "calendar-query") {
        return query::report(&fixture, &user, cal, &root);
    }
    if root.is(xml::DAV, "sync-collection") {
        return sync::report(&fixture, &user, cal, &root, headers);
    }
    dav_error(StatusCode::FORBIDDEN, "<D:supported-report/>")
}

/// The shared DAV selection, with calendar data registered only on REPORT rows.
struct ReportProps(PropertySelection);

impl ReportProps {
    fn parse(root: &xml::Element, require_prop: bool) -> Result<Self, Response> {
        let selection = PropertySelection::from_root(root).map_err(|msg| bad_request(&msg))?;
        if require_prop && !matches!(selection, Some(PropertySelection::Explicit(_))) {
            return Err(bad_request("sync-collection needs a DAV:prop"));
        }
        for data in xml::selected_properties(root).filter(|el| el.is(xml::CALDAV, "calendar-data"))
        {
            if data.attr("version").is_some_and(|v| v != "2.0")
                || data
                    .attr("content-type")
                    .is_some_and(|t| !t.eq_ignore_ascii_case("text/calendar"))
            {
                return Err(dav_error(
                    StatusCode::FORBIDDEN,
                    "<C:supported-calendar-data/>",
                ));
            }
            if !data.children.is_empty() || !data.text.trim().is_empty() {
                return Err(bad_request(
                    "calendar-data supports only the full calendar object",
                ));
            }
        }
        Ok(Self(selection.unwrap_or_else(|| {
            PropertySelection::explicit(&[(xml::DAV, "getetag"), (xml::CALDAV, "calendar-data")])
        })))
    }

    fn write_row(
        &self,
        ms: &mut Multistatus,
        fixture: &crate::fixture::Fixture,
        href: &str,
        ev: &crate::fixture::Event,
    ) {
        let mut props = event_resource_props(fixture, ev, &self.0);
        props.add(xml::CALDAV, "calendar-data", || {
            format!(
                "<C:calendar-data>{}</C:calendar-data>",
                xml::escape(&event_body(fixture, ev))
            )
        });
        props.write(ms, href);
    }
}

/// `calendar-multiget`: the root's `<D:href>` children name the
/// resources wanted. One `<response>` per href, echoing the href as
/// sent. A missing member gets a status-only 404.
fn report_multiget(
    fixture: &crate::fixture::Fixture,
    user: &str,
    calendar_id: &str,
    origin: Option<&Authority>,
    root: &xml::Element,
) -> Response {
    let props = match ReportProps::parse(root, false) {
        Ok(props) => props,
        Err(response) => return response,
    };
    let mut ms = Multistatus::new(xml::CALDAV);
    for href in root.children_named(xml::DAV, "href") {
        let href = match href.pcdata() {
            Ok(text) => text.trim(),
            Err(msg) => return bad_request(&format!("calendar-multiget: {msg}")),
        };
        let target = dav::local_href(href, origin)
            .ok()
            .map(|uri| parse_path(fixture, uri.path()));
        let event = match target {
            Some(ResourcePath::Event {
                user: u,
                calendar_id: c,
                event_id,
            }) if u == user && c == calendar_id => {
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
fn event_body(fixture: &crate::fixture::Fixture, ev: &crate::fixture::Event) -> String {
    ev.raw_ical.clone().unwrap_or_else(|| {
        let owner_address = principal_calendar_address(fixture, &ev.account_id);
        let residue = fixture.account_logs.caldav_residue.get(&ev.id);
        ical::event_to_ical(ev, &owner_address, residue.unwrap_or(&Default::default()))
    })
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
                    let body = event_body(&fixture, ev);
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

fn handle_put(
    state: &AppState,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    connection_id: Option<u64>,
) -> Response {
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !body_str.is_empty() {
        state.shared.request_log.record_with_conn(
            "caldav",
            format!("PUT {path}"),
            crate::request_log::body_detail(&json!(body_str)),
            connection_id,
        );
    }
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
    let (user, calendar_id, event_id, resource) = {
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
        let resource = match ical::parse_resource(body_str) {
            Ok(p) => p,
            Err(msg) => return bad_request(&format!("PUT body: {msg}")),
        };
        // The URL identifies the resource; the body's UID must
        // either be absent (caller expects us to use the URL id) or
        // match the URL's id exactly. A mismatch would orphan the
        // URL ↔ id mapping (we'd create / update an event whose id
        // is the body's UID, leaving the URL pointing at nothing or
        // at a different event entirely).
        if let Some(body_uid) = resource.master.uid.as_deref()
            && body_uid != event_id
        {
            return bad_request(&format!(
                "PUT body UID {body_uid:?} does not match URL event id {event_id:?}"
            ));
        }
        (user, cal, event_id, resource)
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
    // `If-None-Match: *` is create-only (RFC 9110 13.1.2); the client's
    // event create sends it.
    if if_none_match == Some("*") && existing_idx.is_some() {
        return precondition_failed("If-None-Match: * but event exists");
    }

    // Build the new Event from the parsed VEVENT. Preserve any
    // calendar-id-shaped value the client sent under UID, but fall
    // back to the path's event_id so a malformed body still routes
    // to the URL.
    let parsed = resource.master;
    let id = parsed.uid.unwrap_or_else(|| event_id.clone());
    // Derive the event's account from the principal that owns the
    // URL. The calendar exists in this principal's space (we already
    // checked `calendars_for(&user)` above), so `user` is the
    // authoritative source.
    let prior = existing_idx.map(|idx| &fixture.events[idx]);
    let old_availability = prior.and_then(|event| event.availability);
    let availability = match parsed.availability {
        Some(value) => Some(crate::fixture::EventAvailability::from_free(
            value.is_free(),
            old_availability,
        )),
        None => old_availability.filter(|value| !value.is_free()),
    };
    let privacy = if parsed.privacy == Some(crate::fixture::EventPrivacy::Private)
        && prior.is_some_and(|event| event.privacy == Some(crate::fixture::EventPrivacy::Personal))
    {
        Some(crate::fixture::EventPrivacy::Personal)
    } else {
        parsed.privacy
    };
    let mut new_event = crate::fixture::Event {
        id: id.clone(),
        account_id: user.clone(),
        calendar_id: calendar_id.clone(),
        status: parsed.status,
        availability,
        privacy,
        subject: parsed.summary.unwrap_or_default(),
        body_preview: None,
        body_text: parsed.description,
        start: parsed.start,
        end: parsed.end,
        location: parsed.location,
        participants: crate::fixture::join_organizer(
            parsed.attendees,
            parsed
                .organizer
                .map(crate::fixture::EventParticipant::organizer),
        ),
        is_all_day: parsed.is_all_day,
        recurrence_rule: parsed.recurrence_rule,
        recurrence_exdates: parsed.recurrence_exdates,
        recurrence_rdates: parsed.recurrence_rdates,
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
    if let Some(prior) = prior {
        ical::carry_participants(&mut new_event.participants, &prior.participants);
    }
    if let Err(msg) = new_event.check_series() {
        return bad_request(&format!("PUT body: {msg}"));
    }
    let owner_address = principal_calendar_address(&fixture, &user);
    let detached =
        match ical::apply_detached(&mut new_event, prior, resource.detached, &owner_address) {
            Ok(lines) => lines,
            Err(msg) => return bad_request(&format!("PUT body: {msg}")),
        };
    let residue = ical::Residue {
        calendar: resource.calendar,
        master: parsed.residue,
        detached,
    };
    // RFC 4791 5.3.4: a strong ETag in the PUT response promises that a
    // GET serves the octets just written. The mock stores the parsed
    // record and serves its own projection, so the tag is returned only
    // when that projection IS the request body, byte for byte; otherwise
    // the client must GET (or PROPFIND) for the validator.
    let stored_verbatim = ical::event_to_ical(&new_event, &owner_address, &residue) == body_str;
    let was_create = existing_idx.is_none();
    fixture.mutate(|f| {
        if residue == ical::Residue::default() {
            f.account_logs.caldav_residue.remove(&id);
        } else {
            f.account_logs.caldav_residue.insert(id.clone(), residue);
        }
        if let Some(idx) = existing_idx {
            f.events[idx] = new_event;
            crate::fixture::MutationDiff {
                event_updated: vec![id.clone()],
                ..Default::default()
            }
        } else {
            f.events.push(new_event);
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
        return need_privileges(&calendar_home_href(user), "unbind");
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

/// Capture the explicit iTIP REPLY and serve the fixture's response body.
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
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    Response::builder()
        .status(StatusCode::OK)
        .header(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )
        .body(Body::from(fixture.caldav.schedule_response_xml.clone()))
        .expect("schedule-outbox response builds")
}

fn precondition_failed(msg: &str) -> Response {
    (StatusCode::PRECONDITION_FAILED, msg.to_string()).into_response()
}

/// OPTIONS advertises WebDAV class 1 and calendar access on every path.
/// The explicit RSVP POST captures a reply. RFC 6638 calendar-auto-schedule
/// promises server-generated scheduling messages on calendar writes, and the
/// draft calendar-schedule token promises per-recipient results and an inbox.
fn handle_options(allow: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("DAV", "1, calendar-access")
        .header("Allow", allow)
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

    if !crate::fixture::valid_collection_segment(&calendar_id) {
        return bad_request("calendar id must be a non-empty DAV path segment other than . or ..");
    }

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
    // MKCALENDAR is the sole runtime calendar creator. It shares the
    // fixture loader's process-wide calendar id namespace.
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
/// principal (RFC 4918 section 9.9). A confirmed MOVE refusal with
/// 405 or 501 lets the client attempt PUT then DELETE. The mock's
/// one-live-record-per-id rule still refuses that PUT while the source
/// exists (see `handle_put`), so relocation here requires MOVE.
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
fn handle_move(state: &AppState, uri: &Uri, headers: &HeaderMap) -> Response {
    let path = uri.path();
    let dest = match destination_path(uri, headers) {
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

/// Resolve a WebDAV Destination (RFC 4918 section 10.3). A foreign
/// destination is on another server (502, RFC 4918 section 9.9.4).
#[allow(clippy::result_large_err)]
pub(crate) fn destination_path(uri: &Uri, headers: &HeaderMap) -> Result<String, Response> {
    let Some(raw) = headers
        .get("destination")
        .and_then(|value| value.to_str().ok())
    else {
        return Err(bad_request("MOVE needs a Destination header"));
    };
    let origin = dav::request_authority(uri, headers);
    match dav::local_href(raw.trim(), origin.as_ref()) {
        Ok(dest) => Ok(dest.path().to_owned()),
        Err(dav::HrefError::Malformed) => {
            Err(bad_request("MOVE Destination is not a valid resource URI"))
        }
        Err(dav::HrefError::OtherOrigin) => Err((
            StatusCode::BAD_GATEWAY,
            "MOVE Destination names another server",
        )
            .into_response()),
    }
}

/// 405 for a verb the listener does not model, naming the ones it does
/// (RFC 9110 section 15.5.6 requires `Allow`).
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

/// Read the mock's finite listing depth, defaulting to zero.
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
