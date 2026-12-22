//! CardDAV contact mock listener.
//!
//! Serves the WebDAV / CardDAV verb surface the CardDAV client
//! drives: the PROPFIND discovery
//! chain (current-user-principal -> addressbook-home-set -> Depth:1
//! addressbook collection listing carrying a CS:getctag), the
//! `REPORT addressbook-multiget` returning raw vCard bodies, the
//! Depth:0 ctag short-circuit, `REPORT addressbook-query` text-match
//! search, and the write verbs (PUT with If-None-Match create /
//! If-Match update, DELETE).
//!
//! Structure mirrors `src/caldav/`: its own port (CardDAV uses the
//! non-standard PROPFIND / REPORT verbs, and clients identify the
//! listener by its DAV-namespaced response shape), a single `any`
//! fallback dispatching on `(method, path)`, and the shared XML
//! helpers reused from `crate::caldav::xml`.
//!
//! Address books project from the fixture's `[[contact_folder]]`
//! entries and vCard contacts from `[[contact]]`, so a single fixture
//! exercises the CardDAV, Graph, JMAP, and People contact surfaces at
//! once. Mutations (`PUT` / `DELETE`) route through `Fixture::mutate`
//! so the change_log lights up the same `contact_*` id sets Graph
//! `contacts/delta`, JMAP `ContactCard/changes`, and the People
//! listener observe.
//!
//! A contact flagged `malformed_vcard` serves a body the client cannot
//! tokenize (`vcard::contact_to_vcard`), so the client fetches it, fails
//! to parse it, and records its id as failed rather than
//! treating the absence as a deletion.
//!
//! Principals and the directory: `/principals/{user}/` and the address
//! book homes resolve against every declared account, as in CalDAV. The
//! requesting account's read-only directory gateway lives at
//! `/directory/{user}/`, outside every writable address book home; the
//! principal advertises `directory-gateway` only to its own user and only
//! when `Fixture::directory_permitted` allows it, and the collection
//! reuses the People directory's permission and fixture rows
//! (`directory_people_for`). Its `addressbook-query` is in `query.rs`.
//!
//! Writes and identity: `PUT` requires the body `UID` (when present) to
//! equal the URL's contact id (400), and an id live at another resource
//! is refused 409 ahead of the preconditions (`caldav::id_live_elsewhere`;
//! relocation goes through `MOVE`, which keeps the contact id and moves
//! it between address books of one principal). An unmodelled verb is 405
//! with `Allow`. Contact ETags and address book CTags are
//! `Fixture::dav_record_tag` / `dav_collection_tag` (see `crate::caldav`
//! for why they never return to an earlier value); the PUT response
//! carries an ETag only for a byte-identical card.

mod query;
pub mod vcard;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, uri::Authority},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;

use crate::caldav::etag::{IfMatchOutcome, if_match, if_match_field};
use crate::caldav::xml::{self, Multistatus, Properties, PropertySelection};
use crate::caldav::{
    bad_request, body_to_str, depth_header, href_property, principal_href, segment,
};
use crate::{dav, shared::SharedHandles};

#[derive(Clone)]
pub struct AppState {
    pub shared: SharedHandles,
}

impl AppState {
    pub fn for_test(shared: SharedHandles) -> Self {
        Self { shared }
    }
}

/// Build the CardDAV router. Same single-`any`-fallback shape as
/// CalDAV since PROPFIND / REPORT are not enumerable via axum's
/// `MethodFilter`; bearer enforcement layers in front when the
/// fixture flips `[oauth] enforce`, answering with the bare class
/// status and challenge (see `crate::oauth::BearerFailure`).
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .route("/", any(dispatch))
        .route("/{*rest}", any(dispatch))
        .with_state(state);
    crate::listener::with_bearer(inner, &shared, crate::listener::empty_deny)
}

const PROPFIND: &str = "PROPFIND";
const REPORT: &str = "REPORT";

