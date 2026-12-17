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

### B-215 ContactCard/query cannot sort by created or updated

- RFC 9610 section 3.3.2 requires both date comparators. The shared
  contact has no date-time slots, so the mock reports `unsupportedSort`.
- Define optional authored and wire timestamps and a mutation policy
  for writers that have no timestamp. A transition token supplies order
  rather than an instant, and a stale date misrepresents a later edit.

### B-217 JMAP participants lose roles and organizer responses

- The shared event roster stores addresses, an organizer and attendee
  participation status. It has no optional, informational or chair role,
  resource kind, organizer response or other scheduling metadata.
- Design the common participant model across recurring overrides and
  Graph, Google, CalDAV and JMAP writes. A CalDAV organizer need not have
  an attendee row, while a JMAP organizer can also be a responding attendee.

### B-237 Graph folder delta drops a message moved out of the folder

- A source-folder subscription now reports the departure, but the
  tokened Graph delta uses an account-wide walk and live membership
  filtering. The source misses its tombstone, and a destroyed
  account-wide ID can be reported in an unrelated folder.
- Use the committed GraphMessage memberships for the folder delta walk.

### B-238 Graph folder move does not validate the new parent

- `move_folder_core` assigns any non-root destination verbatim. Missing,
  foreign, or alias destinations can leave a dangling parent, and a
  self or descendant destination can create a cycle.
- Resolve and validate the parent in the scoped write before committing.

### B-239 Graph child folder creation can race with parent deletion

- `create_folder_impl` releases the read guard after resolving the
  parent, then takes the write guard to create the child. A concurrent
  deletion can leave a child referring to a removed parent.
- Resolve the parent in the same write scope that creates the child.

### B-240 Explicit empty thread IDs are accepted

- The fixture and raw delivery paths distinguish omission from an
  explicit empty thread ID, preserving the latter. Gmail and JMAP
  project that value as the thread identifier, which a Gmail item route
  cannot address as a path segment.
- Decide and enforce the shared thread-ID rule at both entry points.

### B-241 CalendarEvent/set silently accepts unmodelled event properties

- The create and patch handlers accept fields such as `freeBusyStatus`
  and `privacy` without storing them. Bifrost emits `freeBusyStatus` on
  normal writes, so a blanket refusal would break a current consumer path.
- Define which values the shared model should retain and which writes
  should fail. Cancelled status has its own shared model work.

### B-242 Projected calendar alerts lose CalDAV-only alarm information

- JMAP's read of an AUDIO alarm leaves out `action`, which a client
  interprets as display. Replacing a projected alert also drops verbatim
  VALARM fields such as DESCRIPTION and REPEAT, even on an unchanged echo.
- Design which unrepresentable alarms to expose and how a JMAP write
  preserves existing CalDAV data. Authored reminder triggers are copied
  verbatim and can also project an invalid JSCalendar trigger.

### B-243 EmailSubmission/query supports only part of the standard filter

- Bifrost wraps the two conditions it uses in an AND. RFC 8621 also
  permits multiple keys in one condition, an empty condition, and
  identity, thread and send-time filters. RFC 8620 allows NOT.
- Evaluate the conditions against the stored row and preserve validation
  through compound filters.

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

### B-214 Offer RFC 5051 Unicode casemap for JMAP text sorts

- CalDAV and CardDAV use the registered casemap. If JMAP exposes it,
  add the registered key to the JMAP text comparator and advertise
  the collation in the session capability.
- Footprint: JMAP query comparators, session advertisement, API tests
  and the JMAP surface contract.

### B-245 CalDAV scheduling capability in the OPTIONS DAV header

- RFC 6638 section 2 advertises `calendar-auto-schedule` on resources
  with scheduling operations or properties. The mock exposes a subset
  of scheduling through principal properties and the outbox POST.
  Its OPTIONS DAV header only advertises `1, calendar-access`.
  Decide what capability can be advertised for this subset and which
  resources should carry it.
- Footprint: CalDAV OPTIONS, scheduling discovery tests and the CalDAV
  surface contract.

## Docs

### B-17 Remaining "the client" density

- Several dozen "the client" mentions remain across `src/` and `tests/`,
  judged explanatory by the agents but not each re-verified. Sweep once
  the per-protocol items above have landed.
- Footprint: all of `src/` and `tests/` (run last, alone).
