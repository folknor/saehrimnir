//! Exchange Web Services (EWS) SOAP mock + Autodiscover.
//!
//! Serves the SOAP surface ratatoskr's public-folder / EWS-streaming
//! paths (A5b) drive, on a dedicated listener keyed off `--ews-port`:
//!
//! - `POST /autodiscover/autodiscover.svc` - SOAP Autodiscover
//!   `GetUserSettings`. Returns the `ExternalEwsUrl` pointing back at
//!   this process's EWS endpoint, so a client that autodiscovers then
//!   binds to the mock.
//! - `POST /autodiscover/autodiscover.xml` - POX (plain-old-XML)
//!   Autodiscover. The delegate / shared-mailbox discovery channel:
//!   the response's `AlternativeMailboxes` block projects every
//!   declared account other than the requesting one, which is how a
//!   client learns about the shared mailboxes it should also open.
//! - `POST /EWS/Exchange.asmx` - the EWS operation endpoint. Dispatch
//!   is by operation local name anywhere in the body, checked in a fixed
//!   priority order (`ews_endpoint`), not by parsing the first
//!   `soap:Body` child: `UpdateItem` / `DeleteItem` / `MoveItem` (the
//!   public-mail write set), `FindFolder` / `GetFolder` / `FindItem` /
//!   `GetItem` / `GetAttachment` over the org-wide public-folder tree
//!   (`[[public_folder]]` / `[[public_item]]`), plus the
//!   streaming-notification lifecycle `Subscribe`
//!   (StreamingSubscription) / `GetStreamingEvents` / `Unsubscribe`.
//!
//! The same router is mounted twice by `run.rs`: on the dedicated
//! `--ews-port` listener, and (merged) on the Graph listener. The
//! harness that drives this mock injects a fixed set of endpoint
//! environment variables into the process under test and has no EWS
//! slot, so co-mounting on Graph is what makes the surface reachable
//! at all from a harness run. Each mount gets its own `base_url`, so
//! the Autodiscover URLs each advertises point back at the listener
//! the request arrived on.
//!
//! Streaming subscriptions register on the shared [`crate::push::
//! PushHub`]; a committed account transition
//! enqueues mail events for the affected folders, which the next
//! `GetStreamingEvents` drains - the same
//! mechanism the JMAP WebSocket / Gmail Pub/Sub / Graph webhook
//! surfaces use.
//!
//! Wire shapes follow the published EWS schemas
//! (`.../exchange/services/2006/{messages,types}`) and the
//! Autodiscover SOAP schema. Item reads and UpdateItem use the DAV XML
//! tree parser. Other operations use `ews/xml.rs`. Public mail items are
//! writable (read state, flag, categories, delete, move) with the
//! folder's `EffectiveRights` enforced; see the public-item writes
//! section. Streaming events identify the mailbox items and folders touched
//! by a fixture step. Mailbox moves preserve the Graph id and capture
//! distinct EWS handles for ItemId and OldItemId. Public moves
//! mint fresh ids and are outside the streaming subscription scope.
//!
//! `ChangeKey`: an item's is `CK-<FNV-1a of its id>-<write revision>`;
//! the revision advances on every effective write and never goes back,
//! so an A to B to A edit still yields a new key (a content hash would
//! revive the old one and let a stale `NeverOverwrite` through). A
//! folder's is an FNV-1a hash of its own fixture properties, and the
//! synthetic `publicfoldersroot` reports `CK-root`. Keys are per
//! resource because the client carries one as the item's server version.
//! One synthetic public-folder mailbox (`PUBLIC_FOLDER_MAILBOX_GUID`)
//! holds the hierarchy and every folder's content.
//!
//! The wire contract (operation shapes, rights, write rules, mailbox
//! moves, redirects, streaming events) is
//! `docs/protocols/ews.md`. Internals: public writes take
//! the fixture write guard but record no change-log transition (public
//! items belong to no account). Mailbox handles and move generations
//! are described in [`crate::graph::exchange_ids`].

mod item_read;
mod public_mail;
mod public_pim;
mod public_read;
pub mod xml;

use crate::web::{IntoResponse, Response, Router, State, post};
use http::{HeaderMap, StatusCode, header};

use crate::caldav::xml::Element;
use crate::graph::exchange_ids;
use crate::push::ews::{EventObject, FolderId, QueuedEvent, SubscriptionError};
use crate::shared::SharedHandles;

use self::item_read::{MESSAGES, TYPES};
use self::public_read::{DENIED_CODE, DENIED_MESSAGE, ReadError};

/// EWS/types namespace prefix `t:`.
const NS: &str = "xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" \
xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\"";

/// Fixture opt-ins under `[quirks.ews]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub stable_move_ids: bool,
    pub legacy_message_addresses: bool,
    pub partial_update_item: bool,
}

impl Quirks {
    fn message_addresses(self, element: &str) -> bool {
        element == "Message" || self.legacy_message_addresses
    }
}

#[derive(Clone)]
pub struct AppState {
    pub shared: SharedHandles,
    /// Base URL of this EWS listener (`http://127.0.0.1:PORT`), spliced
    /// into the Autodiscover `ExternalEwsUrl`. Set from the bound
    /// socket in `run.rs`; a placeholder in tests.
    pub base_url: String,
}

impl AppState {
    pub fn for_test(shared: SharedHandles) -> Self {
        Self {
            shared,
            base_url: "http://127.0.0.1:0".to_string(),
        }
    }

    pub(crate) fn fixture(&self) -> std::sync::RwLockReadGuard<'_, crate::fixture::Fixture> {
        self.shared.fixture.read().expect("fixture lock poisoned")
    }

    pub fn with_request_log(mut self, log: crate::request_log::RequestLog) -> Self {
        self.shared.request_log = log;
        self
    }
}

/// Build the EWS / Autodiscover router. Returned fully-stated
/// (`Router<()>`) so it can either be served on its own listener or
/// merged into another listener's router - the Graph one, which is
/// what `run.rs` does to make the surface reachable through the
/// harness's Graph endpoint variable.
///
/// Autodiscover is registered under both the lower-case path
/// (`/autodiscover/autodiscover.{svc,xml}`) and the capitalised one
/// real Outlook-family clients use (`/Autodiscover/Autodiscover.xml`);
/// the router matches paths case-sensitively, so a client that picks the
/// documented capitalisation would otherwise 404.
///
/// When `fixture.oauth.enforce` is true, EWS and Autodiscover requests
/// without a valid `Authorization: Bearer` header are refused before
/// dispatch. The layer lives on THIS router, not the Graph one,
/// because `run.rs` merges this router into the Graph listener after
/// Graph's own layers are applied, so Graph's bearer layer does not
/// cover the EWS paths. Owning the check here makes both mounts answer
/// identically.
///
/// The denial is the bare class status and `WWW-Authenticate`
/// challenge with an empty body (CalDAV's shape, and what Exchange
/// Online answers an OAuth client with; see
/// `crate::oauth::BearerFailure`), not a SOAP fault and not Graph's
/// JSON envelope: a SOAP client classifies the HTTP status before it
/// parses any body. The EWS client sends a bearer on both its EWS and
/// Autodiscover requests, so no route here is exempt.
pub fn router(state: AppState) -> Router {
    let shared = state.shared.clone();
    let inner = Router::new()
        .route("/autodiscover/{*path}", post(autodiscover_entry))
        .route("/Autodiscover/{*path}", post(autodiscover_entry))
        .route("/EWS/Exchange.asmx", post(ews_endpoint))
        .with_state(state);
    crate::listener::with_bearer(inner, &shared, crate::listener::empty_deny)
}

/// Resolve ownership before taking the subscription registry lock.
fn subscription_owner(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let fixture = state.fixture();
    fixture
        .oauth
        .enforce
        .then(|| crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, headers))
}

/// Wrap an operation-response fragment in the SOAP envelope + emit as
/// `text/xml`. Every EWS / Autodiscover response goes through here.
fn soap(body: &str) -> Response {
    let doc = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<s:Envelope {NS}><s:Body>{body}</s:Body></s:Envelope>"
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        doc,
    )
        .into_response()
}

/// Emit a bare (non-SOAP) XML document as `text/xml`. POX Autodiscover
/// is not SOAP - the response is a plain `<Autodiscover>` root - so it
/// bypasses [`soap`].
fn xml_doc(status: StatusCode, body: &str) -> Response {
    let doc = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>{body}");
    (
        status,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        doc,
    )
        .into_response()
}

/// A SOAP fault for an unrecognised operation.
fn fault(reason: &str) -> Response {
    let body = format!(
        "<s:Fault><faultcode>s:Client</faultcode>\
<faultstring>{}</faultstring></s:Fault>",
        xml::escape(reason)
    );
    let doc = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<s:Envelope {NS}><s:Body>{body}</s:Body></s:Envelope>"
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        doc,
    )
        .into_response()
}

fn log(state: &AppState, detail: &str) {
    state
        .shared
        .request_log
        .record("ews", detail.to_string(), serde_json::json!({}));
}

/// Deterministic opaque `ChangeKey` for one public item: a per-item
/// version that moves when THAT item changes and never because something
/// else in the store did.
///
/// The key is the item's id hash plus its literal write `revision`.
/// The id part keeps keys distinct across items; the revision part is
/// what a `NeverOverwrite` guard compares, and since it only ever grows
/// an A to B to A edit still yields a new key, which a content hash
/// would not. Ids are never reissued within a run
/// (`Fixture::mint_public_item_id`), so no two incarnations share a key.
fn item_change_key(item: &crate::fixture::PublicItem) -> String {
    format!(
        "CK-{:016x}-{}",
        xml::fnv1a64(item.id.as_bytes()),
        item.revision
    )
}

/// The `Categories`, `Flag` and (for a message) `IsRead` children the
/// read projections carry, so a write is visible on the next read.
/// Returned as (categories, flag, is_read) because the three sit at
/// different points of the EWS `ItemType` / `MessageType` sequence:
/// Categories after DateTimeReceived, Flag after HasAttachments, IsRead
/// last. An empty category list omits the element, the shape a
/// `DeleteItemField` leaves.
fn item_state_xml(item: &crate::fixture::PublicItem, element: &str) -> (String, String, String) {
    let categories = if item.categories.is_empty() {
        String::new()
    } else {
        let strings: String = item
            .categories
            .iter()
            .map(|c| format!("<t:String>{}</t:String>", xml::escape(c)))
            .collect();
        format!("<t:Categories>{strings}</t:Categories>")
    };
    let status = if item.flagged {
        "Flagged"
    } else {
        "NotFlagged"
    };
    let flag = format!("<t:Flag><t:FlagStatus>{status}</t:FlagStatus></t:Flag>");
    let is_read = if element == "Message" {
        format!("<t:IsRead>{}</t:IsRead>", item.is_read)
    } else {
        String::new()
    };
    (categories, flag, is_read)
}