async fn dispatch(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    state.shared.request_log.record_with_conn(
        "carddav",
        format!("{method} {path}"),
        json!({ "query": uri.query() }),
        connection_id,
    );
    state.shared.latency.sleep_for("carddav").await;

    let m = method.as_str();
    if path
        .split('/')
        .nth(1)
        .and_then(dav::decode_segment)
        .is_some_and(|first| first == "directory")
    {
        return handle_directory(&state, m, &path, &headers, &body);
    }
    if m == PROPFIND {
        return handle_propfind(&state, &path, &headers, &body).await;
    }
    if m == REPORT {
        return handle_report(&state, &uri, &headers, &body).await;
    }
    match method {
        Method::GET => handle_get(&state, &path).await,
        Method::PUT => handle_put(&state, &path, &headers, &body, connection_id).await,
        Method::DELETE => handle_delete(&state, &path, &headers).await,
        Method::OPTIONS => handle_options(),
        _ if m == MOVE => handle_move(&state, &uri, &headers).await,
        _ => crate::caldav::method_not_allowed(ALLOW),
    }
}

const MOVE: &str = "MOVE";

/// Every verb the listener models: the `OPTIONS` `Allow` value and the
/// `Allow` on a 405 for any other verb.
const ALLOW: &str = "OPTIONS, PROPFIND, REPORT, GET, PUT, DELETE, MOVE";

// ── Path parsing ────────────────────────────────────────────────────

#[derive(Debug)]
enum ResourcePath {
    Root,
    WellKnown,
    Principal {
        user: String,
    },
    Directory {
        user: String,
    },
    AddressBookHome {
        user: String,
    },
    AddressBook {
        user: String,
        book: String,
    },
    Contact {
        user: String,
        book: String,
        contact_id: String,
    },
    Unknown,
}

fn parse_path(fixture: &crate::fixture::Fixture, path: &str) -> ResourcePath {
    if path == "/" {
        return ResourcePath::Root;
    }
    let Some(decoded) = dav::path_segments(path) else {
        return ResourcePath::Unknown;
    };
    let segments: Vec<&str> = decoded.iter().map(AsRef::as_ref).collect();
    match segments.as_slice() {
        [".well-known", "carddav"] => ResourcePath::WellKnown,
        ["principals", u] if fixture.account(u).is_some() => ResourcePath::Principal {
            user: (*u).to_string(),
        },
        ["directory", u] if fixture.account(u).is_some() => ResourcePath::Directory {
            user: (*u).to_string(),
        },
        ["addressbooks", u] if fixture.account(u).is_some() => ResourcePath::AddressBookHome {
            user: (*u).to_string(),
        },
        ["addressbooks", u, book] if fixture.account(u).is_some() => ResourcePath::AddressBook {
            user: (*u).to_string(),
            book: (*book).to_string(),
        },
        ["addressbooks", u, book, resource] if fixture.account(u).is_some() => {
            let Some(contact_id) = dav::member_id(path, resource, ".vcf") else {
                return ResourcePath::Unknown;
            };
            ResourcePath::Contact {
                user: (*u).to_string(),
                book: (*book).to_string(),
                contact_id: contact_id.to_owned(),
            }
        }
        _ => ResourcePath::Unknown,
    }
}

// ── PROPFIND ────────────────────────────────────────────────────────

async fn handle_propfind(
    state: &AppState,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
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
    let auth_user = dav::requesting_account(&fixture, &state.shared.token_store, headers);
    match parse_path(&fixture, path) {
        ResourcePath::Root | ResourcePath::WellKnown => propfind_root(&auth_user, &requested),
        ResourcePath::Principal { user } => {
            propfind_principal(&fixture, &user, &auth_user, &requested)
        }
        ResourcePath::AddressBookHome { user } => propfind_home(&fixture, &user, &requested, depth),
        ResourcePath::AddressBook { user, book } => {
            propfind_addressbook(&fixture, &user, &book, &requested, depth)
        }
        ResourcePath::Contact {
            user,
            book,
            contact_id,
        } => propfind_contact(&fixture, &user, &book, &contact_id, &requested),
        ResourcePath::Directory { .. } | ResourcePath::Unknown => not_found(path),
    }
}

