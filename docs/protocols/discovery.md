# Account discovery

Point the client's discovery requests at the JMAP HTTP base from the
[readiness file](../orchestration.md). Put the domain or issuer path
in the URL **path**. All three endpoints are public even with OAuth
enforcement enabled. For Exchange Autodiscover, see [EWS](ews.md).

| GET path | Fixture document | Default Content-Type |
|---|---|---|
| `/{prefix}/.well-known/webfinger` | `webfinger` | `application/jrd+json` |
| `/{prefix}/.well-known/openid-configuration` | `oidc` | `application/json` |
| `/{prefix}/mail/config-v1.1.xml` | `autoconfig` | `application/xml` |

## Follow an issuer from WebFinger

With `fixtures/discovery-small.toml` or `fixtures/discovery-small.lua`,
try the following sequence.

1. Send `GET /corp.test/.well-known/webfinger?resource=acct%3Auser%40corp.test`.
   The JSON response has `subject` equal to `acct:user@corp.test` and a
   `links` array. The issuer link's `href` is the live JMAP base followed
   by `/idp/realms/corp`.
2. Append `/.well-known/openid-configuration` to that href and fetch it.
   For direct discovery without WebFinger, the fixture also serves
   `/corp.test/.well-known/openid-configuration`.
3. Use the returned `token_endpoint` to [exchange a synthetic code](oauth.md).
   Advertising an authorization endpoint or PKCE method creates no
   interactive login flow. The mock has no `/oauth/authorize` handler.

WebFinger echoes the decoded `resource` without checking for a matching
account. Omit it to get `acct:unknown@{prefix}`. Omit `rel` to get all
links in fixture order, or supply a single `rel` to keep exact matches
only. No match gives HTTP 200 with `links: []`. Repeating either
`rel` or `resource` gives HTTP 400 before discovery logging.

## Fixture format

Add any combination of the three documents under a prefix. Prefixes are
case-sensitive, may contain multiple segments and must be nonempty
without leading or trailing slashes. Quote dotted keys in TOML.

```toml
[discovery."corp.test".webfinger]
links = [
  { rel = "http://openid.net/specs/connect/1.0/issuer", href = "/idp/realms/corp" },
]

[discovery."idp/realms/corp".oidc]
issuer = "/idp/realms/corp"
authorization_endpoint = "/oauth/authorize"
token_endpoint = "/oauth/token"
userinfo_endpoint = "/oauth/userinfo"
scopes_supported = ["openid", "email", "profile", "offline_access"]
code_challenge_methods_supported = ["S256"]
token_endpoint_auth_methods_supported = ["none"]

[discovery."corp.test".autoconfig]
raw_body = """
<clientConfig version="1.1">
  <oAuth2><issuer>${BASE}/idp/realms/corp</issuer></oAuth2>
</clientConfig>
"""
```

- Each WebFinger link needs `rel` and `href`. The default list is empty.
- OIDC requires `issuer`, `authorization_endpoint` and `token_endpoint`,
  even with a raw body. An omitted `userinfo_endpoint` stays absent.
  The three optional lists above default to empty arrays in the response.
  Set the userinfo claim `iss` separately with `[oauth] issuer`.
- In generated documents, `http://` and `https://` URLs pass through
  unchanged. Other endpoint, issuer and href values resolve from the
  listener root, with or without a leading slash.
- Autoconfig requires `raw_body`. Every `${BASE}` in that XML expands
  to the JMAP base. Supply IMAP and SMTP hostnames and ports yourself.
  See the full example in `fixtures/discovery-small.toml`. The mock does
  no DNS or MX simulation. Port probes reach the actual listeners.

In Lua use the same fields in one `discovery` call per prefix, with at
least one document. Use different prefixes to stage different responses.
There is no discovery callback.

```lua
discovery({
  prefix = "malformed.test",
  webfinger = { raw_body = "{", raw_content_type = "text/plain" },
})
```

## Failure cases and request log

Use `raw_content_type` on any document to override its media type.
WebFinger and OIDC also accept `raw_body` to return literal text with
HTTP 200, bypassing generation, URL expansion and WebFinger filtering.
For a well-formed document with the wrong issuer, set `oidc.issuer` to
a different path. The server does not check it against the request URL.

Look for `protocol = "discovery"` in [the request log](../request-log.md).
Commands are `webfinger`, `openid-configuration` and `autoconfig`.
`detail` includes `prefix` and any supplied `resource` and `rel`.
A recognised path with a missing prefix entry or document still logs
the attempt and returns 404 with JSON (`error: "not_found"`, `detail`)
or an XML `<error>` for autoconfig. A bare suffix without a prefix or
an otherwise unhandled GET path returns plain 404 without a discovery
row. Dedicated routes such as `/.well-known/jmap` still work.
