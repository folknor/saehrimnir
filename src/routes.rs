//! HTTP route handlers.
//!
//! All responses derive from the loaded [`Fixture`]. Determinism
//! contract: same fixture in → byte-identical responses out (modulo
//! json key-ordering, which is alphabetical by virtue of `serde_json`'s
//! default `BTreeMap`-backed `Map`).
//!
//! This is the JMAP HTTP listener's router: the session resource
//! (`/.well-known/jmap`, `/jmap/session`), `/jmap/api`, `Blob/upload`
//! (`POST /jmap/upload/{accountId}`, stashing bytes in
//! `Fixture::uploaded_blobs`), blob download, the WebSocket push endpoint
//! (`/jmap/ws`), and the discovery catch-all. It also merges in routers
//! that share this listener: fixture downloads, the test / admin control
//! plane (`test_admin`: `/test/requests`, `/test/fixture/*`,
//! `/test/email`, `/test/snapshot-state`, `/test/latency`,
//! `/test/smtp/submissions`, ...), and the OAuth provider, whose
//! endpoints are deliberately NOT bearer-gated (they are how a token is
//! minted). Bearer enforcement here is therefore per handler
//! (`enforce_bearer`), not a layer. Method dispatch lives in `jmap.rs`;
//! the advertised limits in `jmap_limits.rs`.
//!
//! # Session resource
//!
//! The session lists every declared account, each with its fixture-declared
//! `isPersonal` (`[[account]] is_personal = false` stages a foreign /
//! shared mailbox) and per-account capabilities: mail and submission
//! always (submission with a non-zero `maxDelayedSend`), calendars /
//! contacts on accounts that own a calendar / address book, and
//! `principals:owner` on every account (carrying that account's
//! `principalId`) with `principals` on the caller's. Top-level
//! capabilities add core limits, `websocket`, `principals`,
//! `urn:stalwart:jmap` iff `[jmap] stalwart_jmap` is set, and
//! `calendars` / `contacts` iff the fixture carries any `[[calendar]]` /
//! `[[contact_folder]]` (that gates the whole JMAP calendar / contacts
//! surface). `primaryAccounts` carries core, mail and submission for the
//! caller, plus calendars / contacts when the caller's account has any
//! calendar / contact folder (no entry for principals or websocket).
//! `primaryAccounts` and `username` resolve the caller through
//! `oauth::account_from_bearer`, so a secondary account's bearer sees
//! that account as its default scope; no bearer or an unknown token falls
//! back to the fixture primary. `session_state` is a hash of the session
//! document, not a data state (see its docs).
//!
//! # Push and request log
//!
//! `/jmap/ws` upgrades with the `jmap` subprotocol, resolves the bearer's
//! account and registers a `PushHub` listener that receives RFC 8620
//! §7.1 `StateChange` frames. It performs no bearer enforcement, even
//! under `[oauth] enforce`. Every method call in an envelope appends one
//! `jmap` request-log row (`accountId`, string `ids` and `properties`
//! are surfaced in `detail`; filters and result references are not).

use std::sync::Arc;

use crate::web::{
    Body, IntoResponse, Json, Next, Path, Request, Response, Router, State, get, post,
};
use http::{HeaderMap, StatusCode, header};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::jmap::{self, JmapRequest, JmapResponse};
use crate::jmap_limits;
use crate::oauth::{self, BearerDecision};
use crate::request_log::RequestEntry;
use crate::shared::SharedHandles;
use crate::smtp;

#[derive(Clone)]
pub struct AppState {
    /// Shared handle bag: fixture, dispatcher, request log,
    /// token store. See `crate::shared::SharedHandles`.
    pub shared: SharedHandles,
    /// Shared handle to the SMTP submission log. The test-only
    /// `/test/smtp/submissions` route reads (and `DELETE` clears)
    /// this. Tests that don't drive SMTP can construct it via
    /// `SubmissionLog::default()`.
    pub submission_log: smtp::SubmissionLog,
    /// Externally-visible base URL (`scheme://host[:port]`)
    /// advertised in the JMAP session resource for `apiUrl` /
    /// `downloadUrl` / `uploadUrl` / `eventSourceUrl`. Sourced
    /// from the bound listener in `run.rs`; tests can pass
    /// `"http://localhost".into()`. We deliberately do NOT
    /// derive this from the inbound `Host` header - a client
    /// sending `Host: evil.com` would otherwise rewrite every
    /// advertised endpoint to point at an attacker-chosen host.
    pub base_url: String,
}