fn propfind_root(user: &str, requested: &PropertySelection) -> Response {
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "current-user-principal", || {
        href_property("D:current-user-principal", &principal_href(user))
    });
    props.add(xml::DAV, "principal-URL", || {
        href_property("D:principal-URL", &principal_href(user))
    });
    let mut ms = Multistatus::new(xml::CARDDAV);
    props.write(&mut ms, "/");
    ms.respond()
}

fn propfind_principal(
    fixture: &crate::fixture::Fixture,
    user: &str,
    requester: &str,
    requested: &PropertySelection,
) -> Response {
    let account = fixture
        .account(user)
        .expect("principal validated by parse_path");
    let href = principal_href(user);
    let mut props = Properties::new(requested);
    props.add(xml::CARDDAV, "addressbook-home-set", || {
        href_property("C:addressbook-home-set", &home_href(user))
    });
    if user == requester && fixture.directory_permitted(user) {
        props.add(xml::CARDDAV, "directory-gateway", || {
            href_property("C:directory-gateway", &directory_href(user))
        });
    }
    props.add(xml::DAV, "current-user-principal", || {
        href_property("D:current-user-principal", &href)
    });
    props.add(xml::DAV, "displayname", || {
        format!(
            "<D:displayname>{}</D:displayname>",
            xml::escape(&account.name)
        )
    });
    let mut ms = Multistatus::new(xml::CARDDAV);
    props.write(&mut ms, &href);
    ms.respond()
}

fn directory_href(user: &str) -> String {
    format!("/directory/{}/", segment(user))
}

/// The directory is a lookup collection outside every writable address-book home.
fn handle_directory(
    state: &AppState,
    method: &str,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    let ResourcePath::Directory { user } = parse_path(&fixture, path) else {
        return not_found(path);
    };
    if user != dav::requesting_account(&fixture, &state.shared.token_store, headers)
        || !fixture.directory_permitted(&user)
    {
        return not_found(path);
    }
    match method {
        PROPFIND => {
            let requested = match body_to_str(body)
                .and_then(|body| PropertySelection::propfind(body).map_err(|msg| bad_request(&msg)))
            {
                Ok(requested) => requested,
                Err(response) => return response,
            };
            let mut props = Properties::new(&requested);
            props.add(xml::DAV, "resourcetype", || {
                "<D:resourcetype><D:collection/><C:addressbook/><C:directory/></D:resourcetype>"
                    .into()
            });
            props.add(xml::DAV, "displayname", || {
                "<D:displayname>Directory</D:displayname>".into()
            });
            props.add(xml::DAV, "supported-report-set", || {
                "<D:supported-report-set><D:supported-report><D:report><C:addressbook-query/></D:report></D:supported-report></D:supported-report-set>".into()
            });
            let mut ms = Multistatus::new(xml::CARDDAV);
            props.write(&mut ms, &directory_href(&user));
            ms.respond()
        }
        REPORT => {
            let root = match body_to_str(body)
                .and_then(|body| xml::parse_tree(body).map_err(|msg| bad_request(&msg)))
            {
                Ok(root) => root,
                Err(response) => return response,
            };
            if !root.is(xml::CARDDAV, "addressbook-query") {
                return (
                    StatusCode::FORBIDDEN,
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "application/xml; charset=utf-8",
                    )],
                    r#"<D:error xmlns:D="DAV:"><D:supported-report/></D:error>"#,
                )
                    .into_response();
            }
            query::report(
                &fixture,
                fixture
                    .directory_people_for(&user)
                    .map(query::Card::Directory),
                &directory_href(&user),
                path,
                &root,
            )
        }
        _ => crate::caldav::method_not_allowed("PROPFIND, REPORT"),
    }
}

fn home_href(user: &str) -> String {
    format!("/addressbooks/{}/", segment(user))
}

