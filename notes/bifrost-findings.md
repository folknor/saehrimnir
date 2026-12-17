# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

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

### B-215 JMAP query support still differs from the standard beyond common field types

- RFC 9610 section 3.3.2 requires `ContactCard/query` sort by `created`
  and `updated`. The contact fixture has no timestamps. The mock
  rejects both comparators as `unsupportedSort`.
- `EmailSubmission/query` refuses anchors and reports an explicit sort
  as `invalidArguments`. Shared query windows accept integers outside
  RFC 8620's range and record queries refuse negative positions. Assess
  the supported window semantics and the consumers before changing them.

### B-216 JMAP master event writes lose alerts and additional locations

- Master create and update keep only the first location. Master writes
  also ignore alerts, even though reads emit them. Occurrence writes
  already validate the one-location limit and codec for alerts.
- Apply the supported mapping to master events and reject inputs the
  shared event model cannot hold.

### B-217 JMAP participant projection loses role detail and rewrites keys

- Whole participant writes retain an organizer and attendee roster.
  Other role kinds, organizer status and participant metadata are
  projected to fixture defaults. The set result omits the canonical
  participant map even when the supplied keys are re-derived.
- Decide which JSCalendar participant fields the shared event model
  can retain and when set results must echo the projected map.

### B-221 An empty email id cannot round-trip through Exchange id translation

- Authored email ids can still be empty. Graph projects the empty
  email id as the item id and translates it to `ews.`, which the
  Exchange decoder rejects. Decide what ids mail messages should
  admit across transports and enforce it at the shared entry points.
- Footprint: `src/fixture.rs`, `src/graph/exchange_ids.rs`,
  Graph message and EWS mixed-move routes.

### B-222 Graph message move can assign an unknown or foreign destination

- The shared Graph move core writes the supplied `destinationId`
  directly into `mailbox_ids` and assigns a UID without resolving
  the folder in the scoped account. The message can acquire a
  membership in a nonexistent or foreign mailbox and the transition's
  EWS move event can carry the corresponding invalid folder handle.
- Footprint: `src/graph/mail.rs`, Graph move contract, EWS item events.

### B-223 Graph subscription fan-out ignores the requested resource and change type

- The hub uses account and namespace to select subscriptions, but
  it does not filter by `changeType` or the subscribed message
  collection. A contact-only transition sends a message-shaped
  generic `updated` notification to a mail subscription. Decide
  which subscription shapes the mock should model and where to
  match them against committed changes.
- Footprint: `src/push.rs`, `src/graph/settings.rs`, Graph subscription contract.

## DAV follow-ups

### B-150 Coordinate the shared calendar address codec and URI model

- CalDAV and JMAP both store the escaped text following a mailto
  scheme in the same fields that fixture, Graph and Google writers
  use for mailbox text. Changing one encoder double-encodes the
  other writer's escapes. Move both to a shared decoded mailbox
  codec, including principal and account discovery and JMAP
  scheduling equality. Define a calendar-only model for other URI
  schemes and how mailbox-only providers project and update them.
- Footprint: CalDAV and JMAP calendar codecs and discovery, the
  shared event model, Graph and Google calendar projections and writes.

### B-210 CalDAV scheduling outbox shadows an authored calendar

- A fixture calendar named `outbox` is accepted even with scheduling
  enabled. The scheduling route wins for its collection URL, so an
  advertised calendar cannot be opened there. Define how the reserved
  routing name is validated or allocated.
- Footprint: CalDAV path routing and fixture calendar validation.

### B-211 DAV member PUT can create an empty id

- A DAV resource whose path ends in just `.ics` or `.vcf` can turn into
  an empty record id. The suffix keeps the DAV URL distinct, but other
  projections use the entire id as a key or segment. Check the
  invariant at load and on all writes that can supply a member id.
- Footprint: CalDAV and CardDAV PUT, event and contact fixture validation.

### B-212 CalDAV bootstrap falls back to primary under bearer auth

- The CalDAV root and well-known discovery use only Basic credentials
  to pick the current principal. A recognized bearer bound to a
  secondary account passes the bearer middleware but discovers the
  primary. Reconcile principal discovery with token account binding.
- Footprint: CalDAV root discovery and its OAuth integration tests.

### B-213 DAV href parsing accepts ambiguous inbound paths

- The DAV multiget href helper strips any authority even though the
  CalDAV contract describes same-origin absolute URLs. Path parsing
  also consumes repeated trailing slashes, and malformed percent
  escapes can alias a valid encoded segment. Define the accepted URL
  forms and check path and authority handling at the relevant entries.
- Footprint: both DAV path parsers, multiget hrefs and MOVE Destination.

### B-214 DAV Unicode casemap uses lowercase in place of the registered algorithm

- CalDAV and CardDAV text-match use Unicode lowercase comparison under
  the name `i;unicode-casemap`. RFC 5051 uses titlecase and compatibility
  decomposition. Composed and decomposed forms can compare differently
  in the mock even where their registered collation keys agree.
- Implement one registered Unicode casemap and reuse it in DAV. JMAP
  can advertise it once the implementation is available.

## Docs

### B-17 Remaining "the client" density

- Several dozen "the client" mentions remain across `src/` and `tests/`,
  judged explanatory by the agents but not each re-verified. Sweep once
  the per-protocol items above have landed.
- Footprint: all of `src/` and `tests/` (run last, alone).