impl AppState {
    /// Use the test scenario's shared handles, an empty SMTP submission
    /// log, and an `http://localhost` base URL.
    pub fn for_test(shared: SharedHandles) -> Self {
        Self {
            shared,
            submission_log: smtp::SubmissionLog::default(),
            base_url: "http://localhost".into(),
        }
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

    /// Replace the OAuth token store.
    pub fn with_token_store(mut self, store: crate::oauth::TokenStore) -> Self {
        self.shared.token_store = store;
        self
    }

    /// Replace the SMTP submission log.
    pub fn with_submission_log(mut self, log: smtp::SubmissionLog) -> Self {
        self.submission_log = log;
        self
    }
}

/// Bearer-enforcement coverage on this router (verified
/// 2026-05-09):
///
/// Gated when `fixture.oauth.enforce = true`:
///   - `GET /.well-known/jmap`, `GET /jmap/session`,
///     `POST /jmap/api`, `GET /jmap/download/...`,
///     `POST /jmap/upload/{accountId}` (each handler calls
///     `enforce_bearer` directly).
///
/// Always reachable, even with enforcement on:
///   - `GET /` - static `"saehrimnir\n"` banner; intended health
///     probe.
///   - `POST /oauth/token`, `GET /oauth/userinfo`,
///     `POST /test/oauth/invalidate` - OAuth bootstrap, must not
///     be bearer-gated or the client cannot mint a token.
///   - `GET /files/{id}[/{name}]` - fixture `[[download]]` files,
///     public like the link-hosted files they stand in for
///     (`crate::downloads`).
///   - `GET /test/smtp/submissions`, `DELETE /test/smtp/submissions`,
///     `GET /test/requests`, `DELETE /test/requests`,
///     `POST /test/fixture/reset`, `POST /test/fixture/step` -
///     test-only admin routes; safe because `run.rs` binds the
///     listener on `127.0.0.1` only.
///
/// Unrouted (404):
///   - `/jmap/eventsource/...` is advertised in the session
///     resource but unrouted here.
///
/// SECURITY TODO (2026-05-09 review): if a future flag exposes a
/// non-loopback bind, every `/test/*` route becomes a remote-
/// control surface. Gate them behind `--enable-admin` or a
/// process-only Unix socket at that point.
pub fn router(state: AppState) -> Router {
    let oauth_token_router: Router = Router::new()
        .route("/oauth/token", post(oauth::token_endpoint))
        .with_state(oauth::TokenEndpointState {
            fixture: Arc::clone(&state.shared.fixture),
            store: state.shared.token_store.clone(),
        });
    let oauth_invalidate_router: Router = Router::new()
        .route("/test/oauth/invalidate", post(oauth::invalidate_endpoint))
        .with_state(state.shared.token_store.clone());
    let oauth_userinfo_router: Router = Router::new()
        .route("/oauth/userinfo", get(oauth::userinfo_endpoint))
        .with_state(oauth::UserInfoState {
            fixture: Arc::clone(&state.shared.fixture),
            store: state.shared.token_store.clone(),
        });

    Router::new()
        .route("/", get(root))
        .route("/.well-known/jmap", get(session))
        .route("/jmap/session", get(session))
        .route(
            "/jmap/api",
            post(api)
                .max_body(jmap_limits::MAX_SIZE_REQUEST)
                .wrap(concurrency(
                    jmap_limits::MAX_CONCURRENT_REQUESTS,
                    "maxConcurrentRequests",
                )),
        )
        .route(
            "/jmap/upload/{account_id}",
            post(upload)
                .max_body(jmap_limits::MAX_SIZE_UPLOAD)
                .wrap(concurrency(
                    jmap_limits::MAX_CONCURRENT_UPLOAD,
                    "maxConcurrentUpload",
                )),
        )
        .route("/jmap/ws", get(jmap_ws))
        .route(
            "/jmap/download/{account_id}/{blob_id}/{name}",
            get(download),
        )
        .route("/{*discovery_path}", get(crate::discovery::dispatch))
        .with_state(state.clone())
        .merge(crate::downloads::router(state.clone()))
        .merge(crate::test_admin::router(state))
        .merge(oauth_token_router)
        .merge(oauth_userinfo_router)
        .merge(oauth_invalidate_router)
}

/// Advertised JMAP `urn:ietf:params:jmap:submission` `maxDelayedSend`
/// (seconds). The client uses the primary Submission account's window
/// to enable scheduled send. Draft submission and rescheduling also
/// read the owning account's window. The 365-day window lets a harness
/// stage a hold-until well into the future. The
/// mock has no clock: a held submission stays `pending` until canceled
/// (`src/jmap_submission.rs`), and a `holdfor` above this value is
/// refused.
pub(crate) const SUBMISSION_MAX_DELAYED_SEND: u64 = 31_536_000;

async fn root() -> &'static str {
    "saehrimnir\n"
}