/// Per-folder `ChangeKey`, same rationale as [`item_change_key`]: a
/// hash of the folder's own properties.
fn folder_change_key(folder: &crate::fixture::PublicFolder) -> String {
    // Keep the metadata encoding used before typed items lived on the folder.
    let metadata = format!(
        "PublicFolder {{ id: {:?}, display_name: {:?}, parent_id: {:?}, folder_class: {:?}, effective_rights: {:?} }}",
        folder.id,
        folder.display_name,
        folder.parent_id,
        folder.folder_class,
        folder.effective_rights,
    );
    format!("CK-{:016x}", xml::fnv1a64(metadata.as_bytes()))
}

/// `ChangeKey` for a folder reference by id (a `ParentFolderId`): the
/// folder's own key, or a fixed key for the synthetic
/// `publicfoldersroot`, which has no fixture properties to hash.
fn folder_ref_change_key(fixture: &crate::fixture::Fixture, id: &str) -> String {
    fixture
        .public_folder(id)
        .map_or_else(|| "CK-root".to_string(), folder_change_key)
}

/// The GUID of the one synthetic public-folder mailbox that holds both
/// the public-folder hierarchy and every public folder's content. Real
/// Exchange Online names each folder's content mailbox by GUID in the
/// folder's `PR_REPLICA_LIST` (0x6698); a client resolves
/// `<guid>@<domain>` through Autodiscover `AutoDiscoverSMTPAddress` to
/// the mailbox's SMTP address and routes content ops there. One mailbox
/// is what a small tenant has; the value is arbitrary but fixed.
pub const PUBLIC_FOLDER_MAILBOX_GUID: &str = "5AE4B1D2-0000-4000-8000-5AE4B1D20001";

/// SMTP local part of the synthetic public-folder mailbox. The domain is
/// whichever one the asking client used (`<local>@<its domain>`).
pub const PUBLIC_FOLDER_MAILBOX_LOCAL: &str = "PFMailbox1";

/// `PR_REPLICA_LIST` bytes: each replica GUID as an ASCII
/// `{GUID}` string, NUL-terminated (the binary shape a client decodes).
fn replica_list_bytes() -> Vec<u8> {
    let mut out = format!("{{{PUBLIC_FOLDER_MAILBOX_GUID}}}").into_bytes();
    out.push(0);
    out
}

// ── Autodiscover ────────────────────────────────────────────────────

/// The four canonical Autodiscover paths (lower-case and the capitalised
/// spelling Outlook-family clients use).
const CANONICAL_AUTODISCOVER: [&str; 4] = [
    "/autodiscover/autodiscover.svc",
    "/Autodiscover/Autodiscover.svc",
    "/autodiscover/autodiscover.xml",
    "/Autodiscover/Autodiscover.xml",
];

/// Every Autodiscover request, on any path under `/autodiscover/` or
/// `/Autodiscover/`.
///
/// Served paths are the canonical four plus every relative path a
/// fixture `[[autodiscover_redirect]]` row names as its `endpoint` or
/// `redirect_url` (a redirect target must answer, or the chain never
/// reaches its settings); anything else is a bare 404. The dialect comes
/// from the body - a `GetUserSettingsRequestMessage` is SOAP, an
/// `Autodiscover` root is POX - because a redirect URL need not end in
/// `.svc` / `.xml`; only a body that selects neither falls back to the
/// path (`.xml` gives the POX error document, anything else a SOAP
/// fault). A row matching the asked mailbox at this path answers a
/// redirect (an exact `endpoint` row beats a row with none, which only
/// matches the canonical paths); otherwise the path answers settings
/// built from this mount's base URL.
async fn autodiscover_entry(
    State(state): State<AppState>,
    uri: http::Uri,
    body: String,
) -> Response {
    let path = uri.path();
    let canonical = CANONICAL_AUTODISCOVER.contains(&path);
    let soap_body = xml::has_element(&body, "GetUserSettingsRequestMessage");
    let pox_body = !soap_body && xml::has_element(&body, "Autodiscover");
    let pox = pox_body || (!soap_body && path.to_ascii_lowercase().ends_with(".xml"));
    let detail = match (canonical, pox) {
        (true, false) => "POST /autodiscover/autodiscover.svc".to_string(),
        (true, true) => "POST /autodiscover/autodiscover.xml".to_string(),
        (false, _) => format!("POST {path}"),
    };
    log(&state, &detail);
    let redirect = {
        let fixture = state.fixture();
        let rows = &fixture.discovery.autodiscover_redirects;
        let served = canonical
            || rows.iter().any(|r| {
                r.endpoint.as_deref() == Some(path)
                    || matches!(&r.target, crate::fixture::AutodiscoverTarget::Url(u) if u == path)
            });
        if !served {
            return StatusCode::NOT_FOUND.into_response();
        }
        let asked = if pox {
            xml::element_text(&body, "EMailAddress")
        } else {
            xml::element_text(&body, "Mailbox")
        }
        .unwrap_or_default();
        let asked = asked.trim();
        let matches =
            |r: &&crate::fixture::AutodiscoverRedirect| r.mailbox.eq_ignore_ascii_case(asked);
        rows.iter()
            .filter(matches)
            .find(|r| r.endpoint.as_deref() == Some(path))
            .or_else(|| {
                rows.iter()
                    .filter(matches)
                    .find(|r| r.endpoint.is_none() && canonical)
            })
            .map(|r| r.target.clone())
    };
    if let Some(target) = redirect.filter(|_| soap_body || pox_body) {
        return autodiscover_redirect(&state, &target, pox);
    }
    if pox {
        autodiscover_pox(&state, &body)
    } else {
        autodiscover(&state, &body)
    }
}

/// A redirect answer. SOAP carries it at the user level under a
/// response-level `NoError` (how Exchange sends it, and the level the client
/// reads first); POX as the `Account` `Action`.
fn autodiscover_redirect(
    state: &AppState,
    target: &crate::fixture::AutodiscoverTarget,
    pox: bool,
) -> Response {
    use crate::fixture::AutodiscoverTarget;
    let (code, action, element, value) = match target {
        AutodiscoverTarget::Address(a) => {
            ("RedirectAddress", "redirectAddr", "RedirectAddr", a.clone())
        }
        AutodiscoverTarget::Url(u) if u.starts_with('/') => (
            "RedirectUrl",
            "redirectUrl",
            "RedirectUrl",
            format!("{}{u}", state.base_url),
        ),
        AutodiscoverTarget::Url(u) => ("RedirectUrl", "redirectUrl", "RedirectUrl", u.clone()),
    };
    let value = xml::escape(&value);
    if pox {
        return xml_doc(
            StatusCode::OK,
            &format!(
                "<Autodiscover xmlns=\"{POX_NS}\"><Response xmlns=\"{POX_OUTLOOK_NS}\">\
<Account><AccountType>email</AccountType><Action>{action}</Action>\
<{element}>{value}</{element}></Account></Response></Autodiscover>"
            ),
        );
    }
    soap(&format!(
        "<GetUserSettingsResponseMessage \
xmlns=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<Response xmlns:a=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<a:ErrorCode>NoError</a:ErrorCode><a:ErrorMessage/>\
<a:UserResponses><a:UserResponse>\
<a:ErrorCode>{code}</a:ErrorCode><a:ErrorMessage>Redirect</a:ErrorMessage>\
<a:RedirectTarget>{value}</a:RedirectTarget>\
<a:UserSettingErrors/><a:UserSettings/>\
</a:UserResponse></a:UserResponses></Response>\
</GetUserSettingsResponseMessage>"
    ))
}

fn autodiscover(state: &AppState, body: &str) -> Response {
    if !xml::has_element(body, "GetUserSettingsRequestMessage") {
        return fault("unsupported Autodiscover request");
    }
    let ews_url = format!("{}/EWS/Exchange.asmx", state.base_url);
    // GetUserSettings response: NoError + the ExternalEwsUrl a client
    // needs to bind to the mock (always, requested or not, so a client
    // that autodiscovers binds back here), plus the public-folder
    // routing settings when requested:
    // - `PublicFolderInformation`: the hierarchy mailbox SMTP.
    // - `AutoDiscoverSMTPAddress`: the mailbox's real SMTP. For the
    //   synthetic replica address `<PF mailbox GUID>@<domain>` (built
    //   from a GetFolder `PR_REPLICA_LIST`) that is the public-folder
    //   mailbox; for anything else it is the asked address itself.
    // Settings the mock does not model (CasVersion, InternalRpcClient
    // Server, ...) are omitted rather than reported as errors.
    let mailbox = xml::element_text(body, "Mailbox").unwrap_or_default();
    let domain = mailbox
        .rsplit_once('@')
        .map(|(_, d)| d.to_string())
        .unwrap_or_default();
    let pf_mailbox = format!("{PUBLIC_FOLDER_MAILBOX_LOCAL}@{domain}");
    let requested = xml::all_element_text(body, "Setting");
    let mut settings = vec![("ExternalEwsUrl".to_string(), ews_url)];
    for name in &requested {
        let value = match name.as_str() {
            "PublicFolderInformation" if !domain.is_empty() => pf_mailbox.clone(),
            "AutoDiscoverSMTPAddress" => {
                let local = mailbox
                    .rsplit_once('@')
                    .map_or("", |(l, _)| l)
                    .trim_matches(['{', '}']);
                if local.eq_ignore_ascii_case(PUBLIC_FOLDER_MAILBOX_GUID) {
                    pf_mailbox.clone()
                } else {
                    mailbox.clone()
                }
            }
            _ => continue,
        };
        settings.push((name.clone(), value));
    }
    let settings_xml: String = settings
        .iter()
        .map(|(name, value)| {
            format!(
                "<a:UserSetting i:type=\"a:StringSetting\" \
xmlns:i=\"http://www.w3.org/2001/XMLSchema-instance\">\
<a:Name>{}</a:Name><a:Value>{}</a:Value></a:UserSetting>",
                xml::escape(name),
                xml::escape(value)
            )
        })
        .collect();
    let inner = format!(
        "<GetUserSettingsResponseMessage \
xmlns=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<Response xmlns:a=\"http://schemas.microsoft.com/exchange/2010/Autodiscover\">\
<a:ErrorCode>NoError</a:ErrorCode><a:ErrorMessage/>\
<a:UserResponses><a:UserResponse>\
<a:ErrorCode>NoError</a:ErrorCode><a:ErrorMessage/>\
<a:RedirectTarget xsi:nil=\"true\" \
xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"/>\
<a:UserSettingErrors/>\
<a:UserSettings>{settings_xml}</a:UserSettings>\
</a:UserResponse></a:UserResponses></Response>\
</GetUserSettingsResponseMessage>"
    );
    soap(&inner)
}

