//! OAuth 2.0 / OIDC mock provider.
//!
//! Mounted on the JMAP HTTP listener under `/oauth/...` plus the
//! test-only admin route `/test/oauth/invalidate`. Designed to
//! unblock ratatoskr's `oauth.exchange_code` headless drive: the
//! harness passes `token_url` + `user_info_url` shaped at the JMAP
//! HTTP base, so all OAuth wire endpoints land on that single
//! listener.
//!
//! Endpoints:
//!
//!   - `POST /oauth/token` - accepts both
//!     `grant_type=authorization_code` and `grant_type=refresh_token`.
//!     v0 doesn't validate `client_id` / `client_secret` /
//!     `redirect_uri` because the binary is a test mock; any
//!     well-formed body succeeds. Returns a deterministic
//!     `access_token` (see Determinism below). `expires_in` is
//!     pinned at 3600 (one hour); the mock never advances time so
//!     tokens never expire on their own.
//!   - `GET /oauth/userinfo` - reads `Authorization: Bearer
//!     <token>`, looks the token up in the store, returns
//!     `{ sub, email, email_verified, name, iss }`; denials follow
//!     RFC 6750 ([`BearerFailure`]). Email + name come from the token's
//!     account `name`; `sub` is the account id; `iss` is
//!     `fixture.oauth.issuer`.
//!   - `POST /test/oauth/invalidate` - admin route. Body
//!     `{"token": "..."}`. Removes the token from the store so
//!     subsequent userinfo / bearer-validated requests are refused. 204 on
//!     success; 404 if the token wasn't active. Also REVOKES the
//!     associated refresh token: invalidating an access token
//!     revokes the refresh token it was minted with, and
//!     invalidating a refresh token revokes it directly. A revoked
//!     refresh token makes the `refresh_token` grant return
//!     `400 invalid_grant` instead of minting a fresh access token,
//!     so a gate can force an UNRECOVERABLE provider auth failure.
//!     An unknown-but-not-revoked refresh token keeps the primary
//!     fallback.
//!
//! Bearer enforcement on every HTTP protocol listener is gated by
//! `fixture.oauth.enforce`. When `false` (default), all listeners
//! accept any bearer (or none) per the "no auth in v0" baseline.
//! When `true`, requests without a valid
//! `Authorization: Bearer <active-token>` header receive a
//! protocol-shaped 401 / error envelope. Each listener applies the
//! shared [`check_bearer`] decision in its own middleware (JMAP per
//! handler); `docs/protocols/oauth.md` lists them. IMAP
//! and SMTP have their own auth surfaces and are unaffected.
//!
//! Determinism: token strings are `mock-access-{n}` and
//! `mock-refresh-{n}`, `n` drawn from one counter that
//! `POST /test/fixture/reset` rewinds to zero. The same sequence of
//! token requests after a reset therefore reissues the same strings,
//! in issuance order. Nothing derived from the request body enters a
//! token: a body hash would add no uniqueness the counter does not
//! already give, and it let anyone holding a token test guesses at a
//! low-entropy `client_secret`.
//!
//! Token kind is tracked separately from the grant that minted it.
//! Only an ACCESS token authenticates (bearer enforcement, userinfo,
//! IMAP / SMTP SASL); only a REFRESH token binds a `refresh_token`
//! grant to its account.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fixture::Fixture;

/// Shared, cheap-to-clone token store. Tracks every active token
/// (access tokens minted by `/oauth/token`, plus any pre-seeded
/// tokens from a fixture). Removed entries no longer authenticate.
#[derive(Debug, Clone, Default)]
pub struct TokenStore(Arc<Mutex<TokenStoreInner>>);

#[derive(Debug, Default)]
struct TokenStoreInner {
    /// Active tokens. Key = token string, value = arbitrary metadata
    /// (currently only the originating grant type).
    tokens: HashMap<String, TokenMetadata>,
    /// Refresh tokens that have been EXPLICITLY revoked (via
    /// `/test/oauth/invalidate`, either directly or as the refresh
    /// token paired with an invalidated access token). A refresh
    /// token in this set is rejected by the `refresh_token` grant
    /// with `400 invalid_grant`, instead of the default
    /// "unknown-token falls back to primary" behaviour. This is what
    /// makes an UNRECOVERABLE provider auth failure reachable: a
    /// revoked refresh can never mint a fresh access token. Only
    /// tokens explicitly invalidated land here; a merely
    /// unknown-but-not-revoked refresh token keeps the primary
    /// fallback.
    revoked_refresh: HashSet<String>,
    /// Monotonic counter for token suffixes. Resets to 0 on
    /// `clear()`.
    counter: u64,
}