/// Session resource per RFC 8620 §2.
///
/// Capabilities are `core` + `mail` + `submission` + `websocket` +
/// `principals`, plus `calendars` / `contacts` gated on the fixture
/// carrying those resources. See `docs/protocols/jmap.md`.
/// `principals` is served narrowly (`Principal/get` only, for
/// owner-email resolution); the `ShareNotification` family it nominally
/// unlocks stays `unknownMethod`.
// The Err variant is a `Response` (large); boxing it would break
// the handler's `IntoResponse` impl, so allow rather than shrink. This
// mirrors `enforce_bearer`, which boxes `Response` where it can.
#[allow(clippy::result_large_err)]
async fn session(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, Response> {
    // Forced session-open failure (test-only). The client establishes a
    // JMAP account by fetching this resource; an armed `open_fault`
    // short-circuits the fetch with an HTTP error so the consumer's
    // account-open / reopen attempt fails. Checked before bearer
    // enforcement so the fault forces failure regardless of the auth
    // state of the open attempt. Each session GET consumes one attempt
    // from the knob; see `crate::open_fault`.
    if let Some((status, detail)) = state.shared.open_fault.take() {
        return Err(open_fault_response(status, &detail));
    }
    enforce_bearer(&state, &headers).map_err(|b| *b)?;
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    // Resolve the caller's account from the bearer token (parallel
    // to Gmail / Graph / People / IMAP-SASL). Falls back to the
    // fixture primary when no token is bound or auth is not
    // enforced, which keeps single-account fixtures and the
    // no-auth baseline working unchanged. Without this, every
    // bearer (including a secondary-account token minted via
    // `/oauth/token`) sees `primaryAccounts` (core, mail, submission,
    // and calendars / contacts when present)
    // pinned to the fixture primary - and ratatoskr's JMAP client
    // then routes every subsequent method call under the wrong
    // accountId.
    let caller_id =
        crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, &headers);
    let mut doc = session_document(&fixture, &caller_id, state.base_url.as_str());
    doc.insert("state".to_string(), Value::String(session_state(&fixture)));
    Ok(Json(Value::Object(doc)))
}

/// RFC 8620 session state token: identifies the Session OBJECT, so it
/// moves only when the session resource would (accounts, capabilities,
/// urls), never on mail / calendar / contacts data churn. The session
/// resource's `state` and every `/jmap/api` response's `sessionState`
/// read it here (the WebSocket channel carries only `StateChange` push
/// frames, which have no `sessionState`). The client compares the tokens
/// by exact string equality. A mismatch marks the open session stale
/// and the account lifecycle requests a reopen.
///
/// Derived as FNV-1a 64 over the canonical session document - projected
/// for the fixture primary, with an empty base URL - serialized through
/// the BTreeMap-backed `serde_json::Map`, so it is byte-stable for a
/// given fixture and changes exactly when the fixture-derived session
/// content does (an account added, a calendar / contacts capability
/// flipping). The caller-dependent fields (`primaryAccounts`,
/// `username`) and the listener base URL are fixed by that projection,
/// so every bearer on one process sees one token; the base URL is
/// constant for the process lifetime anyway.
pub fn session_state(fixture: &crate::fixture::Fixture) -> String {
    let doc = session_document(fixture, &fixture.primary_account().id, "");
    let bytes = serde_json::to_vec(&Value::Object(doc)).expect("session document serializes");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("sess-{hash:016x}")
}