fn book_href(user: &str, book: &str) -> String {
    format!("{}{}/", home_href(user), segment(book))
}

fn contact_href(user: &str, book: &str, id: &str) -> String {
    format!("{}{}.vcf", book_href(user, book), segment(id))
}

fn propfind_home(
    fixture: &crate::fixture::Fixture,
    user: &str,
    requested: &PropertySelection,
    depth: u8,
) -> Response {
    let mut ms = Multistatus::new(xml::CARDDAV);
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "resourcetype", || {
        "<D:resourcetype><D:collection/></D:resourcetype>".into()
    });
    props.add(xml::DAV, "displayname", || {
        "<D:displayname>Address Books</D:displayname>".into()
    });
    props.write(&mut ms, &home_href(user));
    if depth >= 1 {
        for folder in fixture.contact_folders_for(user) {
            addressbook_props(fixture, folder, requested)
                .write(&mut ms, &book_href(user, &folder.id));
        }
    }
    ms.respond()
}

fn propfind_addressbook(
    fixture: &crate::fixture::Fixture,
    user: &str,
    book: &str,
    requested: &PropertySelection,
    depth: u8,
) -> Response {
    let href = book_href(user, book);
    let Some(folder) = fixture.contact_folders_for(user).find(|f| f.id == book) else {
        return not_found(&href);
    };
    let mut ms = Multistatus::new(xml::CARDDAV);
    addressbook_props(fixture, folder, requested).write(&mut ms, &href);
    if depth >= 1 {
        for c in fixture.contacts_for(user).filter(|c| c.folder_id == book) {
            contact_resource_props(fixture, &c.id, requested)
                .write(&mut ms, &contact_href(user, book, &c.id));
        }
    }
    ms.respond()
}

fn propfind_contact(
    fixture: &crate::fixture::Fixture,
    user: &str,
    book: &str,
    contact_id: &str,
    requested: &PropertySelection,
) -> Response {
    let href = contact_href(user, book, contact_id);
    if !fixture
        .contacts_for(user)
        .any(|c| c.id == contact_id && c.folder_id == book)
    {
        return not_found(&href);
    }
    let mut ms = Multistatus::new(xml::CARDDAV);
    contact_resource_props(fixture, contact_id, requested).write(&mut ms, &href);
    ms.respond()
}

fn addressbook_props<'a>(
    fixture: &crate::fixture::Fixture,
    folder: &crate::fixture::ContactFolder,
    requested: &'a PropertySelection,
) -> Properties<'a> {
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "resourcetype", || {
        "<D:resourcetype><D:collection/><C:addressbook/></D:resourcetype>".into()
    });
    props.add(xml::DAV, "displayname", || {
        format!(
            "<D:displayname>{}</D:displayname>",
            xml::escape(&folder.display_name)
        )
    });
    props.add(xml::CALENDARSERVER, "getctag", || {
        format!(
            "<CS:getctag>{}</CS:getctag>",
            xml::escape(&addressbook_ctag(fixture, &folder.id))
        )
    });
    props
}

fn contact_resource_props<'a>(
    fixture: &crate::fixture::Fixture,
    contact_id: &str,
    requested: &'a PropertySelection,
) -> Properties<'a> {
    card_resource_props(requested, || contact_etag(fixture, contact_id))
}

fn card_resource_props(
    requested: &PropertySelection,
    etag: impl FnOnce() -> String,
) -> Properties<'_> {
    let mut props = Properties::new(requested);
    props.add(xml::DAV, "resourcetype", || "<D:resourcetype/>".into());
    props.add(xml::DAV, "getetag", || {
        format!("<D:getetag>{}</D:getetag>", xml::escape(&etag()))
    });
    props.add(xml::DAV, "getcontenttype", || {
        "<D:getcontenttype>text/vcard; charset=utf-8</D:getcontenttype>".into()
    });
    props
}

