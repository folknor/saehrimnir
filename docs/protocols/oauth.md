# OAuth 2.0

Use the JMAP HTTP base from the [readiness file](../orchestration.md)
for all three endpoints, even when testing another protocol. The
provider is available with every fixture. By default you can use it
to select accounts without requiring clients to authenticate.

## Test a login and a failed refresh

Use `fixtures/jmap-oauth.toml` or add this block to your fixture.
In Lua call `oauth({ enforce = true })` once. The issuer shown is the
default and controls the userinfo `iss` claim independently of
[OIDC discovery](discovery.md).

```toml
[oauth]
enforce = true
issuer = "https://saehrimnir.test/oauth"
```

1. Send `POST /oauth/token` with `Content-Type: application/json` and
   `{"grant_type":"authorization_code","code":"test"}`. On a fresh
   server the first successful exchange returns HTTP 200 and the pair below.
2. Send `Authorization: Bearer mock-access-1` to `GET /oauth/userinfo`
   and the protocol endpoint, for example `GET /jmap/session`.
3. Send `POST /test/oauth/invalidate` with JSON `{"token":"mock-access-1"}`.
   Expect 204. Reusing the access token now gives 401 on both requests.
4. Send `POST /oauth/token` with JSON
   `{"grant_type":"refresh_token","refresh_token":"mock-refresh-2"}`.
   Expect 400 `invalid_grant`. Exchange another code to recover.

```json
{
  "access_token": "mock-access-1",
  "token_type": "Bearer",
  "expires_in": 3600,
  "refresh_token": "mock-refresh-2",
  "scope": "openid email profile"
}
```

The mock has no browser authorization endpoint, JWKS or signed JWTs.
It ignores client credentials, redirect URI, state, nonce and PKCE.
Scope and lifetime in the reply are fixed. Tokens never expire on
their own.

## POST /oauth/token

Both grants issue a new pair of opaque tokens. A successful refresh
leaves the old pair usable. Send a JSON object with string values
(`application/json`) or a form (`application/x-www-form-urlencoded`).
Non-string JSON fields are ignored. Invalid JSON or a non-object
counts as an empty request. Other content types use form decoding,
where `+` means space, malformed percent escapes stay literal, a bare
key has an empty value and the last value of a repeated key wins.

- `grant_type=authorization_code` accepts any code, even an omitted one.
- `grant_type=refresh_token` accepts a live refresh token in
  `refresh_token`. **Missing and unknown refresh tokens also succeed**
  unless they fall under the refusals below. Use explicit invalidation to
  exercise a failed refresh.

To select an account, add `account_id` with a declared `[[account]]` id
to either grant. For example, `grant_type=authorization_code&account_id=work`
selects `work`. A nonempty explicit id takes precedence even on refresh.
Otherwise a live refresh token keeps its account, and all other successful
requests select the primary account. Only access tokens identify callers
on protocol requests.

Errors return HTTP 400 with JSON `error` and `error_description`, without
issuing tokens. Checks run in this order.

| Condition | `error` |
|---|---|
| Missing or unsupported `grant_type` | `unsupported_grant_type` |
| Unknown nonempty `account_id` | `invalid_request` |
| Explicitly revoked refresh token on a refresh grant | `invalid_grant` (`refresh token has been revoked`) |
| Refresh grant presenting an access token or any string starting with `mock-access-` | `invalid_grant` (`presented token is not a refresh token`) |

## GET /oauth/userinfo

This endpoint always requires a valid bearer. With the example fixture,
the successful response is HTTP 200 with these claims. Both `email` and
`name` come from the selected account's `name`, and `sub` is its id.

```json
{
  "sub": "account-1",
  "email": "test@example.com",
  "email_verified": true,
  "name": "test@example.com",
  "iss": "https://saehrimnir.test/oauth"
}
```

## POST /test/oauth/invalidate

Send JSON `{"token":"..."}` without authentication. An active token
gives 204. An unknown or already removed token gives 404.

- Invalidate an access token to remove it and revoke the refresh token
  issued in the same response. Other pairs for the account survive.
- Invalidate a refresh token alone to make the next refresh fail while
  the paired access token continues to work.

**Discard cached credentials across `POST /test/fixture/reset`.** Reset
clears active tokens and revocations and restarts the shared numeric
counter for `mock-access-{n}` and `mock-refresh-{n}`. The same strings
can reappear bound to different accounts.

## Bearer enforcement

With `enforce = false` (the default), endpoints that select accounts
by bearer still use a recognised access token. Otherwise they fall back
to the primary account. With enforcement on, protected endpoints require
a live access token for a declared account. The protocol still determines
which account a request addresses. For instance, a bearer selects JMAP
session defaults while a method's `accountId` can name another account.

Send one `Authorization` header. The scheme is case-insensitive.
Separate `Bearer` and the token with one or more ASCII spaces. A tab
is allowed in surrounding whitespace only. The token needs one or more
ASCII letters, digits or characters from `-._~+/`, optionally followed
by trailing `=` padding.

| Request | HTTP | `WWW-Authenticate` |
|---|---|---|
| No header or another scheme | 401 | `Bearer` |
| Malformed Bearer value, repeated header or non-ASCII value | 400 | `Bearer error="invalid_request"` |
| Unknown or invalidated token, refresh token or undeclared account | 401 | `Bearer error="invalid_token"` |

Userinfo returns an empty body for the bare challenge and JSON
`{error, error_description}` for the other two. With enforcement on,
these protocol endpoints use the same statuses and challenges.

| Protected endpoints | Denial body |
|---|---|
| JMAP `/.well-known/jmap`, `/jmap/session`, `/jmap/api`, uploads and downloads | JSON `type: "urn:ietf:params:jmap:error:forbidden"`, `status`, `detail` |
| Microsoft Graph including OneDrive | Graph error with `error.code = "InvalidAuthenticationToken"` and a message |
| Gmail including Google Drive, Google Calendar, People | Google error with reason `authError` and HTTP status in `error.code`. People also sets `error.status` |
| CalDAV and CardDAV, plus EWS and Exchange Autodiscover on their own listener and on Graph | Empty |

Bearer refusals do not produce protocol [request log](../request-log.md)
entries or fire announce triggers. The HTTP response log still sees them.

The following exceptions matter when testing enforcement.

- Opening a OneDrive or Google Drive upload session requires a bearer.
  The returned upload session URL works without one.
- `/jmap/ws` uses the bearer for account selection only. The token
  endpoint, `/test/*`, account discovery on the JMAP listener and
  fixture [downloads](../downloads.md) remain public.
- [IMAP](imap.md) and [SMTP](smtp.md) keep their own SASL behaviour.
  A bearer can select an account without enforcement.