/// What a token may be used for. Distinct from the grant type that
/// minted it: both grants issue one token of each kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenKind {
    /// Presented as `Authorization: Bearer` / SASL bearer.
    Access,
    /// Presented as `refresh_token` on a `refresh_token` grant.
    Refresh,
}

impl TokenKind {
    fn prefix(self) -> &'static str {
        match self {
            TokenKind::Access => "mock-access-",
            TokenKind::Refresh => "mock-refresh-",
        }
    }
}

/// Why a `refresh_token` grant was refused (`400 invalid_grant`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRejection {
    /// The refresh token was explicitly invalidated.
    Revoked,
    /// The presented string is an access token (live, or a retired
    /// one recognised by the reserved `mock-access-` namespace).
    NotARefreshToken,
}

#[derive(Debug, Clone)]
pub struct TokenMetadata {
    pub kind: TokenKind,
    pub grant_type: String,
    /// Declared account id this token authorizes. The OAuth
    /// userinfo endpoint serves this account's claims; the
    /// Google-family listeners (Gmail, gcal, People) scope reads
    /// to it. `/oauth/token` defaults to the fixture's primary
    /// account when the client doesn't specify one.
    pub account_id: String,
    /// For an access token: the refresh token minted alongside it
    /// on the same `/oauth/token` response, if any. Lets
    /// `invalidate()` revoke the paired refresh so a subsequent
    /// `refresh_token` grant cannot silently recover the session.
    /// `None` for refresh tokens and for tokens minted directly via
    /// `mint()` (which has no paired refresh to record).
    pub paired_refresh: Option<String>,
}