// ── POX Autodiscover ────────────────────────────────────────────────

/// POX Autodiscover response namespaces. The outer `Autodiscover`
/// element sits in the response schema; the inner `Response` switches
/// the default namespace to the Outlook response schema, and every
/// descendant inherits it (which is why none of the inner elements
/// carry a prefix).
const POX_NS: &str = "http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006";
const POX_OUTLOOK_NS: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a";

/// Synthetic Exchange legacy distinguished name for an account. Real
/// Autodiscover carries one per mailbox and clients echo it back when
/// binding a delegate mailbox; the value is opaque, so we derive it
/// from the fixture account id to keep it deterministic.
fn legacy_dn(account_id: &str) -> String {
    format!("/o=saehrimnir/ou=Exchange Administrative Group/cn=Recipients/cn={account_id}")
}

/// `host:port` of this mount's base URL, used for the POX `<Server>`
/// elements. Falls back to the whole base URL if it carries no scheme.
fn server_host(base_url: &str) -> &str {
    base_url
        .strip_prefix("https://")
        .or_else(|| base_url.strip_prefix("http://"))
        .unwrap_or(base_url)
}

/// `POST /autodiscover/autodiscover.xml` - POX Autodiscover.
///
/// This is the delegate / shared-mailbox discovery channel, distinct
/// from the SOAP `GetUserSettings` endpoint above. The request names a
/// mailbox (`<EMailAddress>`); the response describes that user's own
/// EXCH protocol binding plus an `AlternativeMailboxes` block listing
/// every *other* declared account, which is how a client performing
/// delegate discovery finds the shared mailboxes it should also open.
///
/// Deviation from the published POX schema, deliberate: real POX emits
/// repeated bare `<AlternativeMailbox>` children of `<Account>` with no
/// container element. We wrap them in an `<AlternativeMailboxes>`
/// container (the name the SOAP `AlternateMailboxes` setting uses) so
/// a consumer can key off either the container or the individual
/// entries; a parser that walks by local name finds the entries
/// unchanged.
fn autodiscover_pox(state: &AppState, body: &str) -> Response {
    if !xml::has_element(body, "Autodiscover") {
        // POX signals a bad request in-band, not with a SOAP fault.
        let err = format!(
            "<Autodiscover xmlns=\"{POX_NS}\"><Response>\
<Error Time=\"00:00:00.0000000\" Id=\"0\">\
<ErrorCode>600</ErrorCode><Message>Invalid Request</Message>\
<DebugData/></Error></Response></Autodiscover>"
        );
        return xml_doc(StatusCode::BAD_REQUEST, &err);
    }

    let requested = xml::element_text(body, "EMailAddress").unwrap_or_default();
    let ews_url = format!("{}/EWS/Exchange.asmx", state.base_url);
    let server = server_host(&state.base_url).to_string();
    let fixture = state.fixture();

    // The requesting mailbox: the declared account whose name matches
    // `<EMailAddress>` (case-insensitively, as SMTP addresses are), or
    // the primary when the request names nobody we know. Everyone else
    // becomes an alternative mailbox.
    let user = fixture
        .accounts
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(requested.trim()))
        .unwrap_or_else(|| fixture.primary_account());

    let mut alternatives = String::new();
    for acct in fixture.accounts.iter().filter(|a| a.id != user.id) {
        // `Type` distinguishes a delegate mailbox from an archive.
        // Every non-requesting account is staged as a delegate: the
        // fixture has no archive concept.
        alternatives.push_str(&format!(
            "<AlternativeMailbox><Type>Delegate</Type>\
<DisplayName>{name}</DisplayName>\
<SmtpAddress>{name}</SmtpAddress>\
<OwnerSmtpAddress>{name}</OwnerSmtpAddress>\
<LegacyDN>{dn}</LegacyDN>\
<Server>{server}</Server></AlternativeMailbox>",
            name = xml::escape(&acct.name),
            dn = xml::escape(&legacy_dn(&acct.id)),
            server = xml::escape(&server),
        ));
    }

    let doc = format!(
        "<Autodiscover xmlns=\"{POX_NS}\">\
<Response xmlns=\"{POX_OUTLOOK_NS}\">\
<User><DisplayName>{name}</DisplayName>\
<EMailAddress>{name}</EMailAddress>\
<LegacyDN>{dn}</LegacyDN></User>\
<Account><AccountType>email</AccountType><Action>settings</Action>\
<Protocol><Type>EXCH</Type><Server>{server}</Server>\
<ServerDN>{dn}</ServerDN>\
<EwsUrl>{ews}</EwsUrl><EmwsUrl>{ews}</EmwsUrl>\
<OABUrl>{base}/OAB/</OABUrl></Protocol>\
<AlternativeMailboxes>{alternatives}</AlternativeMailboxes>\
</Account></Response></Autodiscover>",
        name = xml::escape(&user.name),
        dn = xml::escape(&legacy_dn(&user.id)),
        server = xml::escape(&server),
        ews = xml::escape(&ews_url),
        base = xml::escape(&state.base_url),
    );
    xml_doc(StatusCode::OK, &doc)
}

// ── EWS operation dispatch ──────────────────────────────────────────

async fn ews_endpoint(State(state): State<AppState>, headers: HeaderMap, body: String) -> Response {
    // Priority order matters: check `Unsubscribe` and
    // `GetStreamingEvents` before `Subscribe` so the substring
    // `Subscribe` inside `Unsubscribe` doesn't misroute (the xml helper
    // already anchors on `<`/`:`, but ordering keeps intent explicit).
    // The write operations go first: their bodies carry `ItemId` /
    // `FolderId` children whose names the read checks below would not
    // confuse, but `UpdateItem` must precede `DeleteItem` because an
    // UpdateItem body carries `DeleteItemField` blocks (the anchored
    // match already rejects `DeleteItemField` for `DeleteItem`; the order
    // keeps that intent explicit).
    if xml::has_element(&body, "UpdateItem") {
        log(&state, "POST /EWS UpdateItem");
        update_item(&state, &body)
    } else if xml::has_element(&body, "DeleteItem") {
        log(&state, "POST /EWS DeleteItem");
        delete_item(&state, &body)
    } else if xml::has_element(&body, "MoveItem") {
        log(&state, "POST /EWS MoveItem");
        move_item(&state, &body)
    } else if xml::has_element(&body, "FindFolder") {
        log(&state, "POST /EWS FindFolder");
        find_folder(&state, &body)
    } else if xml::has_element(&body, "GetFolder") {
        log(&state, "POST /EWS GetFolder");
        get_folder(&state, &body)
    } else if xml::has_element(&body, "FindItem") {
        log(&state, "POST /EWS FindItem");
        find_item(&state, &body)
    } else if xml::has_element(&body, "GetAttachment") {
        log(&state, "POST /EWS GetAttachment");
        get_attachment(&state, &body)
    } else if xml::has_element(&body, "GetItem") {
        log(&state, "POST /EWS GetItem");
        get_item(&state, &body)
    } else if xml::has_element(&body, "Unsubscribe") {
        log(&state, "POST /EWS Unsubscribe");
        unsubscribe(&state, &headers, &body)
    } else if xml::has_element(&body, "GetStreamingEvents") {
        log(&state, "POST /EWS GetStreamingEvents");
        get_streaming_events(&state, &headers, &body)
    } else if xml::has_element(&body, "Subscribe") {
        log(&state, "POST /EWS Subscribe");
        subscribe(&state, &headers, &body)
    } else {
        fault("unrecognised EWS operation")
    }
}

/// `FindFolder` over the public-folder tree. `Traversal="Deep"` returns
/// the whole tree; `Shallow` (default) returns the children of the
/// named parent - `DistinguishedFolderId Id="publicfoldersroot"` (or an
/// absent parent) means the top-level folders, an explicit
/// `FolderId Id="..."` means that folder's children.
fn find_folder(state: &AppState, body: &str) -> Response {
    let deep = xml::element_attr(body, "FindFolder", "Traversal").as_deref() == Some("Deep");
    let fixture = state.fixture();

    // An explicit `FolderId Id="..."` scopes to that folder's children;
    // `publicfoldersroot` / unspecified -> the top-level folders
    // (`parent_id == None`). Held at function scope so the borrow in
    // `public_folders_under` outlives the collected `folders`.
    let parent_fid = if deep {
        None
    } else {
        xml::element_attr(body, "FolderId", "Id").map(|id| xml::unescape(&id))
    };
    let folders: Vec<&crate::fixture::PublicFolder> = if deep {
        fixture.public_folders.iter().collect()
    } else {
        fixture
            .public_folders_under(parent_fid.as_deref())
            .collect()
    };

    let mut items = String::new();
    for f in &folders {
        items.push_str(&folder_xml(&fixture, f, ""));
    }
    let message = format!(
        "<m:FindFolderResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode>\
<m:RootFolder TotalItemsInView=\"{}\" IncludesLastItemInRange=\"true\">\
<t:Folders>{items}</t:Folders></m:RootFolder>\
</m:FindFolderResponseMessage>",
        folders.len(),
    );
    operation_response("FindFolder", &message)
}