/// The session resource minus its `state` (which `session_state`
/// derives from this document).
fn session_document(
    fixture: &crate::fixture::Fixture,
    caller_id: &str,
    base: &str,
) -> serde_json::Map<String, Value> {
    let caller_account = fixture
        .account(caller_id)
        .unwrap_or_else(|| fixture.primary_account());
    let primary_id = caller_account.id.clone();
    let primary_name = caller_account.name.clone();

    // Stage 2 of the multi-account refactor: enumerate every
    // declared account, deriving per-account capabilities from
    // that account's own resources. Calendar capabilities advertise
    // only on accounts that actually carry calendars; mail
    // capabilities always advertise (every fixture account has at
    // least a notional inbox in v0, even when no mailbox rows are
    // declared on it yet).
    let mut accounts = serde_json::Map::new();
    for acct in &fixture.accounts {
        let mut caps = serde_json::Map::new();
        caps.insert("urn:ietf:params:jmap:mail".to_string(), json!({}));
        // Every fixture account is submission-capable in v0 (the send
        // cut routes SEND / drafts / scheduled-send / raw-MDN through
        // this surface). `maxDelayedSend` advertises the deferred-send
        // window in the account capability block the client reads.
        caps.insert(
            "urn:ietf:params:jmap:submission".to_string(),
            json!({
                "maxDelayedSend": SUBMISSION_MAX_DELAYED_SEND,
                "submissionExtensions": {},
            }),
        );
        let has_calendars = fixture.calendars_for(&acct.id).next().is_some();
        if has_calendars {
            caps.insert(
                "urn:ietf:params:jmap:calendars".to_string(),
                crate::jmap_calendar::account_capabilities(),
            );
        }
        // Contacts advertise on accounts that own an address book
        // (contact folder). Gates the JMAP `AddressBook/*` +
        // `ContactCard/*` surface; the client resolves the contacts
        // account from this capability, so a fixture without contact
        // folders never enters the contacts sync flow.
        let has_contacts = fixture.contact_folders_for(&acct.id).next().is_some();
        if has_contacts {
            caps.insert(
                "urn:ietf:params:jmap:contacts".to_string(),
                crate::jmap_contacts::account_capabilities(),
            );
        }
        // The owner block names this account's principal. Bifrost
        // reads the request account from the session principals block.
        caps.insert(
            "urn:ietf:params:jmap:principals:owner".to_string(),
            json!({
                "accountIdForPrincipal": primary_id,
                "principalId": crate::jmap_principals::principal_id_for(&acct.id),
            }),
        );
        // The account named by the session's accountIdForPrincipal
        // also advertises principals at account level. This satisfies
        // Bifrost's capability check for Principal/get.
        if acct.id == primary_id {
            caps.insert(
                "urn:ietf:params:jmap:principals".to_string(),
                json!({
                    "currentUserPrincipalId": crate::jmap_principals::principal_id_for(&primary_id),
                }),
            );
        }
        // `isPersonal` is fixture-driven (`[[account]] is_personal`).
        // A foreign / shared mailbox staged with `is_personal = false`
        // advertises as non-personal here, which is how a JMAP client
        // tells the user's own store apart from one they merely have
        // access to. `isReadOnly` stays false regardless: the fixture
        // has no per-account write gate, and JMAP's account-level
        // read-only flag is a different axis from personal-ness (a
        // shared account can be writable).
        accounts.insert(
            acct.id.clone(),
            json!({
                "name": acct.name,
                "isPersonal": acct.is_personal,
                "isReadOnly": false,
                "accountCapabilities": Value::Object(caps),
            }),
        );
    }

    // `primaryAccounts` advertises the bearer-resolved caller as
    // the default account for each capability (resolved above via
    // `account_from_bearer`); per-method `accountId` args still
    // select the actual scope on follow-up calls. With no bearer
    // or with `[oauth] enforce = false`, this falls back to the
    // fixture primary - same shape single-account fixtures saw
    // before the multi-account refactor.
    let primary_has_calendars = fixture.calendars_for(&primary_id).next().is_some();
    let mut primary = serde_json::Map::new();
    primary.insert(
        "urn:ietf:params:jmap:core".to_string(),
        Value::String(primary_id.clone()),
    );
    primary.insert(
        "urn:ietf:params:jmap:mail".to_string(),
        Value::String(primary_id.clone()),
    );
    // Default submission account for the bearer-resolved caller.
    primary.insert(
        "urn:ietf:params:jmap:submission".to_string(),
        Value::String(primary_id.clone()),
    );
    if primary_has_calendars {
        primary.insert(
            "urn:ietf:params:jmap:calendars".to_string(),
            Value::String(primary_id.clone()),
        );
    }
    let primary_has_contacts = fixture.contact_folders_for(&primary_id).next().is_some();
    if primary_has_contacts {
        primary.insert(
            "urn:ietf:params:jmap:contacts".to_string(),
            Value::String(primary_id.clone()),
        );
    }
    let advertise_calendars = !fixture.calendars.is_empty();
    let advertise_contacts = !fixture.contact_folders.is_empty();

    let mut top_caps = serde_json::Map::new();
    top_caps.insert(
        "urn:ietf:params:jmap:core".to_string(),
        json!({
            "maxSizeUpload": jmap_limits::MAX_SIZE_UPLOAD,
            "maxConcurrentUpload": jmap_limits::MAX_CONCURRENT_UPLOAD,
            "maxSizeRequest": jmap_limits::MAX_SIZE_REQUEST,
            "maxConcurrentRequests": jmap_limits::MAX_CONCURRENT_REQUESTS,
            "maxCallsInRequest": jmap_limits::MAX_CALLS_IN_REQUEST,
            "maxObjectsInGet": jmap_limits::MAX_OBJECTS_IN_GET,
            "maxObjectsInSet": jmap_limits::MAX_OBJECTS_IN_SET,
            "collationAlgorithms": crate::collation::NAMED_COLLATIONS.map(|(name, _)| name),
        }),
    );
    top_caps.insert("urn:ietf:params:jmap:mail".to_string(), json!({}));
    if fixture.jmap.stalwart_jmap {
        top_caps.insert(jmap::STALWART_CAPABILITY.to_string(), json!({}));
    }
    // Keep the session-level advertisement aligned with the window in
    // every Submission account's capability block.
    top_caps.insert(
        "urn:ietf:params:jmap:submission".to_string(),
        json!({
            "maxDelayedSend": SUBMISSION_MAX_DELAYED_SEND,
            "submissionExtensions": {},
        }),
    );
    // RFC 8887 WebSocket push capability. `url` carries the ws:// (or
    // wss://) endpoint a client upgrades for the StateChange channel;
    // `supportsPush` advertises that the server emits `StateChange`
    // objects (vs. WebSocket-as-request-transport only). Derived from
    // the advertised HTTP base by swapping the scheme so it tracks the
    // actually-bound listener. See `docs/protocols/jmap.md`.
    let ws_base = base
        .strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .or_else(|| {
            base.strip_prefix("http://")
                .map(|rest| format!("ws://{rest}"))
        })
        .unwrap_or_else(|| base.to_string());
    top_caps.insert(
        "urn:ietf:params:jmap:websocket".to_string(),
        json!({
            "url": format!("{ws_base}/jmap/ws"),
            "supportsPush": true,
        }),
    );
    // Bifrost checks the session principals capability before planning
    // any shared owner-email resolution. accountIdForPrincipal names
    // the caller's account, which hosts the mock's principal records.
    top_caps.insert(
        "urn:ietf:params:jmap:principals".to_string(),
        json!({
            "currentUserPrincipalId": crate::jmap_principals::principal_id_for(&primary_id),
            "accountIdForPrincipal": primary_id,
        }),
    );
    if advertise_calendars {
        top_caps.insert("urn:ietf:params:jmap:calendars".to_string(), json!({}));
    }
    if advertise_contacts {
        top_caps.insert("urn:ietf:params:jmap:contacts".to_string(), json!({}));
    }

    let Value::Object(doc) = json!({
        "capabilities": Value::Object(top_caps),
        "accounts": accounts,
        "primaryAccounts": primary,
        "username": primary_name,
        "apiUrl": format!("{base}/jmap/api"),
        "downloadUrl": format!("{base}/jmap/download/{{accountId}}/{{blobId}}/{{name}}?accept={{type}}"),
        "uploadUrl": format!("{base}/jmap/upload/{{accountId}}"),
        "eventSourceUrl": format!("{base}/jmap/eventsource/?types={{types}}&closeafter={{closeafter}}&ping={{ping}}"),
    }) else {
        unreachable!("json! object literal is an object")
    };
    doc
}