impl TokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint a lone ACCESS token bound to `account_id`, with no paired
    /// refresh token. Registered as active before this returns. The
    /// direct entry point tests use to stage a bearer without going
    /// through `/oauth/token`.
    pub fn mint(&self, grant_type: &str, account_id: &str) -> String {
        let mut inner = self.0.lock().expect("oauth token store poisoned");
        inner.register(TokenKind::Access, grant_type, account_id)
    }

    /// The `/oauth/token` issuance step, as one critical section: judge
    /// the presented refresh credential, resolve the account, mint the
    /// access + refresh pair and record the pairing. One lock
    /// acquisition so a concurrent reset or invalidation cannot land
    /// between the check and the mint, or split the pair.
    ///
    /// `presented_refresh` is the `refresh_token` field of a
    /// `refresh_token` grant (`None` for any other grant, or when the
    /// field is absent). It is refused when explicitly revoked, or
    /// when it is an access token rather than a refresh token. Any
    /// other string (unknown, never issued) is accepted, preserving the
    /// permissive "any refresh works" baseline. `resolve` receives the
    /// account the presented refresh token is bound to, if it is a live
    /// refresh token, and returns the account to mint for. Callers
    /// holding the fixture guard must take it before calling this
    /// (fixture before store, the one lock order).
    #[allow(clippy::unwrap_in_result)] // the Err is a refusal; a poisoned store lock is a bug, not a refusal
    pub fn issue(
        &self,
        grant_type: &str,
        presented_refresh: Option<&str>,
        resolve: impl FnOnce(Option<&str>) -> String,
    ) -> Result<(String, String), RefreshRejection> {
        let mut inner = self.0.lock().expect("oauth token store poisoned");
        let mut bound = None;
        if let Some(rt) = presented_refresh {
            if inner.revoked_refresh.contains(rt) {
                return Err(RefreshRejection::Revoked);
            }
            // The `mock-access-` namespace is reserved for access
            // tokens, so a RETIRED access token (no longer in the
            // store) is refused as well as a live one.
            if rt.starts_with(TokenKind::Access.prefix()) {
                return Err(RefreshRejection::NotARefreshToken);
            }
            match inner.tokens.get(rt) {
                Some(meta) if meta.kind == TokenKind::Access => {
                    return Err(RefreshRejection::NotARefreshToken);
                }
                Some(meta) => bound = Some(meta.account_id.clone()),
                None => {}
            }
        }
        let account_id = resolve(bound.as_deref());
        let access = inner.register(TokenKind::Access, grant_type, &account_id);
        let refresh = inner.register(TokenKind::Refresh, "refresh", &account_id);
        if let Some(meta) = inner.tokens.get_mut(&access) {
            meta.paired_refresh = Some(refresh.clone());
        }
        Ok((access, refresh))
    }

    /// True iff `token` is a refresh token that has been explicitly
    /// revoked. The `refresh_token` grant consults this to reject a
    /// revoked refresh with `invalid_grant` rather than falling back
    /// to primary.
    pub fn is_refresh_revoked(&self, token: &str) -> bool {
        self.0
            .lock()
            .expect("oauth token store poisoned")
            .revoked_refresh
            .contains(token)
    }

    /// True iff `token` is registered, of EITHER kind. Registration
    /// only; whether it authenticates is
    /// [`TokenStore::account_for_access_token`].
    pub fn is_active(&self, token: &str) -> bool {
        self.0
            .lock()
            .expect("oauth token store poisoned")
            .tokens
            .contains_key(token)
    }

    /// The account an ACCESS token authorizes. `None` for unknown /
    /// invalidated tokens and for refresh tokens, which never
    /// authenticate a request; callers map that to the
    /// protocol-appropriate fallback (Google-family listeners fall
    /// back to the primary account when the bearer is missing or
    /// unknown, matching the no-auth baseline).
    pub fn account_for_access_token(&self, token: &str) -> Option<String> {
        self.0
            .lock()
            .expect("oauth token store poisoned")
            .tokens
            .get(token)
            .filter(|m| m.kind == TokenKind::Access)
            .map(|m| m.account_id.clone())
    }

    /// Remove a token, marking any associated refresh token(s) as
    /// revoked. Returns `true` if `token` was present.
    ///
    /// Revocation cascade:
    /// - If `token` is an access token with a paired refresh (the
    ///   common case: the gate invalidates the access token it
    ///   received from `/oauth/token`), the paired refresh is removed
    ///   from the active set AND added to `revoked_refresh`, so a
    ///   follow-up `refresh_token` grant is rejected instead of
    ///   silently minting a new access token.
    /// - If `token` is itself a refresh token, it is likewise marked
    ///   revoked.
    ///
    /// A refresh token that was never explicitly invalidated is NOT
    /// revoked, so the "unknown token falls back to primary" mock
    /// behaviour other tests rely on is untouched.
    pub fn invalidate(&self, token: &str) -> bool {
        let mut inner = self.0.lock().expect("oauth token store poisoned");
        let removed = inner.tokens.remove(token);
        if let Some(meta) = &removed {
            // Invalidating a refresh token directly revokes it.
            if meta.kind == TokenKind::Refresh {
                inner.revoked_refresh.insert(token.to_string());
            }
            // Invalidating an access token revokes its paired refresh.
            if let Some(rt) = meta.paired_refresh.clone() {
                inner.tokens.remove(&rt);
                inner.revoked_refresh.insert(rt);
            }
        }
        removed.is_some()
    }

    /// Reset to the post-load baseline: no tokens, counter back to
    /// zero. Wired through `POST /test/fixture/reset` so harness
    /// scripts get deterministic token strings across cohort
    /// cycles.
    ///
    /// Determinism gotcha: after `clear()` the counter restarts, so
    /// the n-th token issued after a reset has the same string as the
    /// n-th issued before it - possibly bound to a DIFFERENT account,
    /// since nothing but the counter goes into the string. That is the
    /// contract (byte-identical wire output across resets), and it is
    /// why `docs/orchestration.md` requires a client to discard
    /// every credential it holds across a reset: a pre-reset token
    /// that is presented again may have been re-registered for someone
    /// else. Tests that need resurrected-token detection should compare
    /// token identity against a `snapshot()` taken before the reset.
    pub fn clear(&self) {
        let mut inner = self.0.lock().expect("oauth token store poisoned");
        inner.tokens.clear();
        inner.revoked_refresh.clear();
        inner.counter = 0;
    }

    pub fn active_count(&self) -> usize {
        self.0
            .lock()
            .expect("oauth token store poisoned")
            .tokens
            .len()
    }
}

impl TokenStoreInner {
    /// Draw the next counter value and register a token of `kind`.
    fn register(&mut self, kind: TokenKind, grant_type: &str, account_id: &str) -> String {
        self.counter += 1;
        let token = format!("{}{}", kind.prefix(), self.counter);
        self.tokens.insert(
            token.clone(),
            TokenMetadata {
                kind,
                grant_type: grant_type.to_string(),
                account_id: account_id.to_string(),
                paired_refresh: None,
            },
        );
        token
    }
}