/// One `<t:Folder>` element, shared by `FindFolder` and `GetFolder`.
/// Element order follows the EWS `t:FolderType` sequence: FolderId,
/// ParentFolderId, FolderClass, DisplayName, TotalCount,
/// ChildFolderCount, ExtendedProperty (`extended`, pre-rendered, empty
/// for none), EffectiveRights.
fn folder_xml(
    fixture: &crate::fixture::Fixture,
    f: &crate::fixture::PublicFolder,
    extended: &str,
) -> String {
    let total = fixture.public_items_in(&f.id).count()
        + f.pim_items
            .iter()
            .filter(|item| !item.is_instance())
            .count();
    let children = fixture.public_folders_under(Some(&f.id)).count();
    // A top-level public folder hangs off the synthetic root.
    let parent_id = f.parent_id.as_deref().unwrap_or("publicfoldersroot");
    format!(
        "<t:Folder><t:FolderId Id=\"{id}\" ChangeKey=\"{ck}\"/>\
<t:ParentFolderId Id=\"{pid}\" ChangeKey=\"{pck}\"/>\
<t:FolderClass>{class}</t:FolderClass>\
<t:DisplayName>{name}</t:DisplayName>\
<t:TotalCount>{total}</t:TotalCount>\
<t:ChildFolderCount>{children}</t:ChildFolderCount>{extended}{rights}</t:Folder>",
        id = xml::escape(&f.id),
        ck = folder_change_key(f),
        pid = xml::escape(parent_id),
        pck = folder_ref_change_key(fixture, parent_id),
        class = xml::escape(&f.folder_class),
        name = xml::escape(&f.display_name),
        rights = effective_rights_xml(&f.effective_rights),
    )
}

/// `GetFolder` over the public-folder tree. The client calls it once per
/// discovered public folder, with the folder's `FolderId` and an
/// `AdditionalProperties` block naming `PR_REPLICA_LIST`
/// (`ExtendedFieldURI PropertyTag="0x6698" PropertyType="Binary"`), to
/// learn which content mailbox holds the folder's items. The replica
/// list is emitted only when that property is requested, as real EWS
/// does; it names [`PUBLIC_FOLDER_MAILBOX_GUID`], which Autodiscover
/// `AutoDiscoverSMTPAddress` then resolves to the public-folder
/// mailbox. Each requested id gets its own response message; an unknown
/// id degrades that one to `ErrorFolderNotFound`, not the batch. The
/// distinguished `publicfoldersroot` is not a fixture folder and so
/// returns `ErrorFolderNotFound` here.
fn get_folder(state: &AppState, body: &str) -> Response {
    let ids: Vec<String> = xml::all_element_attr(body, "FolderId", "Id")
        .iter()
        .map(|id| xml::unescape(id))
        .collect();
    let wants_replica = xml::all_element_attr(body, "ExtendedFieldURI", "PropertyTag")
        .iter()
        .any(|t| t.eq_ignore_ascii_case("0x6698"));
    let fixture = state.fixture();

    let extended = if wants_replica {
        format!(
            "<t:ExtendedProperty>\
<t:ExtendedFieldURI PropertyTag=\"0x6698\" PropertyType=\"Binary\"/>\
<t:Value>{}</t:Value></t:ExtendedProperty>",
            xml::base64_standard(&replica_list_bytes())
        )
    } else {
        String::new()
    };

    let mut messages = String::new();
    for id in &ids {
        match fixture.public_folder(id) {
            Some(f) => messages.push_str(&format!(
                "<m:GetFolderResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode><m:Folders>{}</m:Folders>\
</m:GetFolderResponseMessage>",
                folder_xml(&fixture, f, &extended)
            )),
            None => messages.push_str(&error_message(
                "GetFolder",
                "ErrorFolderNotFound",
                Some("The specified folder could not be found in the store."),
                true,
                "<m:Folders/>",
            )),
        }
    }
    operation_response("GetFolder", &messages)
}

/// The `t:EffectiveRights` block for a public folder - the rights the
/// calling client holds on it, staged per folder in the fixture
/// (`[[public_folder]] effective_rights`). A read-only folder reports
/// `Read` alone; a writable one turns on the create / modify / delete
/// bits. Child order follows the EWS `EffectiveRightsType` sequence.
fn effective_rights_xml(r: &crate::fixture::EffectiveRights) -> String {
    format!(
        "<t:EffectiveRights>\
<t:CreateAssociated>{}</t:CreateAssociated>\
<t:CreateContents>{}</t:CreateContents>\
<t:CreateHierarchy>{}</t:CreateHierarchy>\
<t:Delete>{}</t:Delete>\
<t:Modify>{}</t:Modify>\
<t:Read>{}</t:Read>\
<t:ViewPrivateItems>{}</t:ViewPrivateItems>\
</t:EffectiveRights>",
        r.create_associated,
        r.create_contents,
        r.create_hierarchy,
        r.delete,
        r.modify,
        r.read,
        r.view_private_items,
    )
}

/// Resolve the public folder once before choosing its FindItem projection.
fn find_item(state: &AppState, body: &str) -> Response {
    let invalid = |why: &str| find_item_error("ErrorInvalidRequest", why);
    let op = match item_read::operation(body, "FindItem") {
        Ok(op) => op,
        Err(why) => return invalid(&why),
    };
    let folder_id = match item_read::parent_folder_id(&op) {
        Ok(id) => id,
        Err(why) => return invalid(&why),
    };
    let fixture = state.fixture();
    let folder = match public_read::folder(&fixture, folder_id) {
        Ok(folder) => folder,
        Err(ReadError::Missing) => {
            return find_item_error("ErrorFolderNotFound", "no such public folder");
        }
        Err(ReadError::Denied) => {
            return find_item_error(DENIED_CODE, DENIED_MESSAGE);
        }
    };
    let class = &folder.folder_class;
    let typed_folder = crate::fixture::public_pim::is_folder_class(class, "IPF.Appointment")
        || crate::fixture::public_pim::is_folder_class(class, "IPF.Contact");
    if op
        .children_named(item_read::MESSAGES, "CalendarView")
        .next()
        .is_some()
        || (typed_folder && fixture.public_items_in(folder_id).next().is_none())
    {
        return public_pim::find(folder, &op);
    }
    public_mail::find(&fixture, folder, &op).unwrap_or_else(|why| invalid(&why))
}

/// The `t:ItemClass` and wire element for an item in a folder of the given
/// `FolderClass`. The fixture's `[[public_item]]` carries no class of its
/// own, so it inherits its folder's: `IPF.<X>` maps to `IPM.<X>` (anything
/// else is `IPM.Note`). The class is load-bearing, not cosmetic: the
/// consumer admits a public item to the mail path only when its
/// `ItemClass` is a mail class AND its wire element is a message type, and
/// an omitted `ItemClass` reads as an empty, non-mail class - every item
/// is then dropped as unhandled with nothing but a support-only warning.
fn item_class_for(folder_class: &str) -> (String, &'static str) {
    let class = match folder_class.strip_prefix("IPF.") {
        Some(rest) if !rest.is_empty() => format!("IPM.{rest}"),
        _ => "IPM.Note".to_string(),
    };
    let element = if class == "IPM.Appointment" || class.starts_with("IPM.Appointment.") {
        "CalendarItem"
    } else if class == "IPM.Contact" || class.starts_with("IPM.Contact.") {
        "Contact"
    } else {
        "Message"
    };
    (class, element)
}

/// The `t:Body` element for a public item. `body_html` wins when the
/// fixture stages one (real Exchange serves the richest body it holds
/// and the client asks for HTML); otherwise the plain-text body. The
/// HTML is emitted escaped as element text, matching how EWS carries
/// an HTML body inside the SOAP document.
fn body_xml(item: &crate::fixture::PublicItem) -> String {
    match &item.body_html {
        Some(html) => format!("<t:Body BodyType=\"HTML\">{}</t:Body>", xml::escape(html)),
        None => format!(
            "<t:Body BodyType=\"Text\">{}</t:Body>",
            xml::escape(&item.body_text)
        ),
    }
}

/// The `t:Attachments` block for a public item: metadata only (name,
/// content type, size, inline-ness). The bytes are deliberately
/// absent, because a client fetches them with `GetAttachment`. That is
/// the split real EWS makes, and the one the consumer's hydration path
/// follows. Returns the empty string when the item carries no
/// attachments, so the element is omitted entirely rather than emitted
/// empty.
fn attachments_xml(item: &crate::fixture::PublicItem) -> String {
    if item.attachments.is_empty() {
        return String::new();
    }
    let mut inner = String::new();
    for att in &item.attachments {
        let content_id = match &att.cid {
            Some(cid) => format!("<t:ContentId>{}</t:ContentId>", xml::escape(cid)),
            None => String::new(),
        };
        inner.push_str(&format!(
            "<t:FileAttachment><t:AttachmentId Id=\"{}\"/>\
<t:Name>{}</t:Name>\
<t:ContentType>{}</t:ContentType>{content_id}\
<t:Size>{}</t:Size>\
<t:IsInline>{}</t:IsInline></t:FileAttachment>",
            xml::escape(&att.blob_id),
            xml::escape(&att.name),
            xml::escape(&att.content_type),
            att.size,
            att.disposition == crate::fixture::Disposition::Inline,
        ));
    }
    format!("<t:Attachments>{inner}</t:Attachments>")
}