fn addressbook_ctag(fixture: &crate::fixture::Fixture, book: &str) -> String {
    let account = fixture
        .contact_folders
        .iter()
        .find(|f| f.id == book)
        .map_or("", |f| f.account_id.as_str());
    fixture.dav_collection_tag(
        account,
        crate::fixture::RecordKind::ContactFolder,
        crate::fixture::RecordKind::Contact,
        book,
    )
}

/// Deterministic strong ETag for a contact resource:
/// `Fixture::dav_record_tag`, moved by every write through any protocol
/// and safe across change-log eviction. Clients only check
/// byte-equality, so the format is free to evolve.
fn contact_etag(fixture: &crate::fixture::Fixture, contact_id: &str) -> String {
    let account = fixture
        .contacts
        .iter()
        .find(|c| c.id == contact_id)
        .map_or("", |c| c.account_id.as_str());
    let tag = fixture.dav_record_tag(account, crate::fixture::RecordKind::Contact, contact_id);
    format!("\"{tag}\"")
}

// ── REPORT ──────────────────────────────────────────────────────────

async fn handle_report(state: &AppState, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Response {
    let path = uri.path();
    let body_str = match body_to_str(body) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    let (user, book) = match parse_path(&fixture, path) {
        ResourcePath::AddressBook { user, book } => (user, book),
        _ => return not_found(path),
    };
    if !fixture.contact_folders_for(&user).any(|f| f.id == book) {
        return not_found(path);
    }
    let root = match xml::parse_tree(body_str) {
        Ok(root) => root,
        Err(message) => return bad_request(&message),
    };
    if root.is(xml::CARDDAV, "addressbook-multiget") {
        let origin = dav::request_authority(uri, headers);
        return report_multiget(&fixture, &user, &book, origin.as_ref(), &root);
    }
    if root.is(xml::CARDDAV, "addressbook-query") {
        let cards = fixture
            .contacts_for(&user)
            .filter(|contact| contact.folder_id == book)
            .map(query::Card::Personal);
        return query::report(&fixture, cards, &book_href(&user, &book), path, &root);
    }
    bad_request("REPORT body must be addressbook-multiget or addressbook-query")
}

/// Echo each client href, including absolute URIs.
fn report_multiget(
    fixture: &crate::fixture::Fixture,
    user: &str,
    book: &str,
    origin: Option<&Authority>,
    root: &xml::Element,
) -> Response {
    let mut ms = Multistatus::new(xml::CARDDAV);
    let selection = match query::multiget_properties(root) {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    for el in root.children_named(xml::DAV, "href") {
        let href = match el.pcdata() {
            Ok(href) if !href.trim().is_empty() => href.trim(),
            _ => return bad_request("multiget href must contain a URI"),
        };
        let target = dav::local_href(href, origin)
            .ok()
            .map(|uri| parse_path(fixture, uri.path()));
        let contact = match target {
            Some(ResourcePath::Contact {
                user: u,
                book: b,
                contact_id,
            }) if u == user && b == book => fixture
                .contacts_for(user)
                .find(|c| c.id == contact_id && c.folder_id == book),
            _ => None,
        };
        match contact {
            Some(c) => {
                write_card(
                    &mut ms,
                    href,
                    &selection,
                    || contact_etag(fixture, &c.id),
                    &vcard::contact_to_vcard(c),
                );
            }
            None => ms.status(href, "HTTP/1.1 404 Not Found"),
        }
    }
    ms.respond()
}

fn write_card(
    ms: &mut Multistatus,
    href: &str,
    requested: &PropertySelection,
    etag: impl FnOnce() -> String,
    body: &str,
) {
    let mut props = card_resource_props(requested, etag);
    props.add(xml::CARDDAV, "address-data", || {
        format!("<C:address-data>{}</C:address-data>", xml::escape(body))
    });
    props.write(ms, href);
}

// ── GET / PUT / DELETE ──────────────────────────────────────────────

async fn handle_get(state: &AppState, path: &str) -> Response {
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    match parse_path(&fixture, path) {
        ResourcePath::Contact {
            user,
            book,
            contact_id,
        } => match fixture
            .contacts_for(&user)
            .find(|c| c.id == contact_id && c.folder_id == book)
        {
            Some(c) => {
                let body = vcard::contact_to_vcard(c);
                let etag = contact_etag(&fixture, &c.id);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/vcard; charset=utf-8"),
                    )
                    .header("ETag", etag)
                    .body(Body::from(body))
                    .expect("static GET response builds")
            }
            None => not_found(path),
        },
        _ => not_found(path),
    }
}

async fn handle_put(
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
            "carddav",
            format!("PUT {path}"),
            crate::request_log::body_detail(&json!(body_str)),
            connection_id,
        );
    }
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let if_match_field = if_match_field(headers);
    let condition = if_match_field.as_deref();

    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let (user, book, contact_id) = match parse_path(&fixture, path) {
        ResourcePath::Contact {
            user,
            book,
            contact_id,
        } => (user, book, contact_id),
        _ => return not_found(path),
    };
    // The folder must exist and belong to this principal.
    let folder = match fixture.contact_folders_for(&user).find(|f| f.id == book) {
        Some(f) => f.clone(),
        None => return not_found(path),
    };

    let existing_idx = fixture
        .contacts
        .iter()
        .position(|c| c.id == contact_id && c.folder_id == book);

    let parsed = match vcard::parse_vcard(body_str) {
        Ok(p) => p,
        Err(e) => return bad_request(&e),
    };
    // The resource name is the contact id; a body UID naming another
    // would be silently rewritten to the URL's, so refuse it as the
    // CalDAV PUT does.
    if let Some(body_uid) = parsed.uid.as_deref()
        && body_uid != contact_id
    {
        return bad_request(&format!(
            "PUT body UID {body_uid:?} does not match URL contact id {contact_id:?}"
        ));
    }
    // See `caldav::id_live_elsewhere`. Both refusals come before the
    // preconditions, which RFC 9110 13.2.1 evaluates only when the
    // request would otherwise succeed.
    if existing_idx.is_none() && fixture.contacts.iter().any(|c| c.id == contact_id) {
        return crate::caldav::id_live_elsewhere(&contact_id);
    }

    // Preconditions. If-None-Match:* means "create only"; If-Match
    // means "update only, matching etag".
    if let Some(inm) = if_none_match
        && inm.trim() == "*"
        && existing_idx.is_some()
    {
        return precondition_failed("If-None-Match: * but resource exists");
    }
    if let Some(im) = condition {
        match existing_idx {
            Some(idx) => {
                let current = contact_etag(&fixture, &fixture.contacts[idx].id);
                if if_match(im, Some(&current)) != IfMatchOutcome::Match {
                    return precondition_failed("If-Match did not match current ETag");
                }
            }
            None => return precondition_failed("If-Match but resource does not exist"),
        }
    }

    let new_contact = match merge_put(
        existing_idx.map(|i| &fixture.contacts[i]),
        parsed,
        &contact_id,
        &folder.account_id,
        &book,
    ) {
        Ok(c) => c,
        Err(e) => return bad_request(&e),
    };
    let was_create = existing_idx.is_none();

    let id_for_diff = contact_id.clone();
    fixture.mutate(|f| match existing_idx {
        Some(idx) => {
            f.contacts[idx] = new_contact.clone();
            crate::fixture::MutationDiff {
                contact_updated: vec![id_for_diff.clone()],
                ..Default::default()
            }
        }
        None => {
            f.contacts.push(new_contact.clone());
            crate::fixture::MutationDiff {
                contact_created: vec![id_for_diff.clone()],
                ..Default::default()
            }
        }
    });
    let status = if was_create {
        StatusCode::CREATED
    } else {
        StatusCode::NO_CONTENT
    };
    // RFC 6352 6.3.2.3: a strong ETag on a PUT response promises that a
    // GET returns the octets just sent. The mock stores its own
    // canonical card, so it may promise that only when the card it now
    // serves matches the request body. GET, PROPFIND and REPORT expose
    // the validator for the stored representation.
    let mut response = Response::builder().status(status);
    if fixture
        .contacts
        .iter()
        .find(|c| c.id == contact_id && c.folder_id == book)
        .is_some_and(|c| vcard::contact_to_vcard(c) == body_str)
    {
        response = response.header("ETag", contact_etag(&fixture, &contact_id));
    }
    response
        .body(Body::empty())
        .expect("static PUT response builds")
}

