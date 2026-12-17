# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-378 Graph refuses the reply and forward marker Bifrost writes

- Bifrost's Graph `mark_replied` and `mark_forwarded` conveniences
  route through `set_extended_property` and send `Integer 0x1081`
  (PidTagLastVerbExecuted) with values `102` and `104` in message
  PATCH sub-requests. The mock refuses this property with
  `ErrorInvalidRequest`.
- Verify the provider's marker write and read behavior and decide how
  to cover it.

### B-379 Graph draft recovery search can find a reaction that DELETE cannot clear

- JSON draft create puts named reaction properties into its opaque
  recovery pairs. The recovery `$filter` sees those pairs, while the
  property collection and DELETE inspect the canonical reaction
  fields. DELETE can return 404 and the recovery search still matches.
- Decide whether draft create should refuse these ids or give them one
  representation shared by search, property reads and clears.

### B-382 JMAP custom postal address kinds disappear on contact read

- Bifrost writes a custom postal address kind as a true key in
  `addresses.*.contexts` and reads the kind from that map. The mock
  accepts and stores the context, but `project_label` emits custom
  address kinds as `label`, which Bifrost's address projector does
  not read. For example, `contexts: { "summer": true }` comes back
  as `label: "summer"` and the hydrated contact loses the kind.
- Verify the provider's address context rules and decide which kinds
  the mock can round-trip in a form the client reads.

### B-386 Graph mailbox-scoped routes expose events in a deleted calendar

- CalDAV collection DELETE unlists a calendar and retains its events
  for MKCALENDAR restoration. Graph's mailbox-scoped event lookup
  matches retained events by account and event id without checking
  that the collection is live. Its write-role check allows an absent
  calendar, so PATCH, DELETE and RSVP can change those retained rows.
- Decide when mailbox-scoped Graph routes should hide events in an
  unlisted calendar and cover what reappears after restoration.