/// `GetItem` - hydrate full item bodies by id. Each requested `ItemId`
/// gets its own response message; an unknown id degrades that one
/// message to `ErrorItemNotFound` rather than failing the batch.
///
/// The projection carries everything a reading pane needs: the staged
/// body (HTML when the fixture declares one, else text) plus the
/// attachment metadata. Attachment *bytes* come from `GetAttachment`.
fn get_item(state: &AppState, body: &str) -> Response {
    use item_read::{GetRequest, ItemSelector, Shape};
    use public_read::Item;

    let request = GetRequest::read(body);
    let fixture = state.fixture();
    let (shape, selectors) = match request {
        Ok(request) => (request.shape, request.ids),
        Err(why) => {
            let ids: Vec<_> = xml::all_element_attr(body, "ItemId", "Id")
                .iter()
                .map(|id| xml::unescape(id))
                .collect();
            if xml::has_element(body, "RecurringMasterItemId")
                || ids.iter().any(|id| fixture.public_pim_item(id).is_some())
            {
                return operation_response("GetItem", &get_item_error("ErrorInvalidRequest", &why));
            }
            // Keep the tolerant legacy mail-item grammar for older harness bodies.
            (
                Shape::default(),
                ids.into_iter().map(ItemSelector::Item).collect(),
            )
        }
    };

    let mut messages = String::new();
    for selector in &selectors {
        match public_read::item(&fixture, selector) {
            Ok(Item::Pim(item)) => messages.push_str(&public_pim::get(item, &shape)),
            Ok(Item::Mail(folder, it)) => {
                let (class, element) = item_class_for(&folder.folder_class);
                let message_addresses = if fixture.quirks.ews.message_addresses(element) {
                    let recipients: String = it
                        .to
                        .iter()
                        .map(|a| {
                            format!(
                                "<t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox>",
                                xml::escape(&a.email)
                            )
                        })
                        .collect();
                    format!(
                        "<t:ToRecipients>{recipients}</t:ToRecipients>\
<t:From><t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox></t:From>",
                        xml::escape(&it.from.email)
                    )
                } else {
                    String::new()
                };
                let (categories, flag, is_read) = item_state_xml(it, element);
                // Child order follows the EWS ItemType then MessageType
                // sequence: ... Subject, Body, Attachments,
                // DateTimeReceived, Categories, DateTimeCreated, HasAttachments, Flag,
                // then ToRecipients, From, IsRead.
                messages.push_str(&format!(
                    "<m:GetItemResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode><m:Items><t:{element}>\
<t:ItemId Id=\"{}\" ChangeKey=\"{ck}\"/>\
<t:ParentFolderId Id=\"{}\" ChangeKey=\"{pck}\"/>\
<t:ItemClass>{}</t:ItemClass>\
<t:Subject>{}</t:Subject>\
{body}{attachments}\
{received}{categories}{created}\
<t:HasAttachments>{has_attachments}</t:HasAttachments>{flag}\
{message_addresses}{is_read}</t:{element}></m:Items></m:GetItemResponseMessage>",
                    xml::escape(&it.id),
                    xml::escape(&it.folder_id),
                    xml::escape(&class),
                    xml::escape(&it.subject),
                    received = public_mail::timestamp_xml("DateTimeReceived", it.received_at),
                    created = public_mail::timestamp_xml("DateTimeCreated", it.created_at),
                    ck = item_change_key(it),
                    pck = folder_change_key(folder),
                    body = body_xml(it),
                    attachments = attachments_xml(it),
                    has_attachments = !it.attachments.is_empty(),
                ));
            }
            Err(ReadError::Denied) => {
                messages.push_str(&get_item_error(DENIED_CODE, DENIED_MESSAGE));
            }
            Err(ReadError::Missing) => messages.push_str(&match selector {
                ItemSelector::Master(_) => {
                    get_item_error("ErrorItemNotFound", "recurring master not found")
                }
                ItemSelector::Invalid => {
                    get_item_error("ErrorInvalidIdMalformed", "invalid item selector")
                }
                ItemSelector::Item(_) => get_item_error("ErrorItemNotFound", "item not found"),
            }),
        }
    }
    operation_response("GetItem", &messages)
}

fn get_item_error(code: &str, why: &str) -> String {
    // ItemInfoResponseMessageType requires the container even on refusal.
    error_message("GetItem", code, Some(why), false, "<m:Items/>")
}

/// `GetAttachment` - serve attachment bytes by `AttachmentId`. This is
/// the second half of the hydration split: `GetItem` hands the client
/// attachment metadata, `GetAttachment` hands it the content, base64'd
/// into `<t:Content>`.
///
/// EWS addresses an attachment by id alone (no item context), so the
/// loader enforces org-wide uniqueness of public attachment blob ids.
/// An unknown id degrades that one response message to
/// `ErrorInvalidAttachmentId` rather than failing the batch, matching
/// `GetItem`'s per-item error behaviour.
fn get_attachment(state: &AppState, body: &str) -> Response {
    let ids: Vec<String> = xml::all_element_attr(body, "AttachmentId", "Id")
        .iter()
        .map(|id| xml::unescape(id))
        .collect();
    let fixture = state.fixture();

    let mut messages = String::new();
    for id in &ids {
        match public_read::attachment(&fixture, id) {
            Ok(att) => {
                let content_id = match &att.cid {
                    Some(cid) => format!("<t:ContentId>{}</t:ContentId>", xml::escape(cid)),
                    None => String::new(),
                };
                messages.push_str(&format!(
                    "<m:GetAttachmentResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode><m:Attachments><t:FileAttachment>\
<t:AttachmentId Id=\"{}\"/>\
<t:Name>{}</t:Name>\
<t:ContentType>{}</t:ContentType>{content_id}\
<t:Size>{}</t:Size>\
<t:IsInline>{}</t:IsInline>\
<t:Content>{}</t:Content>\
</t:FileAttachment></m:Attachments></m:GetAttachmentResponseMessage>",
                    xml::escape(&att.blob_id),
                    xml::escape(&att.name),
                    xml::escape(&att.content_type),
                    att.size,
                    att.disposition == crate::fixture::Disposition::Inline,
                    xml::base64_standard(&att.data),
                ));
            }
            Err(error) => {
                let (code, why) = match error {
                    ReadError::Missing => ("ErrorInvalidAttachmentId", "attachment not found"),
                    ReadError::Denied => (DENIED_CODE, DENIED_MESSAGE),
                };
                messages.push_str(&error_message(
                    "GetAttachment",
                    code,
                    Some(why),
                    false,
                    "<m:Attachments/>",
                ));
            }
        }
    }
    operation_response("GetAttachment", &messages)
}

// ── Public-item writes ──────────────────────────────────────────────
//
// `UpdateItem` / `DeleteItem` / `MoveItem` over public items: the write
// set Bifrost's Graph account client sends: read state, flag and categories,
// hard delete, and move with ReturnNewItemIds. Each requested item gets its
// own response message in request order.
//
// Scope is public MAIL: an item whose folder projects to anything but
// an `IPM.Note` class is refused `ErrorInvalidOperation`, because the client
// admits only mail items to these writes and its reply parser rejects a
// calendar or contact element inside `Items`. A move must keep the
// item's projected class (the mock derives class from the folder, so a
// move between folders of different classes would silently re-class
// it); one that would not is `ErrorMoveCopyFailed`.
//
// The folder's `EffectiveRights` are enforced, not just reported:
// `Modify` for an update, `Delete` for a delete, `Delete` on the source
// plus `CreateContents` on the destination for a move. A denial is
// `ErrorAccessDenied`, kept distinct from `ErrorItemNotFound` (the client
// treats the latter as ambiguous for UpdateItem and DeleteItem). Deleting
// an absent id returns `ErrorItemNotFound` in the mock.
//
// Writes land on the fixture under the write guard with no change-log
// transition: public items belong to no account, so no account state
// token, delta walk or push channel covers them. The client polls with
// FindItem and GetItem and excludes public folders in push dispatch.
// POST /test/fixture/reset rewinds writes with the rest of the image.

/// An EWS write's per-item error response message. `items` adds the
/// empty `m:Items` UpdateItem / MoveItem carry on error; DeleteItem has
/// none.
fn write_error(op: &str, code: &str, text: &str, items: bool) -> String {
    let children = if items { "<m:Items/>" } else { "" };
    error_message(op, code, Some(text), true, children)
}

fn operation_response(op: &str, messages: &str) -> Response {
    soap(&format!(
        "<m:{op}Response><m:ResponseMessages>{messages}</m:ResponseMessages></m:{op}Response>"
    ))
}

/// Whether `item` is inside the public-mail write scope (see the section
/// comment). Returns its projected `(class, element)` when it is.
fn writable_mail(
    fixture: &crate::fixture::Fixture,
    item: &crate::fixture::PublicItem,
) -> Option<(String, &'static str)> {
    let folder = fixture.public_folder(&item.folder_id)?;
    let (class, element) = item_class_for(&folder.folder_class);
    (element == "Message" && (class == "IPM.Note" || class.starts_with("IPM.Note.")))
        .then_some((class, element))
}

/// One field edit of an `UpdateItem` `ItemChange`.
#[derive(Debug)]
enum FieldEdit {
    Read(bool),
    Flag(bool),
    Categories(Vec<String>),
}

/// A set writes exactly one property, nested under the corresponding
/// item type. Do not pick a value out of an unrelated descendant.
fn parse_set_field(uri: &str, item: &Element) -> Result<FieldEdit, &'static str> {
    if !item.text.trim().is_empty() {
        return Err("expected an item property");
    }
    let [value] = item.children.as_slice() else {
        return Err("SetItemField needs one property");
    };
    match uri {
        "message:IsRead" if item.is(TYPES, "Message") && value.is(TYPES, "IsRead") => {
            match value.pcdata().map(str::trim) {
                Ok("true" | "1") => Ok(FieldEdit::Read(true)),
                Ok("false" | "0") => Ok(FieldEdit::Read(false)),
                _ => Err("IsRead must be an xs:boolean"),
            }
        }
        "item:Flag" if item.is(TYPES, "Item") && value.is(TYPES, "Flag") => {
            let [status] = value.children.as_slice() else {
                return Err("Flag needs one FlagStatus");
            };
            if !status.is(TYPES, "FlagStatus") || !value.text.trim().is_empty() {
                return Err("unsupported Flag property");
            }
            match status.pcdata().map(str::trim) {
                Ok("Flagged") => Ok(FieldEdit::Flag(true)),
                Ok("NotFlagged") => Ok(FieldEdit::Flag(false)),
                _ => Err("FlagStatus must be Flagged or NotFlagged"),
            }
        }
        "item:Categories" if item.is(TYPES, "Item") && value.is(TYPES, "Categories") => {
            if !value.text.trim().is_empty() {
                return Err("expected a list of category strings");
            }
            let mut categories = Vec::new();
            for name in &value.children {
                if !name.is(TYPES, "String") || !name.children.is_empty() {
                    return Err("Categories must contain only strings");
                }
                categories.push(name.text.clone());
            }
            Ok(FieldEdit::Categories(categories))
        }
        _ => Err("unsupported SetItemField"),
    }
}

