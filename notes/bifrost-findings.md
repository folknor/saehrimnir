# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-37 Gmail Lua hooks cannot select a reason for HTTP 403

- A quoted `"403"` in a Gmail callback always produces `forbidden`.
  A symbolic status such as `insufficientPermissions` selects that
  reason on HTTP 400. This prevents a fixture from staging the other
  fallback reason or a structured 403 such as `domainPolicy` that the
  client should treat as a failure.
- Footprint: `src/gmail/mod.rs`, `src/lua.rs`, `tests/gmail.rs`,
  `reference/ratatoskr-gmail-surface.md`.

### B-89 JMAP calendar search cannot stage cancelled events

- The event projection hardcodes `status: confirmed`. The client's
  calendar search applies `include_cancelled` after hydration, so a
  fixture needs a cancelled event to exercise either choice on the wire.
- A canonical event status requires updating direct Event constructors in
  Graph, CalDAV, Google Calendar and JMAP. Coordinate those constructors
  with the protocol owners.
- Footprint: fixture event status, protocol event constructors,
  `src/jmap_calendar/jscalendar.rs`, calendar query tests, fixture and
  JMAP references.

### B-117 JMAP calendar query silently ignores recurrence expansion

- `CalendarEvent/query` always returns series ids, including when a
  request explicitly sets `expandRecurrences: true`. The draft specifies
  occurrence ids and a single matching occurrence for the expanded mode.
  Return a clear error for an unsupported expansion request or implement
  expanded ids and their corresponding get/set behavior.
- Footprint: `src/jmap_calendar/mod.rs`, JMAP calendar query tests and
  reference. [JMAP Calendars draft-26](https://www.ietf.org/archive/id/draft-ietf-jmap-calendars-26.html#section-5.11)

### B-113 EWS streaming success element order

- `GetStreamingEvents` success emits `ConnectionStatus` before
  `Notifications`. The response type in MS-OXWSNTIF places
  `Notifications` before `ConnectionStatus`.
- Footprint: `src/ews/mod.rs`, `tests/ews.rs`.

## DAV follow-ups

### B-109 CalDAV attendee text search can omit encoded mailboxes

- The `calendar-query` ATTENDEE leg matches the served URI. The client
  percent-decodes `mailto:` mailboxes before its local event match. An
  event with `ATTENDEE:mailto:ops%2Bday@example.test` can be selected
  locally for `ops+day` but be dropped before hydration. Decide how to
  stage a conservative prefilter while preserving literal wire matching.
- Footprint: `src/caldav/query.rs`, `src/caldav/ical.rs`, `tests/caldav.rs`.

### B-110 DAV PROPFIND selects local names without checking XML structure

- The shared `requested_props` scanner ignores namespaces and nesting.
  CalDAV and CardDAV PROPFIND can accept malformed XML and omit missing
  requested props from the multistatus. Evaluate a shared namespace-aware
  selection and rendering path, including empty bodies, allprop and
  missing-property propstats. Changing the scheduling omission behavior
  would require updating its contract and tests.
- Footprint: `src/caldav/xml.rs`, `src/caldav/mod.rs`, `src/carddav/mod.rs`.

### B-111 CardDAV text-query reports ignore property selection and XML escapes

- The client requests `DAV:resourcetype` and `DAV:getetag` in each text
  search leg. The mock instead emits ETags and full card bodies, and
  `parse_query_filter` reads escaped text literally, so a query containing
  `&` can miss matching cards. Check namespace-aware filter parsing,
  unsupported-filter responses and requested-property projection together.
- Footprint: `src/carddav/mod.rs`, `tests/carddav.rs`, `reference/ratatoskr-carddav-surface.md`.

### B-112 DAV discovery and report hrefs can contain raw path segments

- CalDAV principal discovery interpolates the account id directly into
  principal, home and scheduling outbox URLs. CardDAV query REPORT does
  the same with user, book and contact ids. Check href round trips for ids
  containing URI delimiters and XML-sensitive characters, and use the
  shared segment encoder before XML escaping.
- Footprint: `src/caldav/mod.rs`, `src/carddav/mod.rs`, `tests/caldav.rs`, `tests/carddav.rs`.

### B-122 CardDAV directory query uses an any-of filter over four properties

- The client's directory lookup sends one `addressbook-query` with
  `test="anyof"`, prop-filters on FN, EMAIL, N and NICKNAME, a
  `contains` match type and a `C:limit`. The mock applies a single
  `(property, needle)` pair, and `reference/ratatoskr-carddav-surface.md`
  says the query "accepts a single `prop-filter`", which fits only the
  per-property text lane. Decide whether to evaluate the any-of filter
  and the limit or document the refusal. Related to B-111.
- Footprint: `src/carddav/mod.rs`, `tests/carddav.rs`, `reference/ratatoskr-carddav-surface.md`.

## Docs

### B-123 Dangling doc comment before the Gmail send section

- `src/gmail/mail.rs` has a `///` line for `messages/{id}/modify`
  directly above the `messages.send` section banner, so it attaches to
  whatever item follows the banner, while `modify_message` is documented
  elsewhere. Move or delete it.
- Footprint: `src/gmail/mail.rs`.

### B-16 Stale source headers in reference docs

- `reference/ratatoskr-jmap-surface.md` and `reference/fixture-format.md`
  cite `crates/jmap/src/...` in "Source:" lines beside
  `<ratatoskr>/crates/jmap/...` paths; unclear whether ratatoskr's old
  crate or bifrost's is meant. The imap and graph surface docs carry
  "Distilled from `<ratatoskr>/crates/...` 2026-05-06" headers that are
  likely stale. Reword so no drifting path or date is hard-coded.
- Footprint: `reference/ratatoskr-jmap-surface.md`, `reference/fixture-format.md`, `reference/ratatoskr-imap-surface.md`, `reference/ratatoskr-graph-surface.md`.

### B-17 Remaining "the client" density

- Several dozen "the client" mentions remain across `src/` and `tests/`,
  judged explanatory by the agents but not each re-verified. Sweep once
  the per-protocol items above have landed.
- Footprint: all of `src/` and `tests/` (run last, alone).
