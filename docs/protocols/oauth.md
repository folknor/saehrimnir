# OAuth surface

Mock OAuth 2.0 provider mounted on the JMAP HTTP listener (the
JMAP port from the readiness sentinel). The harness passes
`token_url = http://<jmap_endpoint>/oauth/token` and
`user_info_url = http://<jmap_endpoint>/oauth/userinfo` to
ratatoskr's `oauth.exchange_code`; there is no separate listener.

The mock is permissive by design - any well-formed request body
is accepted, no `client_id` / `client_secret` / `redirect_uri`
validation. The point is to exercise ratatoskr's code paths, not
to certify against a real provider.

## Endpoints

### `POST /oauth/token`

Accepts both `application/x-www-form-urlencoded` and
`application/json` bodies. Form bodies decode by the URL Standard
rules (`+` is a space, a malformed `%XY` stays literal, a bare key is
an empty value, a repeated key keeps its last value). Recognised
`grant_type` values:

- `authorization_code` - the harness drove `oauth.exchange_code`
  and wants to swap a synthetic auth code for tokens.
- `refresh_token` - the harness is rotating tokens.

Any other `grant_type` -> 400 with
`{"error": "unsupported_grant_type", ...}`.

A `refresh_token` grant whose `refresh_token` has been REVOKED (see
`/test/oauth/invalidate` below) -> 400 with
`{"error": "invalid_grant", "error_description": "refresh token has
been revoked"}`, minting nothing. So does one presenting an ACCESS
token as its `refresh_token` - a live one, or any string in the
`mock-access-` namespace, which is reserved for access tokens -
with `"error_description": "presented token is not a refresh
token"`. Both checks apply even when `account_id` is given. Those
are the only ways a refresh fails: an unknown, never-issued refresh
string still succeeds (it falls back to the primary account,
matching the permissive baseline). The revocation rejection is what
makes an unrecoverable provider auth failure reachable.

Optional `account_id` field (form or JSON) binds the minted token
to a specific declared `[[account]]`. Absent / empty: a
`refresh_token` grant presenting a live refresh token binds to that
token's account; otherwise the primary account. An unknown id -> 400 with
`{"error": "invalid_request", ...}`. The Google-family listeners
(Gmail, gcal, People) use the token's account on every read, so
this knob is what enables Gmail / gcal / People multi-account
testing. Real OAuth providers don't expose it; clients that don't
set it get the single-account behaviour.

Successful response (200):

```json
{
  "access_token": "mock-access-1",
  "token_type": "Bearer",
  "expires_in": 3600,
  "refresh_token": "mock-refresh-2",
  "scope": "openid email profile"
}
```

Token strings are `mock-access-{n}` / `mock-refresh-{n}`, `n` from
one counter that advances per token and that
`POST /test/fixture/reset` rewinds to 0. Nothing from the request
body enters a token. The same request sequence after a reset
therefore reissues the same strings - possibly bound to different
accounts, which is why a client must discard its credentials across
a reset (`docs/orchestration.md`). `expires_in` is pinned at
3600; the mock never advances time so tokens never expire on their
own.

Token kinds do not cross: only an access token authenticates
(userinfo, every bearer-enforced listener, IMAP / SMTP SASL), and
only a refresh token binds a refresh grant.

### `GET /oauth/userinfo`

Userinfo, listener enforcement, and bearer-based account selection
share one parser. The scheme is case-insensitive and requires one or
more ASCII spaces before the token. A tab is allowed in surrounding
field whitespace, but is invalid between the scheme and token. The
token consists of one or more ASCII letters, digits, or characters
from `-._~+/`, optionally followed by one or more `=` characters
(RFC 6750 section 2.1 and RFC 9110 section 11.1).

Denials follow RFC 6750 section 3:

- no `Authorization` header, or a non-Bearer scheme: 401, bare
  `WWW-Authenticate: Bearer`, empty body;
- a malformed Bearer header, a repeated `Authorization` field, or a
  non-ASCII field value: 400,
  `WWW-Authenticate: Bearer error="invalid_request"`, JSON
  `{ error, error_description }`;
- a token without an active access binding to a declared account
  (unknown, invalidated, a refresh token, or bound to an undeclared account): 401,
  `WWW-Authenticate: Bearer error="invalid_token"`, JSON
  `{ error, error_description }`.

