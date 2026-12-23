# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

The mock is stricter by default in this version: many malformed or
unsupported writes that used to be accepted, defaulted or partly dropped
are now refused. Much of the lenient behaviour is available as an opt-in
quirk, so a fixture or script that depended on it may need a switch.

### Added

- Server quirks: a fixture can switch on individual out-of-spec
  behaviours by name, with `[quirks.<group>]` in TOML or `quirks({ ... })`
  in Lua. All are off by default. See "Server quirks" in
  `docs/fixture-format.md`.
- `[imap]` and `[smtp]` fixture settings to imitate a specific provider,
  including capability lists, LIST attributes, the EHLO reply, implicit
  TLS for SMTP and scripted replies after authentication.
  `fixtures/altibox.toml` is a worked example.
- IMAP FETCH serves `HEADER.FIELDS` and `HEADER.FIELDS.NOT`, with atom,
  quoted and literal header names.
- IMAP accepts non-synchronizing literals when the fixture advertises
  `LITERAL+` or `LITERAL-`.
- Gmail publishes a notification when a watch is registered or renewed,
  and applies the watch's label filter to later ones.
- User guides for Lua fixtures, JMAP calendars and JMAP contacts. The
  README and the other pages in `docs/` are rewritten for users.

### Changed

#### All listeners

- HTTP, WebSocket push and TLS now use straumr. In-process callers can
  pass an `http::Request<saehrimnir::web::Body>` to `Router::oneshot`
  and collect the response with `response.into_body().bytes().await`.
  The HTTP Date header is fixed at the Unix epoch.
- Requests with a `Content-Encoding` header get 415, and TLS 1.2 clients
  must support extended master secret. TLS clients must offer
  X25519MLKEM768, P-384 or X25519 key exchange; P-256 alone is refused.
- A bearer token must be separated from its scheme by spaces, not a tab.
  With enforcement on, a token bound to an undeclared account gets 401.

#### Harness and fixtures

- A nonempty body on an optional JSON route now requires a JSON content
  type. Omitting the header returns 415 and cannot bypass a step guard.
- Startup refuses output paths that conflict with each other, with the
  fixture or with files the fixture refers to.
- Fixtures no longer load with `truncate_at = 0`, a mailbox `sortOrder`
  outside `0..=2147483647`, or duplicate attachment ids in one account.
  Each has a quirk.
- Lua `bulk_threads` limits both generated messages and total References
  entries to 10,000,000 per call.
- Graph webhook and Gmail Pub/Sub delivery now requires a plain HTTP
  loopback receiver.
- Request log: People, CardDAV and CalDAV writes with a body follow the
  same rule as the other contact and calendar writes, with the body in
  `detail.body`. Body rows use the request path as the client sent it.
  Reading a single person logs one row instead of two.

#### IMAP and SMTP

- IMAP announces changes made by others at command boundaries such as
  NOOP, not only during IDLE.
- CLOSE expunges messages marked `\Deleted` on a writable selection.
- Malformed LOGIN and PLAIN credentials and invalid STATUS requests get
  `BAD`. Any well-formed credential is still accepted.
- SMTP reads bearer fields only from XOAUTH2 and OAUTHBEARER responses.

#### JMAP

- Keywords are returned in lowercase, once each, and keyword patches match
  in any case.
- `/set` methods and `Email/import` refuse malformed arguments, and
  `Mailbox/set` refuses sharing changes it cannot store.

#### Graph and EWS

- Graph refuses client-supplied category ids, category renames,
  categories that start with `$`, events that end before they start, and
  malformed attendees and recurrences.
- Graph draft creation uses `ErrorMimeContentInvalidBase64String` for bad
  MIME, `BadRequest` for invalid JSON and `ErrorInvalidRequest` for
  malformed extended properties.
- An EWS item gets a new id when it moves, and the old id stops working.
  Graph REST ids do not change.
- EWS refuses an item change that contains an unknown update action.

#### Google, CalDAV

- Gmail `label:` searches match a label's display name, not its id.
- Google Calendar refuses events that end before they start, zero-day
  all-day events, and malformed attendees and organizers. Gmail refuses
  invalid label colors.
- CalDAV PUT refuses parameters it cannot store on the event properties
  it models, and unsupported nested components.

### Fixed

- CalDAV PUT keeps properties the mock does not model, such as `ATTACH`,
  `URL` and `X-` properties, instead of dropping them.
- Graph event paging links stay on the mock and keep the page size.
- A Graph yearly recurrence without a month no longer repeats monthly.
- The Gmail message and thread lists apply the `labelIds` parameter.
- System keywords such as `$Seen` match in any case across protocols.
- EWS emits sender, recipient and read fields only on messages.
- People serves contacts whose ids contain a colon.
- IMAP header fetches include the closing blank line.
- SMTP STARTTLS resets the selected account.
- Lua scripted emails resolve files relative to the fixture. The fixture
  identity endpoint reports the absolute path for Lua as well as TOML.
- Scripted top-level mailboxes work for secondary accounts, and automatic
  email ids no longer collide with those of later scripted emails.
- `body_path` emails keep `graph_read_receipt_requested`.
- Invalid latency updates leave all previous settings intact.
- A suffix range on an empty download returns 416.

## [0.1.0] - 2026-12-19

Initial release.

[Unreleased]: https://github.com/folknor/saehrimnir/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/folknor/saehrimnir/releases/tag/v0.1.0