// ── HTTP handlers ───────────────────────────────────────────────────

/// `POST /oauth/token`. Accepts form-encoded
/// (`application/x-www-form-urlencoded`) or JSON body. Both
/// `grant_type=authorization_code` and `grant_type=refresh_token`
/// are recognised; v0 doesn't distinguish their behaviours beyond
/// echoing the grant type into token metadata.
#[derive(Clone)]
pub struct TokenEndpointState {
    pub fixture: crate::shared::FixtureHandle,
    pub store: TokenStore,
}

pub async fn token_endpoint(
    State(state): State<TokenEndpointState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let form = parse_token_body(&headers, &body);
    let grant_type = form.get("grant_type").map(String::as_str).unwrap_or("");
    if grant_type != "authorization_code" && grant_type != "refresh_token" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "unsupported_grant_type",
                "error_description":
                    "v0 supports authorization_code and refresh_token grants only"
            })),
        )
            .into_response();
    }

    // Resolve the account the token is for. An explicit `account_id`
    // (form or JSON) wins and selects a non-primary account; unknown
    // account_id rejects with 400. Real OAuth providers don't expose
    // an `account_id` knob on the token endpoint, but the wire shape
    // is invisible to clients that don't set it.
    //
    // Without an explicit account_id, a `refresh_token` grant resolves
    // the account from the *presented refresh token*: at mint time the
    // refresh token was bound to its account, and real Google likewise
    // derives the account from the refresh token, not a side channel.
    // Looking up the refresh token preserves secondary-account scope
    // when the request omits account_id. Missing or unknown refresh
    // tokens fall back to primary. Only the refresh grant consults the
    // refresh token for account selection.
    //
    // The fixture guard is taken before the store lock inside `issue`
    // (the one lock order) and held across it.
    let fixture = state.fixture.read().expect("fixture lock poisoned");
    let explicit = match form.get("account_id").map(String::as_str) {
        Some(id) if !id.is_empty() => match fixture.account(id) {
            Some(a) => Some(a.id.clone()),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "invalid_request",
                        "error_description": format!(
                            "account_id {id:?} does not match any declared account"
                        ),
                    })),
                )
                    .into_response();
            }
        },
        _ => None,
    };
    let presented_refresh = if grant_type == "refresh_token" {
        form.get("refresh_token").map(String::as_str)
    } else {
        None
    };

    // Both grants issue a refresh token alongside the access token, so
    // a client that exchanges a code can immediately refresh - mirrors
    // real provider behaviour. The refresh inherits the access token's
    // account binding, and the pairing lets invalidating the access
    // token revoke it.
    //
    // A refresh token that was EXPLICITLY invalidated (directly, or as
    // the paired refresh of an invalidated access token) can never mint
    // again: `invalid_grant`, the one path that makes an UNRECOVERABLE
    // provider auth failure reachable. So is an access token presented
    // as a refresh token. Both checks hold even when `account_id` is
    // explicit. An unknown, never-issued string is NOT rejected: it
    // flows on to the primary fallback, the permissive mock baseline.
    let issued = state.store.issue(grant_type, presented_refresh, |bound| {
        explicit
            .or_else(|| {
                bound
                    .filter(|id| fixture.account(id).is_some())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| fixture.primary_account().id.clone())
    });
    drop(fixture);
    let (access_token, refresh_token) = match issued {
        Ok(pair) => pair,
        Err(why) => {
            let description = match why {
                RefreshRejection::Revoked => "refresh token has been revoked",
                RefreshRejection::NotARefreshToken => "presented token is not a refresh token",
            };
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "invalid_grant",
                    "error_description": description,
                })),
            )
                .into_response();
        }
    };

    (
        StatusCode::OK,
        Json(json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": refresh_token,
            "scope": "openid email profile",
        })),
    )
        .into_response()
}

fn parse_token_body(headers: &HeaderMap, body: &[u8]) -> HashMap<String, String> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if content_type.starts_with("application/json") {
        if let Ok(v) = serde_json::from_slice::<Value>(body)
            && let Some(obj) = v.as_object()
        {
            return obj
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
        }
        HashMap::new()
    } else {
        // application/x-www-form-urlencoded (or unknown), parsed by
        // the WHATWG URL Standard rules: `+` is a space, a malformed
        // `%XY` passes through literally, invalid UTF-8 decodes lossily
        // per field, a bare key (no `=`) is a key with an empty value,
        // and a repeated key keeps its last value.
        form_urlencoded::parse(body).into_owned().collect()
    }
}