fn problem_response(status: StatusCode, problem: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/problem+json")],
        problem.to_string(),
    )
        .into_response()
}

fn concurrency(
    max: usize,
    limit: &'static str,
) -> impl Fn(Request, Next) -> std::pin::Pin<Box<dyn Future<Output = Response> + Send>> {
    let slots = Arc::new(Semaphore::new(max));
    move |request, next| Box::pin(limit_concurrency(Arc::clone(&slots), limit, request, next))
}

async fn limit_concurrency(
    slots: Arc<Semaphore>,
    limit: &'static str,
    request: Request,
    next: Next,
) -> Response {
    // Hold a slot through body extraction and handler execution.
    let Ok(_permit) = slots.try_acquire() else {
        let status = StatusCode::TOO_MANY_REQUESTS;
        return problem_response(
            status,
            &jmap_limits::limit_problem(limit, status.as_u16(), "Too many concurrent requests"),
        );
    };
    next.run(request).await
}

/// JMAP method-call endpoint. Envelopes that run return HTTP 200 with
/// per-call errors in `methodResponses`. Envelope size and call count
/// violations return a request-level JMAP limit problem.
#[allow(clippy::result_large_err)]
async fn api(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    request: Result<Json<JmapRequest>, StatusCode>,
) -> Result<Json<JmapResponse>, Response> {
    let Json(req) = request.map_err(|rejection| {
        if rejection == StatusCode::PAYLOAD_TOO_LARGE {
            let status = StatusCode::BAD_REQUEST;
            problem_response(
                status,
                &jmap_limits::limit_problem(
                    "maxSizeRequest",
                    status.as_u16(),
                    &format!(
                        "The request exceeds {} bytes",
                        jmap_limits::MAX_SIZE_REQUEST
                    ),
                ),
            )
        } else {
            rejection.into_response()
        }
    })?;
    enforce_bearer(&state, &headers).map_err(|b| *b)?;
    // Reject the envelope before any method call runs or is logged.
    if let Some(problem) = jmap_limits::calls_problem(req.method_calls.len()) {
        return Err(problem_response(StatusCode::BAD_REQUEST, &problem));
    }
    if req.uses_stalwart()
        && !state
            .shared
            .fixture
            .read()
            .expect("fixture lock poisoned")
            .jmap
            .stalwart_jmap
    {
        return Err(problem_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "urn:ietf:params:jmap:error:unknownCapability",
                "status": 400,
                "detail": format!("The session does not advertise {}", jmap::STALWART_CAPABILITY),
            }),
        ));
    }
    state.shared.latency.sleep_for("jmap").await;
    // Record one request-log entry per method-call in the envelope so
    // `GET /test/requests` reflects the granularity ratatoskr cares
    // about (per-method asserts, not per-batch). Batched into a
    // single `extend` so a 16-call envelope doesn't take 16 lock
    // round-trips.
    let now = Timestamp::now();
    state
        .shared
        .request_log
        .extend(req.method_calls.iter().map(|(method, args, call_id)| {
            // Surface the high-signal arg fields ratatoskr's delta
            // scripts care about: `accountId`, the `ids[]` list when
            // the call carries a string-typed one (Mailbox/get,
            // Email/get, future */set), and the `properties[]` list
            // (lets a script distinguish `Email/get properties=
            // [bodyValues, ...]` from a metadata-only get). Filter
            // arguments and result references are deliberately left
            // out: they're shape-sensitive and would bloat the log
            // without giving asserts a stable matcher.
            let mut detail = json!({ "call_id": call_id });
            if let Some(account_id) = args.get("accountId").and_then(|v| v.as_str()) {
                detail["account_id"] = json!(account_id);
            }
            if let Some(ids) = args.get("ids").and_then(|v| v.as_array()) {
                let strs: Vec<&str> = ids.iter().filter_map(|v| v.as_str()).collect();
                if !strs.is_empty() {
                    detail["ids"] = json!(strs);
                }
            }
            if let Some(props) = args.get("properties").and_then(|v| v.as_array()) {
                let strs: Vec<&str> = props.iter().filter_map(|v| v.as_str()).collect();
                if !strs.is_empty() {
                    detail["properties"] = json!(strs);
                }
            }
            RequestEntry {
                protocol: "jmap",
                command: method.clone(),
                received_at: now,
                detail,
                connection_id,
            }
        }));
    // `jmap::handle` decides between a read and a write guard
    // internally based on whether the envelope contains a mutating
    // method (Email/set, Mailbox/set). Passing the handle (not a
    // guard) keeps the locking decision colocated with the dispatcher.
    Ok(Json(jmap::handle(
        &state.shared.fixture,
        state.shared.dispatcher.as_ref(),
        req,
    )))
}