/// Only direct children of Updates can contribute edits. Even when skipping
/// unknown actions, validate every recognized edit before applying any.
fn parse_item_change(
    change: &Element,
    partial: bool,
) -> Result<(&Element, Vec<FieldEdit>), &'static str> {
    let [id, updates] = change.children.as_slice() else {
        return Err("expected ItemId and Updates");
    };
    if !change.is(TYPES, "ItemChange") || !id.is(TYPES, "ItemId") || !updates.is(TYPES, "Updates") {
        return Err("expected ItemChange with ItemId and Updates");
    }
    if updates.children.is_empty() || !updates.text.trim().is_empty() {
        return Err("Updates must contain one or more field edits");
    }
    let mut edits = Vec::new();
    let mut clear_categories = false;
    for action in &updates.children {
        if partial
            && action.ns.as_deref() == Some(TYPES)
            && !matches!(action.local.as_str(), "SetItemField" | "DeleteItemField")
        {
            continue;
        }
        let Some((field, values)) = action.children.split_first() else {
            return Err("missing field path");
        };
        if !action.text.trim().is_empty()
            || !field.is(TYPES, "FieldURI")
            || !field.children.is_empty()
            || !field.text.trim().is_empty()
        {
            return Err("expected a FieldURI");
        }
        let uri = field.attr("FieldURI").ok_or("missing FieldURI")?;
        match values {
            [item] if action.is(TYPES, "SetItemField") => edits.push(parse_set_field(uri, item)?),
            [] if action.is(TYPES, "DeleteItemField") && uri == "item:Categories" => {
                clear_categories = true;
            }
            _ => return Err("unsupported update action or field"),
        }
    }
    // Preserve the existing precedence of category deletion over sets.
    if clear_categories {
        edits.push(FieldEdit::Categories(Vec::new()));
    }
    if edits.is_empty() {
        return Err("Updates must contain a supported field edit");
    }
    Ok((id, edits))
}

/// `UpdateItem` - edit read state, flag and categories of public items.
///
/// `ConflictResolution="NeverOverwrite"` is a guarded write: a missing or
/// blank `ChangeKey` is `ErrorChangeKeyRequiredForWriteOperations`, a key
/// other than the item's current one is `ErrorIrresolvableConflict`
/// (the client maps that to a concurrency conflict). The client uses this
/// guard for single-category edits and sends keyless AlwaysOverwrite
/// for flag updates, which can also replace the category set. The
/// key check and the apply share one write guard. The revision (and so
/// the `ChangeKey`) advances only when the item actually changed; a
/// no-op write answers the same key. The success message echoes the item
/// id with its new key, as Exchange does.
fn update_item(state: &AppState, body: &str) -> Response {
    let invalid = |why: &str| {
        operation_response(
            "UpdateItem",
            &write_error("UpdateItem", "ErrorInvalidRequest", why, true),
        )
    };
    let op = match item_read::operation(body, "UpdateItem") {
        Ok(op) => op,
        Err(why) => return invalid(&why),
    };
    let Ok(Some(changes)) = op.sole_child(MESSAGES, "ItemChanges") else {
        return invalid("expected one ItemChanges");
    };
    if changes.children.is_empty() {
        return invalid("empty ItemChanges");
    }
    let guarded = op.attr("ConflictResolution") == Some("NeverOverwrite");
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let mut messages = String::new();
    let partial = fixture.quirks.ews.partial_update_item;
    for change in &changes.children {
        let (selector, edits) = match parse_item_change(change, partial) {
            Ok(parsed) => parsed,
            Err(why) => {
                messages.push_str(&write_error(
                    "UpdateItem",
                    "ErrorInvalidPropertySet",
                    why,
                    true,
                ));
                continue;
            }
        };
        let id = selector.attr("Id").unwrap_or_default();
        let key = selector.attr("ChangeKey");
        let Some(item) = fixture.public_item(id) else {
            let (code, why) = missing_writable_item(&fixture, id);
            messages.push_str(&write_error("UpdateItem", code, why, true));
            continue;
        };
        let Some((_, element)) = writable_mail(&fixture, item) else {
            messages.push_str(&write_error(
                "UpdateItem",
                "ErrorInvalidOperation",
                "only public mail items are writable",
                true,
            ));
            continue;
        };
        let modify = fixture
            .public_folder(&item.folder_id)
            .is_some_and(|f| f.effective_rights.modify);
        if !modify {
            messages.push_str(&write_error(
                "UpdateItem",
                "ErrorAccessDenied",
                "Modify right not held",
                true,
            ));
            continue;
        }
        if guarded {
            match key.map(str::trim) {
                None | Some("") => {
                    messages.push_str(&write_error(
                        "UpdateItem",
                        "ErrorChangeKeyRequiredForWriteOperations",
                        "NeverOverwrite requires a ChangeKey",
                        true,
                    ));
                    continue;
                }
                Some(k) if k != item_change_key(item) => {
                    messages.push_str(&write_error(
                        "UpdateItem",
                        "ErrorIrresolvableConflict",
                        "the item changed since the ChangeKey was read",
                        true,
                    ));
                    continue;
                }
                Some(_) => {}
            }
        }
        let mut next = item.clone();
        for edit in edits {
            match edit {
                FieldEdit::Read(v) => next.is_read = v,
                FieldEdit::Flag(v) => next.flagged = v,
                FieldEdit::Categories(v) => next.categories = v,
            }
        }
        if next != *item {
            let Some(rev) = next.revision.checked_add(1) else {
                messages.push_str(&write_error(
                    "UpdateItem",
                    "ErrorInternalServerError",
                    "item revision exhausted",
                    true,
                ));
                continue;
            };
            next.revision = rev;
        }
        let ck = item_change_key(&next);
        let out_id = next.id.clone();
        if let Some(slot) = fixture.public_item_mut(id) {
            *slot = next;
        }
        messages.push_str(&format!(
            "<m:UpdateItemResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode><m:Items><t:{element}>\
<t:ItemId Id=\"{}\" ChangeKey=\"{ck}\"/></t:{element}></m:Items>\
</m:UpdateItemResponseMessage>",
            xml::escape(&out_id)
        ));
    }
    operation_response("UpdateItem", &messages)
}

/// The `ItemId` ids inside the request's `ItemIds` block, decoded.
fn item_ids(body: &str) -> Vec<String> {
    xml::blocks(body, "ItemIds")
        .into_iter()
        .flat_map(|b| xml::all_element_attr(b, "ItemId", "Id"))
        .map(|id| xml::unescape(&id))
        .collect()
}

fn missing_writable_item(
    fixture: &crate::fixture::Fixture,
    id: &str,
) -> (&'static str, &'static str) {
    if fixture.public_pim_item(id).is_some() {
        (
            "ErrorInvalidOperation",
            "only public mail items are writable",
        )
    } else {
        ("ErrorItemNotFound", "item not found")
    }
}

/// `DeleteItem` - permanently remove public items (the client sends
/// `HardDelete`; every `DeleteType` is treated the same, there being no
/// recoverable-items store). The entry is retired, not removed, so its
/// id stays reserved; its payload is dropped.
fn delete_item(state: &AppState, body: &str) -> Response {
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let mut messages = String::new();
    for id in item_ids(body) {
        let Some(item) = fixture.public_item(&id) else {
            let (code, why) = missing_writable_item(&fixture, &id);
            messages.push_str(&write_error("DeleteItem", code, why, false));
            continue;
        };
        if writable_mail(&fixture, item).is_none() {
            messages.push_str(&write_error(
                "DeleteItem",
                "ErrorInvalidOperation",
                "only public mail items are writable",
                false,
            ));
            continue;
        }
        let delete = fixture
            .public_folder(&item.folder_id)
            .is_some_and(|f| f.effective_rights.delete);
        if !delete {
            messages.push_str(&write_error(
                "DeleteItem",
                "ErrorAccessDenied",
                "Delete right not held",
                false,
            ));
            continue;
        }
        if let Some(slot) = fixture.public_item_mut(&id) {
            retire(slot);
        }
        messages.push_str(
            "<m:DeleteItemResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode></m:DeleteItemResponseMessage>",
        );
    }
    operation_response("DeleteItem", &messages)
}

/// Retire a public item: hide it from every read path and drop its
/// payload, keeping only the id (which `mint_public_item_id` must keep
/// seeing so it is never reissued).
fn retire(item: &mut crate::fixture::PublicItem) {
    item.retired = true;
    item.subject.clear();
    item.to.clear();
    item.body_text.clear();
    item.body_html = None;
    item.attachments.clear();
    item.categories.clear();
    item.message = None;
}