/// The contact a PUT stores: the parsed card is the full representation
/// of everything vCard carries (a property it omits is cleared, PHOTO
/// included), merged with what vCard cannot carry from the stored
/// contact. Email display names (Graph `emailAddress.name`) carry by
/// address, an address's `formatted` text by its structured identity,
/// formatted-only addresses (never served) are appended in their stored
/// order, and group memberships stay. The result must pass
/// `Contact::check_preferences`.
fn merge_put(
    existing: Option<&crate::fixture::Contact>,
    parsed: vcard::ParsedVCard,
    contact_id: &str,
    account_id: &str,
    book: &str,
) -> Result<crate::fixture::Contact, String> {
    let mut emails = parsed.emails;
    let mut addresses = parsed.addresses;
    if let Some(stored) = existing {
        crate::fixture::carry_hidden(
            &stored.emails,
            &mut emails,
            |e| e.address.clone(),
            |a, b| a.name == b.name,
            |from, to| to.name = from.name.clone(),
            "EMAIL",
        )?;
        let owned =
            |a: &crate::fixture::ContactAddress| a.structure().map(|p| p.map(str::to_string));
        crate::fixture::carry_hidden(
            &stored.addresses,
            &mut addresses,
            owned,
            |a, b| a.formatted == b.formatted,
            |from, to| to.formatted = from.formatted.clone(),
            "ADR",
        )?;
        addresses.extend(
            stored
                .addresses
                .iter()
                .filter(|a| a.is_formatted_only())
                .cloned(),
        );
    }
    let mut residue = parsed.residue;
    // A rename that echoes back the N this server served for the old
    // name (a patch that rewrites FN and keeps every other line) is
    // not a structured name for the new one: binding it would reattach
    // the old name's components.
    if let (Some(stored), Some(name)) = (existing, residue.name.as_ref())
        && stored.display_name.as_deref() != Some(name.display_name.as_str())
        && name.value == vcard::served_n(stored)
    {
        residue.name = None;
    }
    let mut contact = crate::fixture::Contact {
        created_at: existing.and_then(|c| c.created_at),
        updated_at: parsed.updated_at,
        id: contact_id.to_string(),
        account_id: account_id.to_string(),
        folder_id: book.to_string(),
        display_name: parsed.display_name,
        name_parts: existing.and_then(|c| c.name_parts.clone()),
        emails,
        phones: parsed.phones,
        organizations: parsed.organizations,
        addresses,
        notes: parsed.notes,
        photo: parsed.photo,
        groups: existing.map(|c| c.groups.clone()).unwrap_or_default(),
        malformed_vcard: false,
        vcard: residue,
    };
    if let Some(previous) = existing {
        contact.settle_revision(previous, parsed.updated_at.map(Some));
    }
    contact.check_preferences()?;
    Ok(contact)
}