/// Translate a `BearerDecision::Deny` into a JMAP-shaped 401 with a
/// `urn:ietf:params:jmap:error:forbidden` JSON body. This keeps the
/// JMAP refusal in the same format as other JMAP request errors.
///
/// Why this is a per-handler helper rather than listener middleware
/// (see `listener::with_bearer`): the OAuth sub-
/// routers (`/oauth/token`, `/oauth/userinfo`,
/// `/test/oauth/invalidate`) are merged into this same router and
/// must NOT be bearer-gated - they're how the client mints a
/// token in the first place. Layering bearer middleware on the
/// JMAP router would lock those out and make the surface
/// unbootstrappable. Calling this from each protected handler is
/// the simplest way to keep the bootstrap routes open.
fn enforce_bearer(state: &AppState, headers: &HeaderMap) -> Result<(), Box<Response>> {
    // `expect` is fine here: the only path that poisons the fixture
    // lock is a panic while a handler held the write guard, which
    // means the process is already in an undefined state and there
    // is no graceful answer to give the bearer check anyway. Same
    // rationale as the other `fixture lock poisoned` panics.
    #[allow(clippy::unwrap_in_result)]
    let fix = state.shared.fixture.read().expect("fixture lock poisoned");
    match crate::oauth::check_bearer(&fix, &state.shared.token_store, headers) {
        BearerDecision::Allow => Ok(()),
        BearerDecision::Deny(reason) => Err(Box::new(
            reason.apply(
                Json(json!({
                    "type": "urn:ietf:params:jmap:error:forbidden",
                    "status": reason.status().as_u16(),
                    "detail": reason,
                }))
                .into_response(),
            ),
        )),
    }
}