200 returns the token's account claims:

```json
{
  "sub": "<token-account.id>",
  "email": "<token-account.name>",
  "email_verified": true,
  "name": "<token-account.name>",
  "iss": "<fixture.oauth.issuer>"
}
```

Email and name both source from the token's account `name` field
(which is email-shaped, see `docs/fixture-format.md`).

### `POST /test/oauth/invalidate`

Test-only admin route. Body `{"token": "..."}`. Removes the token
from the active set so subsequent userinfo / bearer-enforced
requests reject it.

- 204 on success
- 404 if the token wasn't active

Revocation cascade: invalidating a token also REVOKES the associated
refresh token(s). Invalidating an access token revokes the refresh
token minted alongside it on the same `/oauth/token` response;
invalidating a refresh token revokes it directly. A revoked refresh
token is rejected by the `refresh_token` grant with
`400 invalid_grant` (see `/oauth/token` above). So a gate that invalidates an
account's access token forces an unrecoverable auth failure: the
client's follow-up `refresh_token` grant fails instead of minting a
fresh access token. Only explicitly invalidated refresh tokens are
revoked; an unknown-but-not-revoked one keeps the primary fallback. `POST /test/fixture/reset` clears the revoked
set along with the active tokens.

## Bearer enforcement on mail listeners

Gated by `fixture.oauth.enforce`, default `false` (no auth checked).
With enforcement off, bearer-based account selection still uses a
valid account binding when available and falls back to the primary
account otherwise.

When `true`, a refused request is classified exactly as userinfo
classifies it (`oauth::BearerFailure`, one rule for every listener):

| Request carries | Status | `WWW-Authenticate` |
|---|---|---|
| no `Authorization`, or a non-Bearer scheme | 401 | `Bearer` |
| a malformed Bearer header, a repeated field, or a non-ASCII field value | 400 | `Bearer error="invalid_request"` |
| a token without an active access binding to a declared account | 401 | `Bearer error="invalid_token"` |

Each listener keeps its own body envelope, with the class status in
it where the envelope carries one:

- Microsoft Graph `/v1.0/...` -> the Graph error envelope
  `{"error": {"code": "InvalidAuthenticationToken", "message": "..."}}`.
- Gmail `/gmail/v1/...`, Google Calendar `/calendar/v3/...` and People
  `/v1/...` -> the Google error envelope (reason `authError`,
  `error.code` the HTTP status; People adds its canonical
  `error.status`).
- CalDAV, CardDAV (every verb) and EWS + Autodiscover
  (`/EWS/Exchange.asmx`, `/[Aa]utodiscover/...`) -> empty body, the
  status and challenge alone. DAV has no shared response-body schema,
  and a SOAP client classifies the HTTP status before parsing any
  body. EWS answers identically on the dedicated listener and the
  co-mount on the Graph listener (the EWS router carries its own
  layer, because it is merged into the Graph router after Graph's
  layers wrap it).
- JMAP `/jmap/session`, `/jmap/api`, and `/jmap/download/*` use
  `routes::enforce_bearer` and return the JMAP problem body
  `{"type": "urn:ietf:params:jmap:error:forbidden", "status": 401,
  "detail": "..."}`, with `status` and the challenge set by the class.
- IMAP and SMTP are unaffected; they have their own auth surfaces.

The bearer must be an active access token bound to an account the fixture
declares. This also applies to tokens minted directly in the store. A refused
request never reaches a listener's request tap, so it records no row
in `GET /test/requests` and fires no announce trigger (the response
file sink still sees it). `POST /test/fixture/reset` clears the
store along with the request and submission logs.

## Things ratatoskr should ignore (or that are out of scope)

- No `/oauth/authorize` endpoint. The mock accepts any `code` value
  at `/oauth/token`; drive it headless via the harness.
- No `/oauth/jwks`, no signed JWTs. Tokens are opaque strings.
  ratatoskr's OAuth client treats them as opaque too, so there's
  nothing to verify.
- No PKCE, no state-parameter checking, no nonce echo.
- No multiple-account-per-token. A minted token names one account
  for its lifetime; mint a fresh token to change account.