async fn handle_delete(state: &AppState, path: &str, headers: &HeaderMap) -> Response {
    let if_match_field = if_match_field(headers);
    let condition = if_match_field.as_deref();
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let (user, book, contact_id) = match parse_path(&fixture, path) {
        ResourcePath::Contact {
            user,
            book,
            contact_id,
        } => (user, book, contact_id),
        _ => return not_found(path),
    };
    if !fixture.contact_folders_for(&user).any(|f| f.id == book) {
        return not_found(path);
    }
    let idx = fixture
        .contacts
        .iter()
        .position(|c| c.id == contact_id && c.folder_id == book && c.account_id == user);
    let Some(idx) = idx else {
        return not_found(path);
    };
    if let Some(im) = condition {
        let current = contact_etag(&fixture, &fixture.contacts[idx].id);
        if if_match(im, Some(&current)) != IfMatchOutcome::Match {
            return precondition_failed("If-Match did not match current ETag");
        }
    }
    let id = fixture.contacts[idx].id.clone();
    let parent = fixture.contacts[idx].folder_id.clone();
    fixture.mutate(|f| {
        f.contacts.remove(idx);
        crate::fixture::MutationDiff {
            contact_destroyed: vec![id.clone()],
            contact_destroyed_parents: vec![parent.clone()],
            ..Default::default()
        }
    });
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .expect("static DELETE response builds")
}

