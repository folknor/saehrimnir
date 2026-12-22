# Account discovery mock protocol contract

All three fixture-backed discovery routes are unauthenticated and share the JMAP listener.

## URL shape

The request path includes a fixture-defined prefix, which can contain multiple segments.

| Stage             | Request path                                              | Handler                          |
|-------------------|-----------------------------------------------------------|----------------------------------|
| WebFinger         | `GET /{prefix}/.well-known/webfinger?resource=...&rel=...`| `discovery::webfinger`           |
| OIDC discovery    | `GET /{prefix}/.well-known/openid-configuration`          | `discovery::openid_configuration`|
| Autoconfig (XML)  | `GET /{prefix}/mail/config-v1.1.xml`                      | `discovery::autoconfig`          |

Paths that do not end in a known suffix are a plain 404, and the
discovery routes do not shadow the JMAP routes (`/jmap/session`,
`/.well-known/jmap`, ...). A known suffix with no matching prefix or
doc is 404 (JSON body, or `<error>` XML for autoconfig).

## Fixture format

A single `[discovery."<prefix>"]` table per path-prefix, with three
optional nested docs. The prefix is the URL segment(s) between the
listener root and the well-known suffix - typically the bare
domain (`corp.test`) for the direct stages, or a sub-path
(`idp/realms/corp`) for the chained OIDC issuer the WebFinger
response points at. Prefixes are stored as opaque strings; the
runtime does a flat compare against the URL-derived prefix and
neither the loader nor the route handler cares whether a given
prefix "looks like" a domain.

```toml
# WebFinger at the bare domain, advertising the chained OIDC issuer.
[discovery."corp.test".webfinger]
links = [
  { rel = "http://openid.net/specs/connect/1.0/issuer", href = "/idp/realms/corp" },
]

# OIDC discovery at the chained issuer path.
[discovery."idp/realms/corp".oidc]
issuer = "/idp/realms/corp"
authorization_endpoint = "/oauth/authorize"
token_endpoint = "/oauth/token"
userinfo_endpoint = "/oauth/userinfo"   # optional
scopes_supported = ["openid", "email", "profile", "offline_access"]
code_challenge_methods_supported = ["S256"]
token_endpoint_auth_methods_supported = ["none"]

# Mozilla autoconfig XML.
[discovery."corp.test".autoconfig]
raw_body = "<?xml ...?>\n<clientConfig version=\"1.1\">...</clientConfig>"
raw_content_type = "application/xml"  # optional
```

`issuer`, `authorization_endpoint`, `token_endpoint`,
`userinfo_endpoint` (if present) and every WebFinger `links[].href`
accept either an absolute URL
(`http://...` / `https://...`) or a path-relative string starting
with `/`. Path-relative values are prefixed with the live listener
base URL at emit time so fixtures stay free of bound-port coupling.
Absolute URLs are served verbatim, including their scheme.

${BASE}` substring substitution applies inside the autoconfig
`raw_body` only. IMAP / SMTP host:port in the XML are hand-authored;
the mock does not emit them.

### Negative-test escape hatches

| Field                        | Purpose                                                                                  |
|------------------------------|------------------------------------------------------------------------------------------|
| `webfinger.raw_body`         | Serves the literal string instead of computing a JRD. Drives the malformed-JSON path.    |
| `webfinger.raw_content_type` | Overrides the default `application/jrd+json`. |
| `oidc.raw_body`              | Same for the OIDC discovery doc. Drives the malformed-JSON path.                         |
| `oidc.raw_content_type`      | Overrides `application/json`.                                                            |
| `autoconfig.raw_content_type`| Overrides the default `application/xml`.                                                 |

The loader does NOT enforce OIDC's issuer-self-claim
(`issuer == request_url - "/.well-known/openid-configuration"`) -
so a fixture can stage `prefix = "wrong-issuer.test"` with
`oidc.issuer = "/something-else"` and the route serves the
mismatch verbatim.

## Lua surface

```lua
discovery({
  prefix = "corp.test",
  webfinger = {
    links = {
      { rel = "http://openid.net/specs/connect/1.0/issuer", href = "/idp/realms/corp" },
    },
  },
  oidc = { ... },        -- optional
  autoconfig = { ... },  -- optional
})
```

Calling `discovery` twice with the same prefix is rejected. At
least one of `webfinger` / `oidc` / `autoconfig` must be present.

No reactive `on(...)` callback surface for discovery: the cascade
runs once at account setup and is not re-entered mid-test, so
static per-fixture variants cover every negative case worth
authoring.

## Request log

Every discovery response appends one `RequestEntry` with
`protocol = "discovery"` and `command = "webfinger" |
"openid-configuration" | "autoconfig"`. `detail` carries
`prefix` always, and `resource` / `rel` when present on the
WebFinger query string. `connection_id` rules are in
`docs/request-log.md`.

## What sæhrimnir intentionally does NOT do

- No DNS / MX simulation.
- No port-probe simulation: the bound listener ports answer a probe
  themselves.
- No IMAP / SMTP host:port emission in the autoconfig XML.
