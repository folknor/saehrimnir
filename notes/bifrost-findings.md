# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-406 JMAP exposes events in an unlisted calendar

- CalDAV DELETE unlists a calendar and retains its events for
  MKCALENDAR. With another calendar still listed, JMAP
  `CalendarEvent/get` and `/query` in `src/jmap_calendar/mod.rs`
  read those rows, and `/set` can update or destroy them. Changing
  `calendarIds` can move a retained row out of the restorable set
  and into a listed calendar. The lookup checks the event's account
  and the role predicate permits an absent parent.
- Define event visibility on unlisting and restoration consistently
  across get, query, set and changes. CalDAV records calendar
  transitions only, while the account-wide `CalendarEvent/changes`
  walk in `src/fixture/jmap_changes.rs` sees stored event presence.
  Changing the read filter alone would leave incremental clients
  with a different inventory from a fresh read.

### B-407 Google Calendar item routes expose events in an unlisted calendar

- In `src/gcal/events.rs`, get, patch, delete and move resolve
  stored events or occurrence masters by account, calendar id and
  event id. They skip checking that the source calendar is listed,
  so those routes can reach the events CalDAV retains after DELETE.
  List and create already check the calendar. Move checks only its
  destination and can take a retained row out of the restorable set
  and into a listed calendar.
- Check source-calendar liveness for item routes and cover stored
  events and occurrences across CalDAV DELETE and MKCALENDAR.
  Preserve the restored collection's per-calendar sync history.

### B-408 Graph event subscriptions miss changes in calendar visibility

- CalDAV DELETE and MKCALENDAR emit calendar transitions but
  retain their member events. Graph event subscription fan-out
  uses event presence in `src/fixture.rs` and `src/push.rs`, so
  mailbox-scoped event URLs start or stop returning 404 without an
  event notification. A change script can update a retained event
  and emit a notification whose Graph item URL still returns 404.
- Decide how Graph subscriptions should represent unlisting and
  restoration and whether they should suppress updates while an
  event is hidden. Keep stored event history available for CalDAV
  restoration.

### B-412 Contact photo media types vary with the write path

- In `src/fixture.rs`, fixture `photo.data` stores the type verbatim,
  while `ContactPhoto::from_uri` lowercases a data URI's type and fills
  in an empty type. In `src/carddav/vcard.rs`, inline PHOTO writes
  validate and lowercase the type hint. CardDAV reads use a
  case-sensitive `image/` prefix to choose the binary PHOTO form, so
  an authored `IMAGE/PNG` takes the URI path instead.
- Decide where the shared model should validate and normalize media
  types. Cover fixture and wire writes, CardDAV projection, and the
  compatibility of fixtures with existing photo declarations.