/// Build the HTTP error returned when the forced session-open failure
/// knob (`crate::open_fault::OpenFault`) is armed. `status` is the
/// caller-chosen HTTP status (defaulting to 503 at the arming site);
/// an out-of-range value falls back to 503. The body reuses the
/// JMAP-shaped problem object the other JMAP error paths emit so the
/// failure surface stays uniform; `Client::connect` only needs the
/// non-2xx status to treat the open as failed.
fn open_fault_response(status: u16, detail: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    (
        code,
        Json(json!({
            "type": "urn:ietf:params:jmap:error:serverUnavailable",
            "status": status,
            "detail": detail,
        })),
    )
        .into_response()
}

/// Blob-download endpoint per RFC 8620 §6.2. The session resource
/// advertises the URL template `/jmap/download/{accountId}/{blobId}/
/// {name}` plus an `accept` query string; we accept any path-shape
/// the client renders and resolve `blob_id` against the emails of the
/// path's `accountId` that JMAP can see (a message hidden by IMAP
/// `\Deleted` serves no blob, RFC 8621 section 4.1.1). Filenames are
/// echoed in `Content-Disposition` but otherwise unused for resolution.
async fn download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((account_id, blob_id, _name)): Path<(String, String, String)>,
) -> Response {
    if let Err(deny) = enforce_bearer(&state, &headers) {
        return *deny;
    }
    state.shared.latency.sleep_for_attachment(&blob_id).await;
    let fixture = state.shared.fixture.read().expect("fixture lock poisoned");
    for email in fixture.jmap_emails_for(&account_id) {
        // Whole-message RFC 822 blob. The Email reports either the
        // generated id or the unchanged upload id; the client's
        // raw-message read takes that
        // `blobId` off an `Email/get` and downloads it to scan the
        // assembled message (e.g. for a `Disposition-Notification-To`
        // MDN request). Serve the same byte stream the IMAP `BODY[]` /
        // Graph `$value` surfaces emit so all three agree.
        if blob_id == crate::jmap::message_blob_id(email) {
            let raw = crate::imap::assembled_rfc822(email);
            return (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "message/rfc822".to_string()),
                    (header::CONTENT_DISPOSITION, "attachment".to_string()),
                ],
                Body::from(raw),
            )
                .into_response();
        }
        if let Some((mime, part)) = crate::jmap::raw_body_blob(email, &blob_id).or_else(|| {
            crate::jmap::body_blob(email, &blob_id).map(|(mime, part)| (mime, part.as_bytes()))
        }) {
            return (
                StatusCode::OK,
                [(header::CONTENT_TYPE, mime.to_string())],
                Body::from(part.to_vec()),
            )
                .into_response();
        }
        for att in &email.attachments {
            if att.blob_id == blob_id {
                // RFC 5987 `filename*=UTF-8''<percent-encoded>`
                // form. Avoids splicing a fixture-supplied name
                // unquoted into the header, which would let `"`
                // or CRLF in the name break header framing or
                // inject another field. All modern user agents
                // honour the `filename*` form.
                let disposition = format!(
                    "{}; filename*=UTF-8''{}",
                    att.disposition.as_str(),
                    rfc5987_encode(&att.name),
                );
                return (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, att.content_type.clone()),
                        (header::CONTENT_DISPOSITION, disposition),
                    ],
                    Body::from(att.data.clone()),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "type": "urn:ietf:params:jmap:error:notFound",
            "status": 404,
            "detail": format!("blob {blob_id} not found"),
        })),
    )
        .into_response()
}