/// `MoveItem` - move public items to another public folder.
///
/// Exchange gives a moved item a new id; so does the mock, minting a
/// `pubitem-N` that no item has held this run and retiring the source
/// entry. With `ReturnNewItemIds` the new id comes back in `Items`
/// (the client records it as the replacement); without it `Items` is empty.
/// A move into the folder the item already sits in is a no-op success
/// that keeps the id. Every check - source, destination, class, both
/// grants, id allocation - completes before anything changes.
///
/// A move may also cross between the public tree and a mailbox, the legs
/// the client drives after converting the mailbox side through Graph
/// `translateExchangeIds`: an `ItemId` or `FolderId` that is a mailbox
/// handle (`crate::graph::exchange_ids`) names a mailbox message or
/// folder. A public item moved into a mailbox becomes a mailbox message
/// ([`public_to_mailbox`]); a mailbox message moved into a public folder
/// becomes a public item ([`mailbox_to_public`]). A mailbox-to-mailbox
/// move is Graph's job and is refused here. A `FolderId` naming nothing,
/// or a `DistinguishedFolderId`, is `ErrorFolderNotFound`.
fn move_item(state: &AppState, body: &str) -> Response {
    let return_new =
        xml::element_text(body, "ReturnNewItemIds").is_some_and(|v| v == "true" || v == "1");
    let dest_id = xml::blocks(body, "ToFolderId")
        .first()
        .and_then(|b| xml::element_attr(b, "FolderId", "Id"))
        .map(|id| xml::unescape(&id));
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    // Destination: a public folder, else a mailbox named by its handle.
    let dest_mailbox = dest_id
        .as_deref()
        .filter(|d| fixture.public_folder(d).is_none())
        .and_then(crate::graph::exchange_ids::decode)
        .filter(|m| fixture.mailboxes.iter().any(|mb| mb.id == *m));
    let mut messages = String::new();
    for id in item_ids(body) {
        let error = |code: &str, text: &str| write_error("MoveItem", code, text, true);
        if fixture.public_pim_item(&id).is_some() {
            messages.push_str(&error(
                "ErrorInvalidOperation",
                "only public mail items are writable",
            ));
            continue;
        }
        // Source: a public item, else a mailbox message named by its handle.
        let source_email = if fixture.public_item(&id).is_some() {
            None
        } else {
            exchange_ids::resolve_item(&fixture, &id).map(|email| email.id.clone())
        };
        if let Some(mailbox_id) = &dest_mailbox {
            messages.push_str(&match (&source_email, fixture.public_item(&id)) {
                (Some(_), _) => error(
                    "ErrorInvalidOperation",
                    "a mailbox-to-mailbox move goes through Graph, not EWS",
                ),
                (None, Some(_)) => public_to_mailbox(&mut fixture, &id, mailbox_id, return_new),
                (None, None) => error("ErrorItemNotFound", "item not found"),
            });
            continue;
        }
        let Some(dest) = dest_id.as_deref().and_then(|d| fixture.public_folder(d)) else {
            messages.push_str(&error(
                "ErrorFolderNotFound",
                "destination is neither a public folder nor a mailbox folder",
            ));
            continue;
        };
        if let Some(email_id) = source_email {
            let dest_id = dest.id.clone();
            messages.push_str(&mailbox_to_public(
                &mut fixture,
                &email_id,
                &dest_id,
                return_new,
            ));
            continue;
        }
        let Some(item) = fixture.public_item(&id) else {
            messages.push_str(&error("ErrorItemNotFound", "item not found"));
            continue;
        };
        let Some((class, element)) = writable_mail(&fixture, item) else {
            messages.push_str(&error(
                "ErrorInvalidOperation",
                "only public mail items are writable",
            ));
            continue;
        };
        if item_class_for(&dest.folder_class).0 != class {
            messages.push_str(&error(
                "ErrorMoveCopyFailed",
                "destination folder class would change the item class",
            ));
            continue;
        }
        let source_delete = fixture
            .public_folder(&item.folder_id)
            .is_some_and(|f| f.effective_rights.delete);
        if !source_delete || !dest.effective_rights.create_contents {
            messages.push_str(&error(
                "ErrorAccessDenied",
                "Delete on the source and CreateContents on the destination are required",
            ));
            continue;
        }
        let items_xml = |it: &crate::fixture::PublicItem| {
            if return_new {
                format!(
                    "<m:Items><t:{element}><t:ItemId Id=\"{}\" ChangeKey=\"{}\"/></t:{element}></m:Items>",
                    xml::escape(&it.id),
                    item_change_key(it)
                )
            } else {
                "<m:Items/>".to_string()
            }
        };
        if item.folder_id == dest.id {
            let items = items_xml(item);
            messages.push_str(&format!(
                "<m:MoveItemResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode>{items}</m:MoveItemResponseMessage>"
            ));
            continue;
        }
        let Some(new_id) = fixture.mint_public_item_id() else {
            messages.push_str(&error(
                "ErrorInternalServerError",
                "public item ids exhausted",
            ));
            continue;
        };
        let mut moved = item.clone();
        moved.id = new_id;
        moved.folder_id = dest.id.clone();
        moved.revision = 0;
        let items = items_xml(&moved);
        if let Some(slot) = fixture.public_item_mut(&id) {
            retire(slot);
        }
        fixture.public_items.push(moved);
        messages.push_str(&format!(
            "<m:MoveItemResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode>{items}</m:MoveItemResponseMessage>"
        ));
    }
    operation_response("MoveItem", &messages)
}

/// A successful `MoveItemResponseMessage` naming the moved item's new id
/// (empty `Items` when the request did not ask for new ids).
fn moved_message(return_new: bool, id: &str, change_key: &str) -> String {
    let items = if return_new {
        format!(
            "<m:Items><t:Message><t:ItemId Id=\"{}\" ChangeKey=\"{}\"/></t:Message></m:Items>",
            xml::escape(id),
            xml::escape(change_key)
        )
    } else {
        "<m:Items/>".to_string()
    };
    format!(
        "<m:MoveItemResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode>{items}</m:MoveItemResponseMessage>"
    )
}

/// `prefix.blob`, made unique against `taken` by appending `~` as often
/// as needed. Moved attachments get fresh ids because the two stores key
/// attachments differently: EWS `GetAttachment` resolves a public
/// attachment id across the whole public tree, and a mailbox blob id is
/// resolved across the mailbox store.
fn fresh_blob_id(prefix: &str, blob: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut id = format!("{prefix}.{blob}");
    while taken(&id) {
        id.push('~');
    }
    id
}

/// Mailbox message `email_id` into public folder `dest_id`: a public
/// item (`pubitem-N`) carrying the whole message, and the mailbox copy
/// destroyed as a mailbox-side transition (UIDs retired in every mailbox
/// it sat in, `email_destroyed` routed to its account). The public side
/// records no change-log entry, as every public write. Every check
/// completes before anything changes.
fn mailbox_to_public(
    fix: &mut crate::fixture::Fixture,
    email_id: &str,
    dest_id: &str,
    return_new: bool,
) -> String {
    let error = |code: &str, text: &str| write_error("MoveItem", code, text, true);
    let Some(dest) = fix.public_folder(dest_id) else {
        return error("ErrorFolderNotFound", "destination folder not found");
    };
    let (class, element) = item_class_for(&dest.folder_class);
    if element != "Message" || !(class == "IPM.Note" || class.starts_with("IPM.Note.")) {
        return error(
            "ErrorMoveCopyFailed",
            "a mail message can only move into a mail public folder",
        );
    }
    if !dest.effective_rights.create_contents {
        return error(
            "ErrorAccessDenied",
            "CreateContents on the destination is required",
        );
    }
    let Some(email) = fix.emails.iter().find(|e| e.id == email_id).cloned() else {
        return error("ErrorItemNotFound", "item not found");
    };
    let Some(new_id) = fix.mint_public_item_id() else {
        return error("ErrorInternalServerError", "public item ids exhausted");
    };
    let attachments = email
        .attachments
        .iter()
        .map(|a| {
            let mut a = a.clone();
            a.blob_id = fresh_blob_id(&new_id, &a.blob_id, |id| {
                fix.public_attachment(id).is_some()
            });
            a
        })
        .collect();
    let item = crate::fixture::PublicItem {
        id: new_id.clone(),
        folder_id: dest_id.to_string(),
        subject: email.subject.clone().unwrap_or_default(),
        from: email
            .from
            .first()
            .cloned()
            .unwrap_or(crate::fixture::Address {
                name: None,
                email: String::new(),
            }),
        to: email.to.clone(),
        body_text: email.body.plain().to_string(),
        body_html: email.body.html.clone(),
        attachments,
        received_at: Some(email.received_at),
        created_at: None,
        article_number: None,
        is_read: crate::fixture::has_system_keyword(&email.keywords, "$seen"),
        flagged: crate::fixture::has_system_keyword(&email.keywords, "$flagged"),
        categories: email
            .keywords
            .iter()
            .filter(|k| !k.starts_with('$'))
            .cloned()
            .collect(),
        revision: 0,
        retired: false,
        message: Some(Box::new(email.clone())),
    };
    let change_key = item_change_key(&item);
    let _ = fix.mutate(|f| {
        let mut diff = crate::fixture::MutationDiff::default();
        if let Some(idx) = f.emails.iter().position(|e| e.id == email.id) {
            let retired = f.emails.remove(idx);
            f.observe_email_retirement(retired, &mut diff);
        }
        for mb in &email.mailbox_ids {
            f.retire_uid(mb, &email.id);
        }
        diff.email_destroyed.push(email.id.clone());
        diff.email_destroyed_accounts.push(email.account_id.clone());
        f.public_items.push(item);
        diff
    });
    moved_message(return_new, &new_id, &change_key)
}

/// Public item `item_id` into mailbox `mailbox_id`: a fresh mailbox
/// message (`mock-email-N`, returned as its EWS handle) and the public
/// item retired.
///
/// The message is the one the item carries when it came from a mailbox
/// (MIME, headers, Message-ID and attachments kept), else one built from
/// the item's projection. Its placement is the destination's: its account
/// and mailbox, a thread resolved there, no owner reaction, no upload
/// association, and keywords rebuilt from the item - `$seen` iff
/// IsRead, `$flagged` iff Flag, plus the categories. Every other keyword
/// the carried message had (`$draft`, `$deleted`, ...) belonged to its
/// former placement and is dropped. A category starting `$` would land
/// in the keyword namespace as a system flag, so such an item is refused
/// rather than folded or stripped.
fn public_to_mailbox(
    fix: &mut crate::fixture::Fixture,
    item_id: &str,
    mailbox_id: &str,
    return_new: bool,
) -> String {
    let error = |code: &str, text: &str| write_error("MoveItem", code, text, true);
    let Some(item) = fix.public_item(item_id).cloned() else {
        return error("ErrorItemNotFound", "item not found");
    };
    if writable_mail(fix, &item).is_none() {
        return error(
            "ErrorInvalidOperation",
            "only public mail items are writable",
        );
    }
    let source_delete = fix
        .public_folder(&item.folder_id)
        .is_some_and(|f| f.effective_rights.delete);
    if !source_delete {
        return error("ErrorAccessDenied", "Delete on the source is required");
    }
    if item.categories.iter().any(|c| c.starts_with('$')) {
        return error(
            "ErrorInvalidOperation",
            "a category starting $ cannot be represented on a mailbox message",
        );
    }
    let Some(account_id) = fix
        .mailboxes
        .iter()
        .find(|m| m.id == mailbox_id)
        .map(|m| m.account_id.clone())
    else {
        return error("ErrorFolderNotFound", "destination folder not found");
    };
    if let Some(carried) = &item.message
        && let Some(conflict) = fix.carried_attachment_alias(carried, &account_id)
    {
        return error("ErrorInvalidOperation", &conflict);
    }
    let Some(timestamp) = item.received_at.or(item.created_at) else {
        return error("ErrorInvalidOperation", "public item has no mail timestamp");
    };
    let new_id = fix.mint_email_id();
    let mut email = match &item.message {
        Some(carried) => (**carried).clone(),
        None => crate::fixture::Email {
            id: String::new(),
            account_id: String::new(),
            thread_id: String::new(),
            mailbox_ids: Vec::new(),
            keywords: Vec::new(),
            received_at: timestamp,
            sent_at: timestamp,
            from: Some(item.from.clone())
                .filter(|a| !a.email.is_empty())
                .into_iter()
                .collect(),
            to: item.to.clone(),
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: Some(item.subject.clone()),
            preview: None,
            message_id: Vec::new(),
            in_reply_to: Vec::new(),
            references: Vec::new(),
            has_attachment: !item.attachments.is_empty(),
            body: crate::fixture::Body {
                text: Some(item.body_text.clone())
                    .filter(|t| !t.is_empty() || item.body_html.is_none()),
                html: item.body_html.clone(),
            },
            attachments: item
                .attachments
                .iter()
                .map(|a| {
                    let mut a = a.clone();
                    a.blob_id = fresh_blob_id(&new_id, &a.blob_id, |id| {
                        fix.emails
                            .iter()
                            .any(|e| e.attachments.iter().any(|x| x.blob_id == id))
                    });
                    a
                })
                .collect(),
            raw_bytes: None,
            raw_mime: None,
            import_blob_id: None,
            extra_headers: Vec::new(),
            reaction_type: None,
            gmail_category: None,
            graph_importance: Default::default(),
            graph_read_receipt_requested: false,
            graph_last_verb_executed: None,
            graph_extended_properties: Vec::new(),
            graph_id: None,
            reaction_count: None,
        },
    };
    email.id.clone_from(&new_id);
    email.account_id.clone_from(&account_id);
    email.mailbox_ids = vec![mailbox_id.to_string()];
    email.keywords = item
        .is_read
        .then(|| "$seen".to_string())
        .into_iter()
        .chain(item.flagged.then(|| "$flagged".to_string()))
        .chain(item.categories.iter().cloned())
        .collect();
    email.reaction_type = None;
    email.reaction_count = None;
    email.import_blob_id = None;
    // A new mailbox message is its own Graph item, not the Graph handle
    // of the message the public item once carried.
    email.graph_id = None;
    email.thread_id = fix.reply_thread(&email).unwrap_or_else(|| new_id.clone());
    let change_key = format!("CK-{:016x}-0", xml::fnv1a64(new_id.as_bytes()));
    let _ = fix.mutate(|f| {
        f.emails.push(email);
        f.assign_uid(mailbox_id, new_id.clone());
        if let Some(slot) = f.public_item_mut(item_id) {
            retire(slot);
        }
        crate::fixture::MutationDiff {
            email_created: vec![new_id.clone()],
            ..Default::default()
        }
    });
    moved_message(
        return_new,
        &crate::graph::exchange_ids::encode(&new_id),
        &change_key,
    )
}