#[derive(Clone)]
pub struct UserInfoState {
    pub fixture: crate::shared::FixtureHandle,
    pub store: TokenStore,
}

/// `GET /oauth/userinfo`. Reads the bearer, returns the fixture
/// account's identity claims. The denials follow RFC 6750 section 3:
///
/// - no `Authorization` header, or a non-Bearer scheme: 401 with a
///   bare `WWW-Authenticate: Bearer` challenge and no body (no error
///   code when the request carried no Bearer credentials);
/// - a Bearer header that is malformed (empty token, embedded
///   whitespace, a repeated `Authorization` field, non-ASCII bytes):
///   400 with `Bearer error="invalid_request"`;
/// - a well-formed token that does not resolve to an active ACCESS token
///   for a declared account: 401 with
///   `Bearer error="invalid_token"`.
pub async fn userinfo_endpoint(State(state): State<UserInfoState>, headers: HeaderMap) -> Response {
    let token = match classify_authorization(&headers) {
        Authorization::Absent => {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
            )
                .into_response();
        }
        Authorization::Malformed => {
            return bearer_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "malformed Authorization: Bearer header",
            );
        }
        Authorization::Bearer(token) => token,
    };
    let fixture = state.fixture.read().expect("fixture lock poisoned");
    let Some(acct) = account_for_token(&fixture, &state.store, &token) else {
        return bearer_error(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            BearerFailure::Invalid.message(),
        );
    };
    Json(json!({
        "sub": acct.id,
        "email": acct.name,
        "email_verified": true,
        "name": acct.name,
        "iss": fixture.oauth.issuer,
    }))
    .into_response()
}

/// What a request's `Authorization` header amounts to, for a surface
/// that answers each case differently (userinfo).
enum Authorization {
    /// No header, or a scheme other than Bearer.
    Absent,
    /// Bearer scheme, but not a usable single token.
    Malformed,
    Bearer(String),
}

fn classify_authorization(headers: &HeaderMap) -> Authorization {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Authorization::Absent;
    };
    if values.next().is_some() {
        return Authorization::Malformed;
    }
    let Ok(raw) = value.to_str() else {
        return Authorization::Malformed;
    };
    let raw = raw.trim_matches([' ', '\t']);
    let scheme_end = raw.find([' ', '\t']).unwrap_or(raw.len());
    let (scheme, rest) = raw.split_at(scheme_end);
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Authorization::Absent;
    }
    // RFC 6750 section 2.1 and RFC 9110 section 11.1 require 1*SP
    // followed by a nonempty token with optional trailing '=' padding.
    let Some(rest) = rest.strip_prefix(' ') else {
        return Authorization::Malformed;
    };
    let token = rest.trim_start_matches(' ');
    let unpadded = token.trim_end_matches('=');
    if unpadded.is_empty()
        || !unpadded.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
    {
        return Authorization::Malformed;
    }
    Authorization::Bearer(token.to_string())
}

/// An RFC 6750 error response: `Bearer error="<code>"` challenge plus
/// the `{ error, error_description }` JSON body.
fn bearer_error(status: StatusCode, code: &'static str, detail: &str) -> Response {
    (
        status,
        [(header::WWW_AUTHENTICATE, format!("Bearer error=\"{code}\""))],
        Json(json!({
            "error": code,
            "error_description": detail,
        })),
    )
        .into_response()
}

/// `POST /test/oauth/invalidate`. Body: `{"token": "..."}`. 204 on
/// success, 404 if the token wasn't active (helps tests catch
/// typos / double-invalidations).
#[derive(Deserialize)]
pub struct InvalidateBody {
    pub token: String,
}

pub async fn invalidate_endpoint(
    State(store): State<TokenStore>,
    Json(body): Json<InvalidateBody>,
) -> Response {
    if store.invalidate(&body.token) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": "unknown_token",
                "error_description": "token was not active",
            })),
        )
            .into_response()
    }
}

// ── Bearer enforcement helpers ──────────────────────────────────────