/// Blob-upload endpoint per RFC 8620 §6.1. The session resource
/// advertises the URL template `/jmap/upload/{accountId}`; the client
/// POSTs raw octets with a `Content-Type` and receives
/// `{ accountId, blobId, type, size }`. The client's raw-send path uploads
/// the assembled RFC 822 message here, then references the returned
/// `blobId` from an `Email/import`. The bytes are stashed in
/// `Fixture::uploaded_blobs` so `Email/import` can project them. Bearer-
/// gated under `[oauth] enforce`. Records a `("jmap", "Blob/upload")`
/// request-log entry so a harness can assert the upload fired.
async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    Path(account_id): Path<String>,
    body: crate::web::Bytes,
) -> Response {
    if let Err(deny) = enforce_bearer(&state, &headers) {
        return *deny;
    }
    state.shared.latency.sleep_for("jmap").await;
    state.shared.request_log.record_with_conn(
        "jmap",
        "Blob/upload".to_string(),
        json!({ "account_id": account_id }),
        connection_id,
    );
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let size = body.len();
    let blob_id = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        // A blob belongs to the account it was uploaded to (RFC 8620
        // section 6.1), so the path must name a declared account; a
        // blob no account could ever consume is refused, not stored.
        if fix.account(&account_id).is_none() {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "type": "urn:ietf:params:jmap:error:notFound",
                    "status": 404,
                    "detail": format!("account {account_id} not found"),
                })),
            )
                .into_response();
        }
        fix.store_uploaded_blob(account_id.clone(), content_type.clone(), body.to_vec())
    };
    (
        StatusCode::CREATED,
        Json(json!({
            "accountId": account_id,
            "blobId": blob_id,
            "type": content_type,
            "size": size,
        })),
    )
        .into_response()
}

/// JMAP WebSocket push endpoint (RFC 8887). A client upgrades here for
/// the `StateChange` channel advertised in the session's
/// `urn:ietf:params:jmap:websocket` capability. On upgrade we resolve
/// the caller's account from the bearer (same resolution as the session
/// resource), register a push listener in the [`crate::push::PushHub`]
/// keyed by that account, and stream every `StateChange` frame the
/// state-mutation trigger emits for it.
///
/// Inbound frames are accepted leniently: a `WebSocketPushEnable`
/// request (RFC 8887 §4) is acked into the push channel by virtue of
/// the registration already being live; any other text frame is
/// ignored (the mock does not serve JMAP method calls over WebSocket
/// in v0). A close frame, a transport error, or a dropped receiver
/// tears the registration down.
async fn jmap_ws(State(state): State<AppState>, headers: HeaderMap, req: Request) -> Response {
    let account_id = {
        let fix = state.shared.fixture.read().expect("fixture lock poisoned");
        crate::oauth::account_from_bearer(&fix, &state.shared.token_store, &headers)
    };
    let Some(head) = req.extensions().get::<straumr_server::OwnedRequestHead>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let policy = straumr_ws::AcceptPolicy::new()
        .with_endpoint(straumr_ws::Endpoint::Known(straumr_ws::Transport::Plain))
        .with_protocols(&["jmap"])
        .expect("valid subprotocol");
    let reply = match policy.upgrade(&head.view()) {
        Ok(upgrade) => {
            let (response, connection) = upgrade.into_parts();
            let rx = state.shared.push.register_jmap_ws(account_id);
            straumr_server::web::Reply::upgrade(response, (connection, rx))
        }
        Err(refusal) => refusal.response().into(),
    };
    let status = StatusCode::from_u16(reply.response().status().as_u16()).expect("HTTP status");
    (status, Body::Upgrade(Box::new(reply))).into_response()
}

type Subscription = (
    straumr_ws::Connection,
    tokio::sync::mpsc::UnboundedReceiver<String>,
);

/// Forward push frames and let the WebSocket driver process control frames.
pub(crate) async fn jmap_ws_loop(
    up: straumr_server::web::Upgraded<Box<dyn crate::tls::Stream>>,
) -> std::io::Result<()> {
    use straumr_ws::{Message, tokio::WebSocket};
    let (connection, mut rx) = *up
        .state
        .downcast::<Subscription>()
        .map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let mut socket = WebSocket::from_upgraded(up.stream, &up.leftover, connection);
    loop {
        tokio::select! {
            frame = rx.recv() => {
                match frame {
                    Some(text) => {
                        if socket.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    // Accept and ignore client frames (e.g.
                    // WebSocketPushEnable); the registration is already
                    // live so push flows regardless.
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
    Ok(())
}

/// Percent-encode `s` for use as the value of an RFC 5987
/// `filename*=UTF-8''...` parameter. Per the spec, only `attr-char`
/// (ALPHA / DIGIT / `! # $ & + - . ^ _ \` | ~`) passes through
/// unescaped; everything else (including space, `"`, `'`, `*`, `,`,
/// `;`, `=`, CTLs, and any non-ASCII byte) is `%HH` encoded against
/// the UTF-8 byte stream.
pub(crate) fn rfc5987_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let pass_through = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if pass_through {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}