// ── Streaming subscription lifecycle ────────────────────────────────

/// Register the requested mailbox folders and notification types.
fn subscribe(state: &AppState, headers: &HeaderMap, body: &str) -> Response {
    use crate::fixture::Role;

    let error = |code| {
        operation_response(
            "Subscribe",
            &error_message("Subscribe", code, None, false, ""),
        )
    };
    let Some(request) = xml::blocks(body, "StreamingSubscriptionRequest")
        .into_iter()
        .next()
    else {
        return error("ErrorInvalidArgument");
    };
    let event_names: std::collections::HashSet<_> = xml::blocks(request, "EventTypes")
        .into_iter()
        .flat_map(|block| xml::all_text_exact(block, "EventType"))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    if event_names.is_empty() {
        return error("ErrorInvalidArgument");
    }

    let fixture = state.fixture();
    let account_id =
        crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, headers);
    let all_folders = xml::element_attr(
        body,
        "StreamingSubscriptionRequest",
        "SubscribeToAllFolders",
    )
    .is_some_and(|value| matches!(value.as_str(), "true" | "1"));
    let root = FolderId::Root(account_id.clone());
    let root_handle = root.handle();
    let mut folders = std::collections::HashSet::new();
    if let Some(block) = xml::blocks(request, "FolderIds").into_iter().next() {
        for id in xml::all_element_attr(block, "FolderId", "Id") {
            let id = xml::unescape(&id);
            if id == root_handle {
                folders.insert(root.clone());
                continue;
            }
            let Some(id) = exchange_ids::decode(&id).filter(|id| {
                fixture
                    .mailboxes_for(&account_id)
                    .any(|folder| folder.id == *id)
            }) else {
                return error("ErrorFolderNotFound");
            };
            folders.insert(FolderId::Mailbox(id));
        }
        for name in xml::all_element_attr(block, "DistinguishedFolderId", "Id") {
            if name == "msgfolderroot" {
                folders.insert(root.clone());
                continue;
            }
            let role = match name.as_str() {
                "sentitems" => Ok(Role::Sent),
                "deleteditems" => Ok(Role::Trash),
                "junkemail" => Ok(Role::Junk),
                _ => Role::parse(&name),
            };
            let Some(folder) = role.ok().and_then(|role| {
                fixture
                    .mailboxes_for(&account_id)
                    .find(|folder| folder.role == Some(role))
            }) else {
                return error("ErrorFolderNotFound");
            };
            folders.insert(FolderId::Mailbox(folder.id.clone()));
        }
    }
    if !all_folders && folders.is_empty() {
        return error("ErrorFolderNotFound");
    }
    drop(fixture);

    let id = format!("ews-sub-{}", state.shared.push.next_seq());
    state.shared.push.ews().create(
        id.clone(),
        account_id,
        (!all_folders).then_some(folders),
        event_names,
    );
    let message = format!(
        "<m:SubscribeResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode>\
<m:SubscriptionId>{}</m:SubscriptionId></m:SubscribeResponseMessage>",
        xml::escape(&id)
    );
    operation_response("Subscribe", &message)
}

fn get_streaming_events(state: &AppState, headers: &HeaderMap, body: &str) -> Response {
    let ids: Vec<_> = xml::blocks(body, "GetStreamingEvents")
        .into_iter()
        .flat_map(|operation| xml::blocks(operation, "SubscriptionIds"))
        .flat_map(|block| xml::all_text_exact(block, "SubscriptionId"))
        .map(|id| id.trim().to_string())
        .collect();
    let owner = subscription_owner(state, headers);
    let notifications = match state.shared.push.ews().poll(&ids, owner.as_deref()) {
        Ok(notifications) => notifications,
        Err(error) => {
            let code = if error.denied {
                "ErrorSubscriptionAccessDenied"
            } else {
                "ErrorInvalidSubscription"
            };
            let mut children = String::new();
            if !error.failed_ids.is_empty() {
                children.push_str("<m:ErrorSubscriptionIds>");
                for id in error.failed_ids {
                    children.push_str(&format!(
                        "<t:SubscriptionId>{}</t:SubscriptionId>",
                        xml::escape(id)
                    ));
                }
                children.push_str("</m:ErrorSubscriptionIds>");
            }
            children.push_str("<m:ConnectionStatus>Closed</m:ConnectionStatus>");
            return operation_response(
                "GetStreamingEvents",
                &error_message("GetStreamingEvents", code, None, false, &children),
            );
        }
    };

    let mut message = String::from(
        "<m:GetStreamingEventsResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode><m:Notifications>",
    );
    for notification in notifications {
        message.push_str(&format!(
            "<t:Notification><t:SubscriptionId>{}</t:SubscriptionId>",
            xml::escape(notification.id)
        ));
        for event in notification.events {
            write_streaming_event(&mut message, &event);
        }
        message.push_str("</t:Notification>");
    }
    message.push_str("</m:Notifications><m:ConnectionStatus>OK</m:ConnectionStatus></m:GetStreamingEventsResponseMessage>");
    operation_response("GetStreamingEvents", &message)
}

fn write_streaming_event(out: &mut String, event: &QueuedEvent) {
    let tag = event.event.kind.element_name();
    let folder_handle;
    let (object_tag, old_object_tag, object_id) = match &event.event.object {
        EventObject::Item(id) => ("ItemId", "OldItemId", id.as_str()),
        EventObject::Folder(id) => {
            folder_handle = id.handle();
            ("FolderId", "OldFolderId", folder_handle.as_str())
        }
    };
    let parent_id = event.event.parent.handle();
    let watermark = xml::escape(&event.watermark);
    let timestamp = event.timestamp;
    out.push_str(&format!(
        "<t:{tag}><t:Watermark>{watermark}</t:Watermark><t:TimeStamp>{timestamp}</t:TimeStamp>\
<t:{object_tag} Id=\"{object_id}\"/><t:ParentFolderId Id=\"{parent_id}\"/>"
    ));
    if let Some((old_id, old_parent)) = &event.event.old {
        let old_parent = old_parent.handle();
        out.push_str(&format!(
            "<t:{old_object_tag} Id=\"{old_id}\"/><t:OldParentFolderId Id=\"{old_parent}\"/>"
        ));
    }
    out.push_str(&format!("</t:{tag}>"));
}

/// `Unsubscribe` - drop the streaming subscription and its pending events.
fn unsubscribe(state: &AppState, headers: &HeaderMap, body: &str) -> Response {
    let sub_id = xml::element_text(body, "SubscriptionId").unwrap_or_default();
    let owner = subscription_owner(state, headers);
    let message = match state
        .shared
        .push
        .ews()
        .remove(&xml::unescape(&sub_id), owner.as_deref())
    {
        Ok(()) => "<m:UnsubscribeResponseMessage ResponseClass=\"Success\">\
<m:ResponseCode>NoError</m:ResponseCode></m:UnsubscribeResponseMessage>"
            .to_string(),
        Err(reason) => {
            let code = match reason {
                SubscriptionError::Unknown => "ErrorInvalidSubscription",
                SubscriptionError::Denied => "ErrorSubscriptionAccessDenied",
            };
            error_message("Unsubscribe", code, None, false, "")
        }
    };
    operation_response("Unsubscribe", &message)
}

fn find_item_error(code: &str, text: &str) -> Response {
    operation_response(
        "FindItem",
        &error_message("FindItem", code, Some(text), false, ""),
    )
}

/// Serialize the base EWS ResponseMessageType sequence (MS-OXWSCDATA).
/// Derived response types append their operation-specific XML after it.
fn error_message(
    op: &str,
    code: &str,
    text: Option<&str>,
    descriptive_link: bool,
    children: &str,
) -> String {
    let message_text = text.map_or_else(String::new, |text| {
        format!("<m:MessageText>{}</m:MessageText>", xml::escape(text))
    });
    let link = if descriptive_link {
        "<m:DescriptiveLinkKey>0</m:DescriptiveLinkKey>"
    } else {
        ""
    };
    format!(
        "<m:{op}ResponseMessage ResponseClass=\"Error\">\
{message_text}<m:ResponseCode>{code}</m:ResponseCode>{link}{children}</m:{op}ResponseMessage>"
    )
}