/// Extract the raw token from an `Authorization: Bearer <token>`
/// header, if present and well-formed. The scheme matches
/// case-insensitively (RFC 9110 section 11.1: `bearer` is as valid as
/// `Bearer`).
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    match classify_authorization(headers) {
        Authorization::Bearer(token) => Some(token),
        Authorization::Absent | Authorization::Malformed => None,
    }
}

/// Decision for a request hitting one of the bearer-enforced
/// listeners (JMAP, Graph, Gmail, gcal, People, CalDAV, CardDAV, EWS).
pub enum BearerDecision {
    /// Enforcement is off, or the token authorizes a declared account.
    Allow,
    /// Enforcement is on and the request lacks a valid token. The
    /// caller keeps its own body envelope and takes the HTTP status and
    /// `WWW-Authenticate` challenge from the failure class.
    Deny(BearerFailure),
}

/// Why a bearer-enforced request was refused, classified exactly as
/// `GET /oauth/userinfo` classifies it (RFC 6750 section 3), so every
/// listener answers the three cases the same way: no credentials, a
/// malformed Bearer header, a rejected token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BearerFailure {
    /// No `Authorization` header, or a scheme other than Bearer.
    Absent,
    /// Bearer scheme, but not one usable token (empty, embedded
    /// whitespace, repeated header, non-ASCII bytes).
    Malformed,
    /// A well-formed token without an active access binding to a declared account.
    Invalid,
}

impl BearerFailure {
    /// 401 for absent / invalid credentials, 400 for a malformed request
    /// (RFC 6750 section 3.1 `invalid_request`).
    pub fn status(self) -> StatusCode {
        match self {
            Self::Malformed => StatusCode::BAD_REQUEST,
            Self::Absent | Self::Invalid => StatusCode::UNAUTHORIZED,
        }
    }

    /// The `WWW-Authenticate` value: bare `Bearer` when the request
    /// carried no Bearer credentials (no error code, RFC 6750 section
    /// 3.1), else the error code for the class.
    pub fn challenge(self) -> &'static str {
        match self {
            Self::Absent => "Bearer",
            Self::Malformed => "Bearer error=\"invalid_request\"",
            Self::Invalid => "Bearer error=\"invalid_token\"",
        }
    }

    /// Human-readable reason for the protocol envelope's message field.
    pub fn message(self) -> &'static str {
        match self {
            Self::Absent => "missing Authorization: Bearer header",
            Self::Malformed => "malformed Authorization: Bearer header",
            Self::Invalid => "token is not an active access token for a declared account",
        }
    }

    /// Attach this class's challenge to a protocol-shaped response and
    /// force its status, so a listener only supplies the body.
    pub fn apply(self, mut resp: Response) -> Response {
        *resp.status_mut() = self.status();
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            axum::http::HeaderValue::from_static(self.challenge()),
        );
        resp
    }
}

/// Serializes as its [`BearerFailure::message`], so a caller that drops
/// the failure straight into a JSON body (`"detail": reason`) still
/// renders the human-readable reason.
impl Serialize for BearerFailure {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.message())
    }
}

impl std::fmt::Display for BearerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Resolve the account the request's bearer token authorizes,
/// falling back to the fixture's primary account when no bearer
/// is present, the token is unknown / invalidated, or the token
/// points at an account the fixture no longer declares.
///
/// Used by the Google-family listeners (Gmail, gcal, People) to
/// pick which account's resources to serve. Real Google's
/// `users/me` placeholder means "the account this OAuth token
/// was minted for"; the mock honours that by reading the bearer
/// and looking the account up in the token store. Fixtures that
/// don't bind a token (the no-auth baseline) keep getting
/// primary, matching v0 behaviour.
pub fn account_from_bearer(fixture: &Fixture, store: &TokenStore, headers: &HeaderMap) -> String {
    bearer_token(headers)
        .and_then(|token| declared_account_for_token(fixture, store, &token))
        .unwrap_or_else(|| fixture.primary_account().id.clone())
}

/// The account a bearer token binds to, if the token is an active
/// ACCESS token AND the fixture declares the account it was minted
/// for. A refresh token never authenticates. The one rule
/// every listener resolves a bearer through - HTTP, IMAP and SMTP
/// SASL alike - so a token minted directly through
/// [`TokenStore::mint`] for an undeclared id reads as no match
/// rather than binding a session to an account that owns nothing.
/// The store lock is released (the id cloned out) before the fixture
/// is consulted.
pub fn declared_account_for_token(
    fixture: &Fixture,
    store: &TokenStore,
    token: &str,
) -> Option<String> {
    account_for_token(fixture, store, token).map(|account| account.id.clone())
}