fn handle_options() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("DAV", "1, 3, addressbook")
        .header("Allow", ALLOW)
        .body(Body::empty())
        .expect("static OPTIONS response builds")
}

/// `MOVE` of a contact resource to another address book of the same
/// principal: the CardDAV twin of `caldav::handle_move`, with the same
/// refusals for the same reasons (the href name is the contact id, and
/// the model holds one live record per id). One in-place `folder_id`
/// change recording `contact_updated`; the change log derives the
/// tombstone in the book it left and the create in the one it joined.
async fn handle_move(state: &AppState, uri: &Uri, headers: &HeaderMap) -> Response {
    let path = uri.path();
    use crate::caldav::forbidden;
    let dest = match crate::caldav::destination_path(uri, headers) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let if_match_field = if_match_field(headers);
    let condition = if_match_field.as_deref();
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let ResourcePath::Contact {
        user,
        book,
        contact_id,
    } = parse_path(&fixture, path)
    else {
        return not_found(path);
    };
    if !fixture.contact_folders_for(&user).any(|f| f.id == book) {
        return not_found(path);
    }
    let Some(idx) = fixture
        .contacts
        .iter()
        .position(|c| c.id == contact_id && c.folder_id == book && c.account_id == user)
    else {
        return not_found(path);
    };
    let ResourcePath::Contact {
        user: dest_user,
        book: dest_book,
        contact_id: dest_id,
    } = parse_path(&fixture, &dest)
    else {
        return forbidden("MOVE destination is not a contact resource");
    };
    if dest_user != user {
        return forbidden("MOVE across principals is not modelled");
    }
    if dest_id != contact_id {
        return forbidden("MOVE destination name must equal the source contact id");
    }
    if dest_book == book {
        return forbidden("MOVE source and destination are the same resource");
    }
    if !fixture
        .contact_folders_for(&user)
        .any(|f| f.id == dest_book)
    {
        return (
            StatusCode::CONFLICT,
            "MOVE destination address book does not exist",
        )
            .into_response();
    }
    // Last, as in `caldav::handle_move` (RFC 9110 13.2.1).
    if let Some(im) = condition
        && if_match(im, Some(&contact_etag(&fixture, &contact_id))) != IfMatchOutcome::Match
    {
        return precondition_failed("If-Match did not match current ETag");
    }
    // Unreachable while PUT refuses a second live record; defensive.
    if fixture
        .contacts
        .iter()
        .any(|c| c.id == contact_id && c.folder_id == dest_book)
    {
        return precondition_failed("MOVE destination exists");
    }
    fixture.mutate(|f| {
        f.contacts[idx].folder_id = dest_book.clone();
        crate::fixture::MutationDiff {
            contact_updated: vec![contact_id.clone()],
            ..Default::default()
        }
    });
    let etag = contact_etag(&fixture, &contact_id);
    Response::builder()
        .status(StatusCode::CREATED)
        .header("ETag", etag)
        .header("Location", dest)
        .body(Body::empty())
        .expect("static MOVE response builds")
}

fn precondition_failed(msg: &str) -> Response {
    (StatusCode::PRECONDITION_FAILED, msg.to_string()).into_response()
}

fn not_found(what: &str) -> Response {
    (StatusCode::NOT_FOUND, format!("not found: {what}")).into_response()
}