fn account_for_token<'a>(
    fixture: &'a Fixture,
    store: &TokenStore,
    token: &str,
) -> Option<&'a crate::fixture::Account> {
    fixture.account(&store.account_for_access_token(token)?)
}

pub fn check_bearer(fixture: &Fixture, store: &TokenStore, headers: &HeaderMap) -> BearerDecision {
    if !fixture.oauth.enforce {
        return BearerDecision::Allow;
    }
    match classify_authorization(headers) {
        Authorization::Absent => BearerDecision::Deny(BearerFailure::Absent),
        Authorization::Malformed => BearerDecision::Deny(BearerFailure::Malformed),
        Authorization::Bearer(t) if account_for_token(fixture, store, &t).is_none() => {
            BearerDecision::Deny(BearerFailure::Invalid)
        }
        Authorization::Bearer(_) => BearerDecision::Allow,
    }
}

// ── Serialisable views for tests ────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct TokenSnapshot {
    pub token: String,
    pub kind: TokenKind,
    pub grant_type: String,
    pub account_id: String,
}

impl TokenStore {
    /// Snapshot of every active token. Used by tests; not exposed
    /// over HTTP (would leak tokens to anyone who can reach the
    /// listener, even in the test mock).
    pub fn snapshot(&self) -> Vec<TokenSnapshot> {
        self.0
            .lock()
            .expect("oauth token store poisoned")
            .tokens
            .iter()
            .map(|(k, v)| TokenSnapshot {
                token: k.clone(),
                kind: v.kind,
                grant_type: v.grant_type.clone(),
                account_id: v.account_id.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Invalidating an access token whose paired refresh has been
    /// recorded revokes that refresh token; a refresh token that was
    /// never explicitly invalidated stays un-revoked (so the primary
    /// fallback in `token_endpoint` still applies to it).
    fn pair(store: &TokenStore) -> (String, String) {
        store
            .issue("authorization_code", None, |_| "acct".to_string())
            .expect("no refresh presented")
    }

    #[tokio::test]
    async fn undeclared_access_binding_is_rejected() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/jmap-oauth.toml");
        let mut fixture = crate::fixture::load(&path).expect("load OAuth fixture");
        fixture.oauth.enforce = true;
        let store = TokenStore::new();
        let token = store.mint("authorization_code", "undeclared");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert!(matches!(
            check_bearer(&fixture, &store, &headers),
            BearerDecision::Deny(BearerFailure::Invalid)
        ));

        fixture.oauth.enforce = false;
        assert!(matches!(
            check_bearer(&fixture, &store, &headers),
            BearerDecision::Allow
        ));
        assert_eq!(
            account_from_bearer(&fixture, &store, &headers),
            fixture.primary_account().id
        );

        let state = UserInfoState {
            fixture: crate::shared::handle(fixture),
            store,
        };
        let response = userinfo_endpoint(State(state), headers).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()[header::WWW_AUTHENTICATE],
            "Bearer error=\"invalid_token\""
        );
    }

    #[test]
    fn invalidate_access_revokes_only_the_paired_refresh() {
        let store = TokenStore::new();
        let (access, refresh) = pair(&store);

        // A second, independent refresh token that is never invalidated.
        let (_, other_refresh) = pair(&store);

        assert!(!store.is_refresh_revoked(&refresh));

        assert!(store.invalidate(&access));

        // The paired refresh is now revoked and no longer active.
        assert!(store.is_refresh_revoked(&refresh));
        assert!(!store.is_active(&refresh));
        // The unrelated refresh token is untouched.
        assert!(!store.is_refresh_revoked(&other_refresh));
        assert!(store.is_active(&other_refresh));
    }

    /// Directly invalidating a refresh token revokes it too.
    #[test]
    fn invalidate_refresh_token_directly_revokes_it() {
        let store = TokenStore::new();
        let (_, refresh) = pair(&store);
        assert!(store.invalidate(&refresh));
        assert!(store.is_refresh_revoked(&refresh));
        assert_eq!(
            store.issue("refresh_token", Some(&refresh), |_| "acct".into()),
            Err(RefreshRejection::Revoked)
        );
    }

    /// Tokens are counter-only and kind-prefixed; nothing of the
    /// request body is in them.
    #[test]
    fn token_strings_are_kind_prefixed_counters() {
        let store = TokenStore::new();
        assert_eq!(
            pair(&store),
            ("mock-access-1".to_string(), "mock-refresh-2".to_string())
        );
        assert_eq!(store.mint("authorization_code", "acct"), "mock-access-3");
    }

    /// A refresh token never authenticates; an access token never
    /// refreshes, live or retired.
    #[test]
    fn token_kinds_do_not_cross() {
        let store = TokenStore::new();
        let (access, refresh) = pair(&store);
        assert_eq!(
            store.account_for_access_token(&access).as_deref(),
            Some("acct")
        );
        assert_eq!(store.account_for_access_token(&refresh), None);

        assert_eq!(
            store.issue("refresh_token", Some(&access), |_| "acct".into()),
            Err(RefreshRejection::NotARefreshToken)
        );
        store.invalidate(&access);
        assert_eq!(
            store.issue("refresh_token", Some(&access), |_| "acct".into()),
            Err(RefreshRejection::NotARefreshToken)
        );
    }

    /// A live refresh token hands its account to the resolver; an
    /// unknown string resolves with no binding and still mints.
    #[test]
    fn refresh_grant_binds_through_the_presented_refresh() {
        let store = TokenStore::new();
        let (_, refresh) = store
            .issue("authorization_code", None, |_| "secondary".into())
            .expect("mint");
        let (access, _) = store
            .issue("refresh_token", Some(&refresh), |bound| {
                assert_eq!(bound, Some("secondary"));
                bound.unwrap_or("primary").to_string()
            })
            .expect("refresh");
        assert_eq!(
            store.account_for_access_token(&access).as_deref(),
            Some("secondary")
        );
        let unknown = store.issue("refresh_token", Some("rt-abc"), |bound| {
            assert_eq!(bound, None);
            "primary".to_string()
        });
        assert!(unknown.is_ok());
    }

    /// Bearer scheme matching is case-insensitive.
    #[test]
    fn bearer_scheme_is_case_insensitive() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "bearer tok".parse().expect("header value"),
        );
        assert_eq!(bearer_token(&headers).as_deref(), Some("tok"));
        headers.insert(
            header::AUTHORIZATION,
            "Basic dXNlcg==".parse().expect("header value"),
        );
        assert_eq!(bearer_token(&headers), None);
    }

    #[test]
    fn bearer_credential_syntax() {
        let mut headers = HeaderMap::new();
        for raw in [
            "Bearer\ttok",
            "Bearer \ttok",
            "Bearer tok extra",
            "Bearer tok\textra",
            "Bearer",
            "Bearer ===",
            "Bearer ab=c",
            "Bearer tok,",
        ] {
            headers.insert(header::AUTHORIZATION, raw.parse().expect("header value"));
            assert!(
                matches!(classify_authorization(&headers), Authorization::Malformed),
                "{raw:?}"
            );
            assert_eq!(bearer_token(&headers), None, "{raw:?}");
        }

        headers.insert(
            header::AUTHORIZATION,
            " \tBeArEr   Az09-._~+/== \t".parse().expect("header value"),
        );
        assert_eq!(bearer_token(&headers).as_deref(), Some("Az09-._~+/=="));
        headers.append(header::AUTHORIZATION, "Bearer other".parse().unwrap());
        assert!(matches!(
            classify_authorization(&headers),
            Authorization::Malformed
        ));
        assert_eq!(bearer_token(&headers), None);
    }

    /// The form parser follows the URL Standard.
    #[test]
    fn form_body_decodes_percent_and_plus() {
        let parsed = parse_token_body(
            &HeaderMap::new(),
            b"grant_type=refresh_token&refresh_token=a%2Bb+c%2&x",
        );
        assert_eq!(parsed["refresh_token"], "a+b c%2");
        assert_eq!(parsed["x"], "");
    }

    /// A never-issued refresh token is not considered revoked, and
    /// `clear()` wipes the revoked set so byte-stable resets stay
    /// clean.
    #[test]
    fn unknown_refresh_not_revoked_and_clear_resets_revocations() {
        let store = TokenStore::new();
        assert!(!store.is_refresh_revoked("never-issued"));

        let (access, refresh) = pair(&store);
        store.invalidate(&access);
        assert!(store.is_refresh_revoked(&refresh));

        store.clear();
        assert!(!store.is_refresh_revoked(&refresh));
    }
}
