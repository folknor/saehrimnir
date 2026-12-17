# Ratatoskr's Microsoft Graph client surface

This document describes the Microsoft Graph behavior Sæhrimnir supports for
ratatoskr.

One section per resource family the mock serves, each naming its
`src/graph/` file; the module layout is at the end.

## Profile / account-open (`src/graph/profile.rs`)

When ratatoskr opens a Graph account, it issues `GET /me?$select=displayName,mail,userPrincipalName` as its
FIRST request, then derives the account's own address from
`profile.mail.or(profile.user_principal_name)`. This must succeed or
the account never opens (the bare `/v1.0/me` path used to fall to the
catchall 404).

| Endpoint | Behaviour |
|---|---|
| `GET /v1.0/me` | Bearer-resolved account (`oauth::account_from_bearer`, fallback-to-primary), projected as a Graph user: `id`, `displayName`, `mail`, `userPrincipalName` (all derived from `account.name` since the fixture `Account` carries only id + email). `$select` is ignored (we always emit the full set). |
| `GET /v1.0/users/{id}` | The named declared account (id or name, see "Multi-account routing"); `me` aliases the primary; unknown user 404s `ResourceNotFound`. Same projection. |
| `GET /v1.0/users` + `GET /v1.0/me/users` | GAL directory collection. The client uses the tenant-root `/v1.0/users` even for shared mailboxes. Both routes project the declared accounts as bare user entities in fixture order. |

Directory collection queries (`src/graph/directory.rs`):

- With neither `$search` nor `$filter`, enumerate the directory.
- `$search` requires one `ConsistencyLevel: eventual` header, including on
  continuations. The supported expression is one or more `"field:term"`
  clauses joined by `OR`, with backslash escaping for quotes and backslashes.
  The directory search value decodes `%26` again after query decoding, so the
  client's `%2526` workaround searches for a literal ampersand.
- Searches are case-insensitive. `mail` and `userPrincipalName` match a prefix
  of the full address. `displayName` also matches when each alphanumeric word
  in the term prefixes a word of the account name, in any order. This is a
  deterministic approximation of the provider's display-name tokenization.
  The client also asks for `givenName` and `surname`, which have no fixture
  value and match no account.
- `$filter` accepts `startswith(displayName,'X')` and `startswith(mail,'X')`
  joined by `or`, with a doubled apostrophe representing one apostrophe.
  Both fields match a case-insensitive prefix of the full address. When both
  query options are present, the row must satisfy both expressions.
- Duplicate search or filter parameters and expressions outside the supported
  syntax return 400 `BadRequest`. A search without the required header returns
  400 `Request_UnsupportedQuery`, the response that triggers the client's
  initial-request fallback to `$filter`.
- `$top` defaults to 100 and is capped at 999. `$skip` and `$skiptoken` page
  the filtered collection. The next link preserves the route and query.
  `$select` is ignored, as for the single-user profile projection.

A Lua fixture can stage a directory refusal or unsupported advanced search
with `on("graph", "list_users", fn)` on either alias. The callback receives
`req.search` (with the ampersand decoded), `req.filter` (URL-decoded), and
`req.consistency_level` (the header as sent) when present. This hook runs
before query validation. Returning `{ status = "Authorization_RequestDenied",
message = "..." }` sends HTTP 403 with that Graph error code. Other tagged
responses use HTTP 400. For example, return `Request_UnsupportedQuery` when
`req.search` is present and return nil on the client's filter retry.

A callback execution failure at this or any other Graph hook returns
HTTP 500 `ErrorInternalServerError` before the operation runs. See
[Lua callback execution failures](fixture-format.md#lua-callback-execution-failures).

## Calendar (`src/graph/calendar.rs`)

GET endpoints project calendars and events from the live fixture.
Event writes update that fixture and record request details so tests
can assert on what the client sent.

| Endpoint | Notes |
|----------|-------|
| `GET /v1.0/me/calendars` | OData-shaped envelope. Order = fixture declaration order. `canEdit` projects the fixture calendar role (`[[calendar]] access_role`): true for owner and writer, which the client reads as its event-write capability. Every event write in a calendar whose `canEdit` is false - create, PATCH, DELETE (an occurrence's too) and the RSVP actions - is 403 `ErrorAccessDenied`, judged after the target resolves and before any occurrence-specific handling, through `CalendarRole::can_write_events`, the rule every calendar listener enforces. Reads are not gated by role. |
| `GET /v1.0/me/calendars/{id}` | Every id is literal, including `default`. A missing calendar returns 404 `ResourceNotFound`. Calendar-scoped event routes follow the same rule under both `me` and `users/{userId}`. Event list and calendarView continuation links, including delta links, address the literal calendar id. A link returns 404 while its calendar is unlisted. If CalDAV restores that collection with MKCALENDAR, a retained delta link can resume from its saved snapshot. |
| `GET /v1.0/me/calendar` | Selects the account's marked default or its first calendar in declaration order. An empty account returns 404. `isDefaultCalendar` reports the stored flag. Also served under `/v1.0/users/{userId}/calendar`. The Lua `get_calendar` hook receives `req.calendar` for the plural route and an absent field for the singular route. |
| `GET /v1.0/me/calendars/{id}/events` | `$top` / `$skiptoken` paginate; default top is 50, max 256. `@odata.nextLink` is emitted while a window remains. |
| `GET /v1.0/me/calendars/{id}/calendarView?startDateTime=&endDateTime=` | The non-delta time-range read the client drives. Serves every single event (`type: singleInstance`) and every live OCCURRENCE of every series ending after `startDateTime` and starting before `endDateTime`, start-ordered; series masters are not listed. Occurrences come from the shared expander in `src/recurrence.rs` (wall clock kept in the series zone across DST, exact span per occurrence, deleted occurrences absent) and carry `type: occurrence` (`exception` once edited), id `{masterId}_{YYYYMMDDTHHMMSSZ}` (`_{YYYYMMDD}` all-day, the generated SLOT's start), `seriesMasterId`, `originalStart` (the slot's UTC start - the recurrence id the client reads, unchanged by a time move) and no `recurrence`. An edited occurrence is listed at its effective time, never at its slot, and found wherever it was moved (see "Edited occurrences" below). Both bounds are required, as on real Graph: a missing bound, one that is not a strict RFC 3339 date-time, or an end not after the start is 400 `ErrorInvalidParameter`. A window is never capped. An offsetless bound is UTC; the fraction is kept. An all-day event's dates are placed at the midnights of the zone a Graph write named for it (`UTC` kept explicit), else its calendar's fixture `time_zone`, else UTC; the row still emits the date labels at UTC midnight, the dates the client reads. An occurrence ends after the exact stored span, or by the duration written for the event (nominal days counted from that occurrence's wall clock). `$top` / `$skiptoken` paginate; the `@odata.nextLink` keeps every other request parameter. |
| `GET /v1.0/me/calendars/{id}/calendarView/delta` | The client's event inventory and change lane (a `now-90d` to `now+365d` window, `Prefer: odata.maxpagesize=50, outlook.timezone="UTC"`). Rows are exactly what `calendarView` serves for the window: one-offs and occurrences, never a series master. Served from server-side sync state (`src/delta_rounds.rs`): the initial request needs both bounds (400 otherwise) and pages out one FROZEN round, so a write during the walk lands in the next round rather than shifting rows across pages; `@odata.nextLink` is `$skiptoken=r.{round}.{position}.{tag}` (an unkeyed digest binding the position to the round, so a mangled or edited link is 410 rather than skipping rows; it is no proof against a caller recomputing it, which a deterministic mock cannot keep a secret for) and replays the page size fixed when the round was built (`Prefer: odata.maxpagesize`, else `$top`). A request carrying both `$skiptoken` and `$deltatoken` is 400. The final page's `@odata.deltaLink` is `$deltatoken=s.{snapshot}`, a content id of the window and every row's digest. A follow-up round serves each row that is new or changed since that snapshot, then a tombstone (`{ id, "@removed": { reason: "deleted" } }`) for every id that left the window - deleted, excluded, moved to another calendar, moved out of the window, or replaced by a different instance id after a rule or start change - and an unchanged state hands back the same delta link. A token is bound to its calendar and window; a request naming other bounds is 400. An unknown or evicted token or round is 410 `syncStateNotFound` (the client restarts the scope); `$deltatoken=latest` is not served here. A round larger than the server retains is 507. Tokens survive `POST /test/fixture/reset` and are then diffed against the rewound fixture. An edited occurrence keeps its instance id, so an edit inside the window is one changed row (`type: exception`), a move out of the window its tombstone and a move in its row. Not modelled: Graph's extra tombstones for activity outside the window, replays of intermediate changes (a round reports the net difference). The contract is checkpoint-based reconciliation: a client holding the previous round's window that applies the whole new round reaches the same final rows; the change events it would emit for the missing rows, and a tombstone for an id it holds from another source, are not exercised. |
| `GET /v1.0/me/events/{id}` | Single event (`type` `singleInstance` or `seriesMaster`). 404 if not declared. An occurrence id serves that occurrence; a deleted or never-generated one is 404. Occurrence ids are a reserved namespace: they route only through the series, and a fixture event stored under one is a 500 here and on `calendarView`. `DELETE` of an occurrence adds an exclusion to the master (`event_updated`), replacing any edit of it. `PATCH` and the RSVP actions on one edit that occurrence alone (see "Edited occurrences" below). Every calendar-scoped form (`/calendars/{cal}/events/{id}[/{action}]`, `me` and `users/{user}`) addresses the event only inside that calendar. |
| `POST /v1.0/me/calendars/{id}/events` | 201 with the freshly created event projected via `serialize_event`. Server id is `mock-event-N` from `Fixture::mint_event_id`, never reissued within a run. Mutates the fixture under a write guard, bumps `Fixture::state`, records `event_created` in the change log. Logs `(graph, "POST /v1.0/me/calendars/{id}/events", { body })` to the request log. |
| `POST /v1.0/me/calendar/events` | Applies the same create rules to the default selection in the named account, also served under `/v1.0/users/{userId}/calendar/events`. Selects under the write guard. A selected calendar without write access returns 403. The request log records the singular route and parsed body. |
| `PATCH /v1.0/me/events/{id}` | 200 with the post-patch event. Honours `subject`, `start`, `end`, `body.content`, `location.displayName`, `isAllDay`, `attendees`, `showAs` and `sensitivity`. Records `event_updated`. |
| `DELETE /v1.0/me/events/{id}` | 204 with no body. Removes the event and records `event_destroyed`. Logs `(graph, "DELETE /v1.0/me/events/{id}", { id })`. |
| `POST /v1.0/me/events/{id}/{accept\|decline\|tentativelyAccept}` | RSVP. The client uses the calendar-scoped route for calendar-scoped event ids and the mailbox-scoped route for mailbox-scoped search hits. It sends `{"comment":null,"sendResponse":false}`. The mock returns 202 and changes the account's own attendee status, recording `event_updated` when the response changes (see "Edited occurrences" for per-slot answers). A caller absent from the attendee list gets 202 without a change. An ambiguous account match returns 400. Unknown action -> 400, unknown event -> 404. |

Mailbox-scoped event GET, PATCH, DELETE and RSVP under both `me` and
`users/{userId}` return 404 `ResourceNotFound` while the event's calendar
is unlisted. The same applies to an occurrence when its series calendar
is unlisted. CalDAV MKCALENDAR makes the retained events and their
occurrences addressable again and preserves their ids and versions.

Event writes (POST and PATCH) read `start` / `end` as Graph
`dateTimeTimeZone`: `dateTime` is a strict RFC 3339 date-time,
usually offsetless and often with a seven-digit fraction
(`2026-03-02T10:00:00.0000000`). An explicit offset on `dateTime`
wins; otherwise the reading is placed in `timeZone` - absent means
UTC; a Windows id (`W. Europe Standard Time`, mapped through CLDR's
territory-001 row) or an IANA id resolves against the bundled tzdb.
A `timeZone` that is present but not a string, or that names no
known zone, is 400 `BadRequest` even when the offset wins - never
read as UTC. The fraction is kept on the stored instant.

The start's zone is stored as the event's anchor (the fixture
`Event.time_zone`; a Windows id is stored as the IANA zone it maps to,
so `W. Europe Standard Time` is stored as `Europe/Berlin`, and UTC is
stored as no zone for timed events). An event keeps ONE zone: a
`recurrence.range.recurrenceTimeZone` wins, else the start's on create
and on a patch of a one-off, while a patch of an existing series keeps
the series zone. The client can send UTC or a named time zone in a
PATCH. An end
naming another zone resolves to its own instant. A start written as an
offsetless wall clock that falls in a DST gap of the kept zone is
stored at the resolved instant with the written clock kept as the
series anchor (`Event.written_start`), so later occurrences repeat the
written clock. Graph ends are instants: an `end` replaces a duration
another protocol wrote, and a start moved alone carries it along.
`isAllDay` is applied before the times, and an all-day value is a date
label read from the written `dateTime` digits, never from the instant
(Oslo midnight is the previous day in UTC). Both all-day halves must be
midnight in one zone (400 otherwise), and that zone is kept as the
frame range reads place the dates in (`UTC` explicit); a flip to
all-day keeps the timed event's zone as the frame.

Floating events (only CalDAV writes one; see the CalDAV surface,
"Floating times"): Graph has no floating time, so every read serves
one as it reads in its calendar's zone (fixture `time_zone`, else
UTC), `originalStartTimeZone` that zone, and `calendarView` frames its
occurrences there. A floating series keeps civil slot identity, so its
instance ids are `{masterId}_{YYYYMMDDTHHMMSS}` (no `Z`: the civil
slot, the same whatever the calendar zone); the shape is reserved like
the others. A subject or other metadata patch, and an occurrence
DELETE (a civil exclusion), keep the event floating. A write touching
timing (`start`, `end`, `isAllDay`, `recurrence`, or an occurrence's
`start` / `end`), and any write to an event mixing a floating and a
zoned endpoint, first commits the event as it reads in the calendar
zone (`src/recurrence/floating.rs`): exclusions and edits re-keyed by
their civil slot, a floating `UNTIL` made the UTC bound of its last
admitted instant. Its instance ids become the zoned shape, so an
occurrence write answers with the new id. The write is 400
`ErrorInvalidRequest` rather than silently losing anything: when two
edited / excluded slots land on one zoned slot (a DST gap), when an
edit's slot no longer exists zoned, or when the addressed occurrence
lands on another slot's edit.

Event projection populates `subject`, `bodyPreview`, `body`
(`contentType: "text"`), `start`/`end` (`{ dateTime, timeZone }`,
ordinarily `UTC`), `originalStartTimeZone` / `originalEndTimeZone`
(the stored zone for timed events, `UTC` for none), `isAllDay`, `location.displayName`, `organizer.
emailAddress`, and attendees with `emailAddress`, `type` (required,
optional or resource) and RSVP status. A matching account attendee's
response also appears as the event's `responseStatus`. `isCancelled`
is read-only on all rows, including occurrences and delta results.
Availability and privacy are writable as `showAs` and `sensitivity`
on a series; an occurrence can assign `showAs`. Graph omits
URI-only participants and carries them through a mailbox roster
replacement. A retained row keeps its current RSVP and any richer
metadata that projects as the unchanged attendee type.

A single-event GET with `Prefer: outlook.timezone="<originalStartTimeZone>"`
renders an all-day event's stored dates as offsetless civil midnights, with
the requested zone in both bounds. Its original zone is the event's frame,
inheriting the calendar's zone if the event has none. The mock emits a
multiword CLDR territory-001 Windows name when it resolves back to the
same stored frame. Other frames retain their IANA name, with `UTC` for UTC.
The client's one-bound writeback requires a writable zone name.

Single-event GETs, ordinary event lists and create/PATCH responses carry
`changeKey` and its weak `@odata.etag` form. The key is unchanged by a
timezone reread. Occurrence keys are bound to the addressed slot and
advance with the series revision. PATCH and DELETE accept an absent
`If-Match`, `*` for an existing writable target, or the exact weak tag.
A mismatch returns 412 `ErrorPreconditionFailed` without mutating the
fixture. Calendar view and calendar-view delta rows remain content-only,
so an isolated occurrence edit reports one changed row. The client gets
a version for a guarded write from the event itself.

A recurring event's `recurrence.range` carries
`recurrenceTimeZone` (the same stored zone) and a `startDate` that is
the series' LOCAL start date in it, and the implicit pattern defaults
(weekday, day of month, month) are local too: the client anchors a
recurrence patch on `startDate` + `recurrenceTimeZone`, and a Monday
00:30 Oslo series is a Monday series though it starts on Sunday UTC.
`calendarView` expands occurrences in the anchor zone, keeping the
written wall clock across DST. `start` / `end` `dateTime` carry a
stored fractional second; a recurring series must start on a whole
second (400 otherwise).

Recurrence patterns: `daily`, `weekly`, `absoluteMonthly`,
`relativeMonthly`, `absoluteYearly` and `relativeYearly` (the nth
weekday of a named month) are read and written. A relative pattern
must name exactly ONE weekday (Graph picks one qualifying day of a
set, which the stored RRULE cannot hold) and a known `index`;
`relativeYearly` needs a `month`; every `daysOfWeek` entry must be a
day name. A pattern or range type outside that set is 400, never
stored as a different series or dropped. A weekly pattern's
`firstDayOfWeek` is stored as written (Sunday when absent, Graph's
default) and read back; it decides which weeks an `interval` skips. A
write whose start is not an occurrence of its own pattern is 400
(Graph would move the first occurrence; the mock refuses rather than
inject the start). On read, a stored rule is projected only when a
pattern describes the same series: a DAILY rule limited by weekdays
at interval 1 reads as the weekly pattern, and one plain weekday with
a single BYSETPOS (1..4 or -1) as that ordinal; anything Graph has no
field for (BYYEARDAY, BYWEEKNO, times of day, several month days or
months, a negative month day, a yearly month day with no month, a
weekday rule with several days or an ordinal Graph cannot name, a
yearly ordinal with no single month) projects no `recurrence` rather
than a different series (`calendarView` still lists its occurrences).

### Edited occurrences

The client inventories through `calendarView/delta`, so the event ids it
holds are occurrence ids, and its update, RSVP and time move PATCH or
POST whatever id it holds. An occurrence write therefore edits that
occurrence alone: the master keeps a sparse per-slot override
(`Event::overrides`, rules in `src/recurrence/overrides.rs`) shared with
Google, CalDAV and JMAP.

- `PATCH` on an occurrence id records exactly the properties the body
  names (`subject`, `body`, `location`, `attendees`, `start`, `end`, `showAs`);
  every other property keeps following the master, including later
  master edits. A `start` without an `end` keeps the occurrence's end
  instant, as a stored event's PATCH does. `isAllDay` other than the
  series' and a non-null `recurrence` are 400. A time move must stay
  strictly between the days (series zone) of the adjacent live
  occurrences, else 400 `ErrorOccurrenceCrossingBoundary`. The role
  check runs first.
- The RSVP actions on an occurrence id record the caller's answer on
  that slot only, even when it equals the inherited one, so a later
  answer to the series does not reach it. A caller not on the
  occurrence's attendee list answers nothing (202).
- The occurrence is served `type: exception`, its id and
  `originalStart` still the slot's, on GET, `calendarView` and
  `calendarView/delta`; the PATCH answers with that projection.
- `DELETE` on an edited occurrence drops the edit and excludes the slot.
- A master write that reshapes the series (start, zone, pattern, kind)
  drops every edit and every exclusion of a slot the new series no
  longer generates, so neither can revive when a later edit brings the
  slot back. A write that would leave an edited occurrence ending
  before it starts is 400.

### Extra occurrences (RDATE)

A series written through CalDAV, Google, JMAP or a fixture can carry
RDATE inclusions: dates beyond its pattern (or a series of such dates
with no pattern). Graph has no carrier for one, so:

- `calendarView` and `calendarView/delta` serve every occurrence,
  inclusions included, under ordinary occurrence ids; GET, PATCH, the
  RSVP actions and DELETE address them like any occurrence (DELETE
  excludes the slot and keeps the inclusion).
- The master is `seriesMaster`, and serves its `recurrence` only when
  every inclusion is an occurrence its pattern generates (a redundant
  one does not suppress it). An inclusion the pattern does not
  generate omits `recurrence`: a pattern beside it would say the
  series is the pattern alone. Exclusions never suppress it (they are
  Graph deleted occurrences).
- A scalar PATCH keeps the inclusions. A `recurrence` write (a pattern
  or null) replaces the whole schedule: inclusions and exclusions go,
  edits on occurrences the new series still has stay. A timed /
  all-day flip of a series with inclusions is 400, and so is a start
  move that would leave an inclusion before the new start.

`range.endDate` is an inclusive local date in the series zone. A
written one is stored as a DATE `UNTIL` (the iCalendar projections
lower it to the last second of that local day). A stored UTC or
local-reading `UNTIL` (written through CalDAV, Google or JMAP) reads
back as the last local date the series reaches: the cutoff's local
date when the series clock time that day is not past the cutoff, else
the day before. That is exact for a fixed-clock series.

## Contacts (`src/graph/contacts.rs`)

GET endpoints project from `[[contact_folder]]` and `[[contact]]`
fixture entries; the POST / PATCH / DELETE verbs below and the
change-script ops mutate them. The full mock projection includes:

- `id`, `parentFolderId`, `displayName`, `personalNotes`.
- `createdDateTime` and `lastModifiedDateTime` when the shared contact
  dates are known, emitted in UTC. Both are read-only. A Graph content
  or photo edit clears the modification date because the write
  supplies no new revision.
- `emailAddresses`: `[{ address, name? }]`, the model's email
  `address` / `name`. The email `label` and `primary` have no Graph
  slot.
- Phones by kind: `mobile` / `cell` -> `mobilePhone` (one; a second
  stored mobile number is listed under `homePhones`), `work` /
  `business` -> `businessPhones`, anything else -> `homePhones`.
- `companyName` / `jobTitle` / `department` = `organizations[0]`
  (Graph has one organization slot).
- `homeAddress` (label `home`), `businessAddress` (label `work` or
  `business`), `otherAddress` (label `other` or none): the FIRST stored
  address with a matching label, as `physicalAddress { street, city,
  state, postalCode, countryOrRegion }` (street lines newline-joined).
  Addresses with labels outside these slots are omitted from the Graph
  projection.
  The photo is not in the contact JSON; it is the
  `contacts/{id}/photo/$value` subresource (rows below).

Writes (create and sparse PATCH share one rule, `apply_graph_body`)
store or refuse; omitted = untouched, `null` = clear:

- Any non-null top-level property outside the projection above (other
  than the read-only id, folder id, date and `@odata.*` echoes) is a
  400 `ErrorInvalidProperty`, as is an email entry with no address or
  with a key other than `name` / `address`, and a wrongly typed value.
- `emailAddresses` replaces the list; each entry's `label` / `primary`
  carries from the stored email with the same address (`carry_hidden`;
  a changed address carries nothing).
- Each phone key present replaces only its bucket. A rewritten number
  carries its stored `primary`, and its stored kind when that kind
  falls in the same bucket (a `fax` re-sent in `homePhones` stays
  `fax`); new numbers get kind `home` / `work` / `mobile`.
- `companyName` / `jobTitle` / `department` edit only
  `organizations[0]`, creating it when absent; an entry left with no
  field at all is removed. Later organizations are untouched.
- An address slot with an object replaces the structured parts of its
  one matching stored address (label and primary kept, `formatted`
  kept only when the structure is unchanged) or appends a new address
  labelled `home` / `work` / `other`; an all-empty object counts as
  `null`, and `null` removes the matched address (no-op when none -
  the client sends all three slots). Two or more stored addresses
  matching a written or nulled slot is a 400 (ambiguous). A
  `physicalAddress` key outside the five with a non-empty value is a
  400.
- The merged contact must pass `Contact::check_preferences`. A refused
  write changes nothing and mints nothing; a stored one records
  `contact_created` / `contact_updated`.

| Endpoint | Notes |
|----------|-------|
| `GET /v1.0/me/contactFolders` | The folders directly inside the default Contacts folder, as real Graph lists them: never the `is_default` folder itself (the client adds its synthetic `contacts` book independently and syncs it via `/contacts/delta`), never a grandchild (reached via `childFolders`). A fixture folder with no `parent_folder_id` is a child of the account's default folder and reports it as `parentFolderId`; with no default declared, parentless folders are listed top-level with no `parentFolderId`. Paged via `$top` / `$skiptoken`; default top 100, max 250. Order = fixture declaration order. |
| `GET /v1.0/me/contactFolders/{id}` | `id` accepts the literal id or the alias `default` (resolves to the folder with `is_default = true`). A literal id of `default` is reserved for a folder marked `is_default = true`. |
| `GET /v1.0/me/contactFolders/{id}/contacts` | Paged via `$top` / `$skiptoken`; default top 50, max 999. `$select` is parsed and ignored; we always emit the full contact projection above. |
| `GET /v1.0/me/contactFolders/{id}/contacts/{cid}` | Single contact scoped to a folder. 404 if id mismatches the folder. |
| `GET /v1.0/me/contacts/{cid}` | Folder-agnostic single-contact resolver. |
| `GET /v1.0/me/contacts` | Lists the account's declared default Contacts folder, or an empty collection when it has none. The client uses this route for contact list and search when the book is unspecified or is the synthetic `contacts` book. `$top` / `$skiptoken` paginate; `$select` ignored (full projection always). |
| `POST /v1.0/me/contacts` / `POST .../contactFolders/{id}/contacts` | Resolves the folder and creates the contact under one fixture write guard. The bare route and the `default` alias use the account's declared default Contacts folder and return 404 when it has none. The folder route also accepts a folder id in the account. 201 with the contact; mints `mock-contact-N`; 400 stores nothing. |
| `PATCH /v1.0/me/contacts/{id}` | Sparse update under the write rules above. 200 / 400 / 404. |
| `DELETE /v1.0/me/contacts/{id}` | 204 / 404. Records `contact_destroyed`. |
| `$filter=emailAddresses/any(a:a/address eq '...')` | The one contact-list filter, on both list endpoints and both prefixes: exactly this shape (any lambda variable, the same on both sides; optional whitespace around the parentheses and the `:`, at least one space either side of `eq`; none inside `emailAddresses/any` or `/address`), its literal OData-unescaped (`''` is one `'`; the client doubles a quote in the address), matched case-insensitively against each stored address. Any other filter, an empty one, or `$filter` given twice is 400 `BadRequest`, as on the message lists: never the full list or a different match. |
| `PUT /v1.0/me/contacts/{id}/photo/$value` (and `/users/{userId}/...`) | The client's contact photo upload (the photo leg after any field PATCH or move). Body: `Content-Type: image/jpeg`, JPEG start-of-image signature, at most 4 MB (Graph's documented bound, which the client enforces too); anything else is 400 `ErrorInvalidImage` with the photo untouched. Stores the bytes as the contact's photo (read by People, JMAP and CardDAV). 200, empty. Re-sending the stored JPEG is a no-op with no transition (the client replays it as idempotent); any other upload records `contact_updated`. No If-Match (none is documented), no DELETE (Graph documents photo deletion for users and groups, not contacts). |
| `GET /v1.0/me/contacts/{id}/photo/$value` (and `/users/{userId}/...`) | The stored inline photo bytes with their canonical lowercase media type. 404 `ImageNotFound` when there is none or the stored photo is only a URI (Graph has no URI carrier). The client reads it on every contact open and treats a 404 as "no photo", a non-image or error answer as a photo outage that still opens the card. |
| `GET /v1.0/me/contactFolders/{id}/contacts/delta` | A fresh walk pages through the folder by contact id, emitting `@odata.deltaLink` on the final page. Follow-ups walk the account's retained transition history. Created/updated contacts project as full bodies; destroyed contacts emit Graph tombstones (`{ id, "@removed": { reason: "deleted" } }`), as does a contact that has moved out of the folder since the token's state (the calendar delta's rule). `$deltatoken=latest` returns an empty page with a fresh deltaLink (no contact dump). An unknown or expired continuation returns 410 `syncStateNotFound`. The client restarts the affected scope. |
| `GET /v1.0/me/contacts/delta` | Mailbox-level contact delta: the default Contacts folder's (`is_default`) contacts, same bootstrap / follow-up / `latest` semantics as the folder form. The client syncs its synthetic default book (id `contacts`) through this route. An account without a declared default returns an empty page with a deltaLink. The static `delta` segment outranks `/me/contacts/{cid}`. |
| `GET /v1.0/me/contactFolders/{id}/childFolders` | Folders whose wire parent (see the list row above) is `{id}` - so the default folder's children equal the top-level listing, `$top` / `$skiptoken` paged. The client's address-book discovery walks this for every folder `/contactFolders` lists, so a leaf answers an empty collection; an unknown `{id}` 404s `ErrorItemNotFound`. |

Contact delta links bind the account, folder selector, resolved folder,
account state and fixture reset epoch. A fixed folder route returns 404
when the folder is missing.
A continuation compares membership in the previous folder at that
state with membership in the current default. It emits full rows for
contacts in the new default and tombstones for contacts missing from
it that belonged to the old default. A reissued contact id present in
the new default appears once as a live row. Continuations are unpaged.
The alias accepts a valid continuation through a period with no
default folder. Alias bootstrap and `latest` return 404 in that case.

A bootstrap with multiple pages pins the starting folder and state.
Each next link resumes at contact ids strictly greater than the last
one served, so deleting an earlier contact cannot skip an untouched
row. The first delta reconciles from the starting state, upserting
contacts inserted or moved behind the page boundary and retracting
rows that appeared in the pinned folder during paging and since left
the collection. Subsequent delta links describe the current folder
and state. Both link types expire when their state leaves the account's
retained history or the fixture resets. A request combining both token
types or supplying a nonzero `$skip` is 400.

Live contact reads and create/PATCH responses carry `@odata.etag`.
PATCH and DELETE accept an absent `If-Match`, `*` for an existing
contact, or its exact weak tag. A mismatch returns 412
`ErrorPreconditionFailed` without mutating the fixture. A changed photo
also advances the contact's revision. The client uses the source read's
tag for a same-folder field edit performed as part of a move request.

Change-script ops (Lua `change({...})`):

- `contact_folder_create`: array of `{ id, display_name,
  account_id?, parent_folder_id?, is_default? }`. Apply rejects duplicate
  ids, missing or foreign parents, unknown accounts, and a second
  default in the resolved account.
- `contact_folder_update`: array of `{ id, display_name?,
  parent_folder_id?, clear_parent_folder_id? }`. At least one change
  field is required. A new parent must exist in the same account and
  preserve an acyclic hierarchy. `clear_parent_folder_id = true` clears
  the stored parent and cannot accompany a parent id. Omission keeps
  the existing parent.
- `contact_folder_destroy`: array of folder-id strings. Apply
  rejects destruction while any contact or child folder references
  the folder.
- `contact_create`: array of `{ id, folder_id, display_name?,
  emails }`. Same `emails` shape as the static builder: bare
  string sugar or `{ address, name }` table per entry. Folder is
  validated at apply time.
- `contact_update`: array of `{ id, display_name?, folder_id?,
  emails? }`. `emails`, when present, is a full-replace.
- `contact_destroy`: array of contact-id strings.

`fixtures/graph-contacts-incremental.lua` exercises the
new/change/delete trio end-to-end through `contacts/delta`; see
`tests/step.rs::fixture_step_mutations_visible_through_graph_contacts_delta`.

## Master categories (`src/graph/label_sync.rs`)

The Outlook master category list is the Graph analogue of Gmail
labels / JMAP keywords. Flat per-account in real Graph - no
folder scope - and exposed under
`/v1.0/me/outlook/masterCategories`. Wire shape matches Graph's
`OutlookCategory` resource: `id`, `displayName`, `color`
(optional Graph preset enum string).

| Endpoint | Notes |
|----------|-------|
| `GET /v1.0/me/outlook/masterCategories` | List. No paging - the master category list is small and real Graph returns it unpaginated. |
| `GET /v1.0/me/outlook/masterCategories/{id}` | Single. |
| `POST /v1.0/me/outlook/masterCategories` | Body `{ displayName, color?, id? }`. `id` is optional: if absent the mock mints `mock-category-N` via `Fixture::mint_category_id`; if present the mock honours it (real Graph rejects client-supplied ids with a 400, but v0 keeps this permissive so test fixtures can author predictable ids). Duplicate id returns 409 Conflict. Missing `displayName` returns 400. |
| `PATCH /v1.0/me/outlook/masterCategories/{id}` | Body may patch `displayName` and `color`. Unknown fields are ignored. 404 on unknown id. |
| `DELETE /v1.0/me/outlook/masterCategories/{id}` | 204 on success, 404 on unknown id. |

Mutations land via `Fixture::mutate` and append
`category_created` / `category_updated` / `category_destroyed`
to the change log. Real Graph has no `masterCategories/delta`
endpoint, so v0 doesn't expose one either - the change-log
entries are purely observability for tests asserting state
moved.

The fixture format adds a flat `[[category]]` block (see
`reference/fixture-format.md`); the Lua loader exposes the same
shape via `category({...})`.

## Groups (`src/graph/group_sync.rs`)

Cross-account groups: each `[[group]]` in the fixture names a
`members` list of declared `[[account]]` ids. The wire surface
ratatoskr's group-enumeration code path consumes:

| Endpoint | Notes |
|----------|-------|
| `GET /v1.0/groups` | List all groups. No paging in v0 - the group set is small. Members are NOT inlined; clients call `/groups/{id}/members` to expand (matches real Graph). |
| `GET /v1.0/groups/{id}` | Single group; 404 on unknown id. |
| `GET /v1.0/groups/{id}/members` | Project each member-account as a `#microsoft.graph.user` with `id`, `displayName`, `mail`, `userPrincipalName` populated from `account.name`. Real Graph emits each entry typed (user / group / device); v0 only models user-typed members. |
| `GET /v1.0/groups/{id}/transitiveMembers[/microsoft.graph.user]` | Transitive-closure twin of `/members`. v0 has no nested groups, so the closure equals the direct member set, and the `microsoft.graph.user` OData type-cast is an all-pass filter (every member is user-typed). Both alias the `/members` handler. |
| `GET /v1.0/me/memberOf[/microsoft.graph.group]` | Groups containing the bearer-resolved account (`oauth::account_from_bearer`, same fallback-to-primary semantics as Gmail / gcal / People). The `microsoft.graph.group` type-cast is all-pass in v0 (`memberOf` yields only group-typed directoryObjects). |
| `GET /v1.0/users/{userId}/memberOf[/microsoft.graph.group]` | Path-resolved: `me` aliases the bearer-resolved primary, otherwise the `userId` must match a declared account. Unknown id returns 404 `ResourceNotFound`. Same all-pass `microsoft.graph.group` type-cast twin. |

The served Graph surface remains read-only. Fixture change scripts can stage
`group_create`, sparse `group_update`, and `group_destroy` between reads;
they intentionally do not create account delta-log entries or push fan-out.

## Multi-account routing

Graph mail surfaces both `/v1.0/me/...` and
`/v1.0/users/{userId}/...` for the same handler set. `me`
scopes to the primary account; a `userId` naming a declared
`[[account]]` scopes to that account; `me` is also accepted as
the literal value of `{userId}`. As on real Graph, `{userId}` is
the object id or the userPrincipalName: the account `id` (exact
match) or, failing that, the account `name` (case-insensitive).
The loader rejects an account id equal to another account's name,
so the segment always names at most one account. The same resolver
serves the routed twins, `$batch` sub-request URLs and a
`users/{userId}/...` subscription resource. An unknown `userId`
returns HTTP 404 with the Graph `{"error": {"code":
"ResourceNotFound"}}` envelope (a subscription whose resource names
an unknown user too, rather than binding to the bearer). Folder lookups (including
well-known aliases like `inbox`, `drafts`) are scoped to the
named account, so a `/v1.0/users/{secondary}/mailFolders/inbox`
request resolves the secondary account's inbox - not the
primary's.

Coverage: every Graph resource family routes per-account -
mail (`mailFolders`, `messages`, `messages/delta`,
`messages/.../attachments`), calendar (`calendars`,
`calendars/{id}/events`, `calendars/{id}/calendarView/delta`,
`events/{id}`), contacts (`contactFolders`,
`contactFolders/{id}/contacts`, `contacts/delta`,
`contacts/{id}`), and master categories
(`outlook/masterCategories`).

## Connection / transport

- Base URL: `https://graph.microsoft.com/v1.0` (a few flows use
  `/beta`; ignored in v0). Mock will serve `/v1.0/...` over plain
  HTTP on `--graph-port`.
- HTTP/1.1, JSON, UTF-8.
- Bearer auth: `Authorization: Bearer <token>` on every request.
  Refresh-token cycle is invisible to us. The mock accepts any token
  unless the fixture sets `[oauth] enforce = true`, which refuses an
  inactive one (see `reference/ratatoskr-oauth-surface.md`).
- The mock applies no per-mailbox concurrency cap. Bifrost's
  Graph client uses a shared limit of four per mailbox.

## OData envelope

```json
{
  "@odata.context": "<absolute or relative context URL>",
  "value": [ ... ],
  "@odata.nextLink": "https://.../...?$skiptoken=...",
  "@odata.deltaLink": "https://.../...?$deltatoken=..."
}
```

Read by ratatoskr (`ODataCollection` in `types.rs`):

- `value` - required, an array.
- `@odata.nextLink` - absolute URL, optional. Client follows it
  verbatim (`sync/folders.rs`). Relative URLs are not supported.
- `@odata.deltaLink` - absolute URL, optional. Stored per folder for
  the next delta cycle.
- `@odata.context` - tolerated, not required.
- Per-item `@odata.id` and `@odata.type` - tolerated, not required.
- Deleted-item marker on a delta response: `{"@removed": ...}` -
  any truthy value satisfies the parser (`sync/mod.rs`).

## Folder model

Per `types.rs`, `parse.rs`, and `folder_mapper.rs`:

```json
{
  "id": "<opaque>",
  "displayName": "<name>",
  "parentFolderId": "<opaque or null>",
  "childFolderCount": <int>,
  "unreadItemCount": <int>,
  "totalItemCount": <int>,
  "wellKnownName": "<alias or null>"
}
```

Well-known aliases (case-insensitive) and their corresponding labels:

| alias          | label   |
|----------------|---------|
| `inbox`        | INBOX   |
| `drafts`       | DRAFT   |
| `sentitems`    | SENT    |
| `deleteditems` | TRASH   |
| `junkemail`    | SPAM    |
| `archive`      | archive |

The aliases double as path tokens: `GET /me/mailFolders/inbox`
returns the same folder as `GET /me/mailFolders/{opaque-id}` for the
inbox. v0 mock honours both.

## Mail-sync endpoints

### Single-message read + `$batch` hydration

The client hydrates message metadata differently from the delta-only
path the rest of this doc describes: after `messages/delta` surfaces
ids, it batches per-id `GET /me/messages/{id}?$select=...`
sub-requests through `POST /v1.0/$batch`. v0 serves:

- `GET /v1.0/me/messages/{id}` + `/v1.0/users/{u}/messages/{id}` -
  single-message projection (reuses `message_value`), 404
  `ErrorItemNotFound` on unknown id. `$select` parsed + ignored.
- `PATCH /v1.0/me/messages/{id}` (+ `/users/{u}` twin) - flag
  writeback (`isRead` <-> `$seen`, `flag.flagStatus: flagged` <->
  `$flagged`, `categories[]` <-> user keywords) through
  `Fixture::mutate`, recording an `email_updated` transition.
  Direct and batched PATCH store `importance` as Graph metadata on
  any message. The value must be `"low"`, `"normal"`, or `"high"`.
  Other values, including null, return 400 and leave the whole PATCH
  unapplied. An importance-only PATCH keeps the email id, MIME bytes
  and UIDs and records an `email_updated` transition.
  Draft content PATCH accepts `subject`, `body`, `from`,
  `toRecipients`, `ccRecipients`, `bccRecipients`, `replyTo`, and
  the boolean `isReadReceiptRequested`.
  An omitted field keeps its value. A null `from` clears the sender,
  and an empty recipient array clears that list. A body replaces the
  stored representations with its single `text` or `html` representation
  (case-insensitive, including empty content). Content writes require
  a structured draft, judged on the stored message before applying
  any field. A sent message gets 400 `ErrorInvalidPropertyUpdateSentMessage`.
  A raw-MIME draft, a raw header shadowing the edit, malformed content,
  and an `attachments` PATCH get 400 `ErrorInvalidRequest`. A content
  change replaces the email under the Graph id (see "Draft content
  identity" below): the Graph id stays, the JMAP / Gmail id and the IMAP
  UIDs are new. A receipt-only or flag-only PATCH, or a replayed edit,
  replaces nothing. The conversation stays fixed.

  The reply-threading extended properties are written as described
  in "Reply threading" below. Both PATCH routes store the
  `Integer 0x1081` marker described in "Last verb executed". A direct PATCH of `SystemTime 0x3FEF`
  acknowledges the scheduled-send time in the request log. Other
  extended-property writes return 400 `ErrorInvalidRequest`, including
  reaction properties on either route and a deferred-send stamp in `$batch`.
  Any refusal applies nothing from the body. An `If-Match` header is
  honoured against `@odata.etag` (412 `ErrorPreconditionFailed` on a
  mismatch). Direct and batched writes share the same check. Each batch
  sub-request sees the revisions committed by preceding sub-requests, so
  a PATCH followed by a move using the same pre-PATCH tag rejects the
  move with 412. The tag follows the Graph item's durable revision across
  native email replacement. Successful writes that return the item
  project its committed tag. The client can refresh its cache from the
  mutation response and invalidates the cached entry after move,
  permanent delete, 404 or 412.
- `POST /v1.0/me/messages/{id}/permanentDelete` (+ `/users/{u}` twin)
  and `DELETE /v1.0/me/messages/{id}` (+ `/users/{u}` twin) share the
  mock's permanent deletion. The client batches the parameterless
  POST action for message destroy and uses direct DELETE for draft
  cleanup. Both retire the message's UID slots and record
  `email_destroyed` with the owning account, so the next
  `messages/delta` tombstones it. The mock returns 204 on success,
  404 on an absent message, and 412 on a supplied mismatched
  `If-Match`. Direct and batched requests share the `delete_message`
  Lua hook.
- `POST /v1.0/me/messages/{id}/move` (+ `/users/{u}` twin) - body
  `{ destinationId }`. Resolves a folder ID or well-known alias in the
  message's account, replaces `mailbox_ids` with the resolved ID, syncs
  UIDs, and records `email_updated`. Direct and batch requests return
  201 with the moved message, 404 for an unknown message, 412 for an
  `If-Match` mismatch, and 400 `ErrorInvalidRequest` for a missing,
  empty, unknown, or foreign destination. A refused move leaves state
  and memberships unchanged.
- `POST /v1.0/me/messages` (draft create) + `POST
  /v1.0/me/messages/{id}/send` (+ `/users/{u}` twins) - the client has
  TWO send paths, both create-draft-then-send, not
  `/sendMail`. The structured compose POSTs a JSON
  Message (`Content-Type: application/json`); the raw-MIME import
  (used by ratatoskr's MDN read-receipt dispatch
  and any raw send) POSTs `Content-Type: text/plain` with the
  STANDARD base64 of the RFC822 octets. The create handler branches on
  the content type. JSON accepts an object with optional `subject`,
  `body`, `from`, `toRecipients`, `ccRecipients`, `bccRecipients`,
  `replyTo`, `isReadReceiptRequested`, `singleValueExtendedProperties`,
  and `attachments`.
  The content fields have the same value shapes as draft PATCH. The
  reply-threading properties set In-Reply-To / References as described
  in "Reply threading" below. Reaction ids and `Integer 0x1081` in
  JSON draft create return 400 `ErrorInvalidRequest`. An `attachments` array can be empty or
  contain `#microsoft.graph.fileAttachment` objects (in `@odata.type`)
  with `name`, `contentType`, standard-base64 `contentBytes`, optional
  `isInline` (default false), and optional bare `contentId`. The files
  are stored in the draft and remain on the Sent copy. Unsupported
  fields (including `internetMessageHeaders` and `importance`),
  malformed fields, and unsupported attachment
  types return 400 before creating any draft. The text/plain path decodes
  the base64 and parses the MIME (subject / from / to / message-id /
  in-reply-to / references / body). Both paths join the reply's parent
  conversation at create when the headers and subject match, as
  described in `reference/fixture-format.md` ("Threading"), and file
  the result as a `$draft`-keyworded Email in the Drafts-role mailbox
  (or the first mailbox if none). Mailbox selection, UID allocation,
  and the `email_created` transition run under one fixture write
  guard. An account with no mailbox returns 404 `ErrorItemNotFound`
  before reporting any body error. A successful create returns 201
  with a real id (GET/PATCH find it). Send returns 202 and
  moves the draft into the Sent-role mailbox (dropping `$draft`) when
  one exists, so a follow-up `messages/delta` returns the sent copy
  addressed per the MIME `To:`; with no Sent-role mailbox the draft
  stays put. The move and the `$draft` drop are one transition, with
  the Sent mailbox resolved under the same write guard, so the Gmail
  `DRAFT` label delta and the JMAP mailbox counts derived from it see
  the whole send. An unknown id is 404 `ErrorItemNotFound`.
- `GET /v1.0/me/messages/{id}/$value` (+ `/users/{u}` twin) -
  assembled RFC 822 bytes (`text/plain`), the client's raw
  body-fetch path. Reuses `crate::imap::assembled_rfc822`, so the
  Graph `$value` and IMAP `BODY[]` surfaces are byte-identical (the
  shared MIME tree: `multipart/alternative` when both body
  representations are stored, `multipart/mixed` around it when the
  email carries attachments; see `reference/ratatoskr-imap-surface.md`
  "Message bodies").
- `GET /v1.0/me/messages` (+ `/users/{u}` twin) - account-wide
  message collection (not folder-scoped). The client fetches a whole
  conversation here via `$filter=conversationId eq '<thread>'`; v0 maps `conversationId` to
  the email's `thread_id`. `$top`/`$skiptoken` paginate. The client's
  message search drives this route and the folder
  list with EITHER `$filter` OR `$search`; see "Message search" below.
- Message search (`src/graph/search.rs`), shared by `GET .../messages`
  and `GET .../mailFolders/{id}/messages` on `/me` and `/users/{u}`.
  Both languages evaluate against the row as that route projects it
  (`parentFolderId` is the folder the row is served under; the
  account-wide collection uses the first mailbox). `$filter` subset:
  `and` / `or` / `not`, `contains()` on `subject` / `body/content`
  (case-insensitive substring), `eq` on `conversationId` /
  `parentFolderId` / `id` / `subject` / `from/emailAddress/address`,
  `eq` / `ne` on `isRead` / `isDraft` / `hasAttachments`, comparisons on
  `receivedDateTime` / `sentDateTime` (offsetless literal = UTC,
  fraction kept), `categories/any(c:c eq '...')` (exact membership).
  `$search` (KQL) subset: `AND` / `OR` / `NOT`, implicit AND, parens,
  `from` / `to` / `cc` / `bcc` / `recipients` (address or display
  name; `to` is To only), `subject`, `body`, `attachment` (per
  filename), `category` (per category), `hasattachment`, and `sent` /
  `received` against a UTC `YYYY-MM-DD`; a bare term searches from /
  subject / body. Text follows Exchange AQS word semantics: a quoted
  value is a whole-word phrase within one value (`category:"Red"`
  matches `Dark Red`, not `Redo`), an unquoted one a word prefix
  (`category:red` matches `Redo`). Graph's message-search docs do not
  list `category`; the AQS rule is the modelled stand-in. `$search`
  results sort by `sentDateTime` descending and stop at 1000 per
  collection (Graph's ceiling, which the client reads as truncation); a
  `$filter` list keeps `receivedDateTime` descending, uncapped.
  Everything else is a 400 `BadRequest` naming the unmodelled piece,
  never a silent full list: `$search` with `$filter` or `$orderby`
  (Graph refuses both pairs), an `$orderby` other than
  `receivedDateTime desc`, `contains()` on a sender or recipient (Graph
  refuses it), or any other property or lambda. For ambiguous-create
  draft recovery, JSON draft create stores opaque string id and value
  pairs from `singleValueExtendedProperties`. The filter
  `singleValueExtendedProperties/any(ep:ep/id eq '...' and ep/value eq '...')`
  requires both exact comparisons to match the same opaque pair. For
  modelled ids, it uses the shared property id parser and compares
  the projected string value.
- `POST /v1.0/$batch` - `{ requests: [{id, method, url, headers?, body?}] }` ->
  `{ responses: [{id, status, headers, body}] }`. Runs sub-requests in
  input order through the shared message cores. Each item takes its
  own fixture guard, so other requests can run between items. The
  client batches GET hydration, PATCH, POST
  `.../move`, POST `.../permanentDelete`, and extended-property
  collection GET and property DELETE. Bifrost's observed item ETags
  can travel in each write's `If-Match` header. The mock also accepts a
  batched message DELETE. URLs are relative (`/me/...` or
  `/users/{u}/...`, with or without the `/v1.0` prefix). Each
  sub-request has its own status, including 404 for an unknown
  route and 501 for an unmodelled method on a message path.

  A message hydration GET runs the direct route's `get_message` Lua
  hook after account resolution and before query validation or message
  lookup. The hook runs outside the fixture guard and receives the
  decoded `req.message_id`. Direct and batched GETs share its
  `call_index`, and failures affect only the current request or item.

  After resolving the account, a message PATCH, move, DELETE or
  permanentDelete runs the same `patch_message`, `move_message` or
  `delete_message` Lua hook as the direct route. Direct and batched
  calls share the command's `call_index` and pass the decoded
  `req.message_id`. The hook runs outside the fixture guard and
  before the mutation's validation. A tagged refusal is a 400 for
  that item. A callback dispatch failure is a 500
  `ErrorInternalServerError` for that item. The batch returns 200
  and continues with later items.

  Sub-request URLs are PERCENT-ENCODED. The client percent-encodes
  each id component, escaping `@`, `/`, `+`,
  `=`, `:` and friends, so a shared-mailbox hydration GET arrives as
  `/users/shared%40contoso.com/messages/AAMk%2Bx%2Fy%3D` - real
  Microsoft mailbox ids are SMTP addresses and real message ids are
  base64-shaped, so this is the ordinary case, not an exotic one.
  Unlike the routed endpoints (axum's `Path` extractor decodes for
  free) this parser is hand-rolled, so it splits the path on its RAW
  `/` separators and decodes each segment afterwards
  (`odata::decode_path_segment`). The order is load-bearing in both
  directions: no decoding at all and the `/users/{owner}` segment
  misses `Fixture::account`; decoding before the split and a `%2F`
  inside a message id becomes a segment boundary, so the id is
  mis-read as an `{id}/{suffix}` pair and the hydration GET routes
  into the `move` / property-collection arms. Only the path is
  decoded - the query keeps its own rules, where `+` means a space.
  `fixtures/graph-reserved-ids.toml` stages both reserved-character
  ids; every other fixture uses hyphenated ASCII that survives a
  missing decode unchanged.

  `DELETE .../messages/{id}/singleValueExtendedProperties/{propId}` is
  Bifrost's batched extended-property clear, including reaction removal.
  Served on both the `$batch` arm and the routed twin. The client
  treats a 404 eligible for absence inference as an already-cleared
  property and treats a 501 as a failure. The mock answers 404 for an
  unknown message, a property id the fixture models nothing for, and a
  property the item does not carry (real Graph has no navigation
  entry to delete either). Property ids resolve through the same
  parser as the read path's `$filter`, so a consumer's casing or
  spacing variant resolves the same way on read and on clear. The
  same verb clears a reply-threading property (the client's
  draft-update clear, sent unbatched); a PRESENT threading property
  on a message whose threading may not be written is a 400, never a
  404, because the consumer reads that 404 as a completed clear (see
  "Reply threading").

### Folder mutation

`src/graph/mail.rs` serves the mailFolder write surface: `POST .../mailFolders` (top-level) and
`POST .../mailFolders/{parent}/childFolders` create
(`{ displayName }` -> 201 folder); `PATCH .../mailFolders/{id}`
rename (`{ displayName }`); `POST .../mailFolders/{id}/move`
(`{ destinationId }`, the literal `msgfolderroot` re-parents to top);
`DELETE .../mailFolders/{id}`. All mutate the shared `Mailbox` set
through `Fixture::mutate` (`mailbox_*` transitions, observed by JMAP
`Mailbox/changes`). New folder ids are `mock-mailbox-N`, never reissued
after a delete.

Child creation resolves the parent and creates the child under one
fixture write guard. The parent may be a folder id or a well-known
alias in the request account. An absent or foreign parent returns
404 `ErrorItemNotFound` before a folder id is allocated.

Rename and delete resolve the folder id or well-known alias under
the write guard that applies the mutation. Folder moves resolve
both the source and destination under that same guard. A destination alias resolves to the account's canonical folder
id. A missing source returns 404 `ErrorItemNotFound`. Missing, empty,
unknown, or foreign destinations and destinations that would make a
folder its own ancestor return 400 `ErrorInvalidRequest`. A refused
move leaves the tree and account state unchanged. Create, rename,
move, and recoverable delete also return `400 ErrorInvalidRequest`
if the proposed tree would give a sibling or projected mailbox name
two owners.

`DELETE` follows Exchange's folder lifecycle (the client sends a plain
`DELETE`, never `permanentDelete`):

- A default folder (any role-bearing mailbox), or a folder with one in
  its subtree, is refused: 400 `ErrorDeleteDistinguishedFolder` (the
  EWS code; Graph documents none, so this is the mock's chosen shape).
- Outside Deleted Items the delete is RECOVERABLE: the folder moves
  under the account's `role = "trash"` mailbox with its subtree and
  messages intact (`mailbox_updated`). It therefore stays visible to a
  recursive `/mailFolders` + `/childFolders` walk, under Deleted Items.
- Inside Deleted Items it is permanent: the subtree goes leaves first,
  and every message in it is destroyed, other mailbox memberships
  notwithstanding (an Exchange item lives in one folder; on the shared
  fixture the message disappears from every protocol's view).
- An account with no `role = "trash"` mailbox cannot express the
  recoverable branch; the delete is refused with 400
  `ErrorInvalidRequest` naming the missing declaration rather than
  being silently made permanent. Real Graph always has Deleted Items.

### Folder resolution

```
GET /v1.0/me/mailFolders/{alias}
```

Returns the single folder matching `alias` (well-known) or `id`
(opaque). 404 if neither matches. See `sync/folders.rs`.

### Folder tree

```
GET /v1.0/me/mailFolders?$top=250
GET /v1.0/me/mailFolders/{folderId}/childFolders?$top=250
```

Returns `ODataCollection<Folder>`. Pagination via `@odata.nextLink`
when the page is full. See `sync/folders.rs`.

### Initial message fetch

```
GET /v1.0/me/mailFolders/{folderId}/messages
    ?$filter=receivedDateTime ge 2025-02-01T00:00:00Z
    &$select=<MESSAGE_SELECT>
    &$expand=<EXPAND>
    &$top=50
    &$orderby=receivedDateTime desc
```

The `$filter` goes through the message-search evaluator (see "Message
search" above), so it composes with any other modelled clause and an
unmodelled one is a 400 rather than ignored. The date-time is strict
RFC 3339; offsetless is UTC, the fraction is kept, and a malformed
value is 400 `BadRequest` rather than a dropped filter.

`MESSAGE_SELECT` fields (in `types.rs`):

```
id, conversationId, subject, bodyPreview, body, uniqueBody,
from, toRecipients, ccRecipients, bccRecipients, replyTo,
receivedDateTime, sentDateTime, isRead, isDraft, hasAttachments,
importance, parentFolderId, categories, flag,
inferenceClassification, isReadReceiptRequested,
internetMessageHeaders, internetMessageId
```

`EXPAND` (in `types.rs`):

```
attachments($select=id,name,contentType,size,isInline,contentId,contentBytes),
singleValueExtendedProperties($filter=...REACTIONS_GUID...)
```

Page size: 50 (`BATCH_SIZE` in `sync/mod.rs`). Pagination via
`@odata.nextLink`.

### Delta sync bootstrap

```
GET /v1.0/me/mailFolders/{folderId}/messages/delta
    ?$select=<...>&$expand=<...>
```

Walks pages until a response carries `@odata.deltaLink` (no
`nextLink`). The deltaLink is stored per folder, in
`sync/delta_tokens.rs`.

Minimal-bootstrap variant for newly discovered folders:

```
GET /v1.0/me/mailFolders/{folderId}/messages/delta?$deltatoken=latest
```

Returns no messages, just a fresh `@odata.deltaLink`, from
`sync/delta_tokens.rs`.

For backfill tests, a scripted stale-inventory window adds retired
messages to the folder's plain message list and its tokenless delta
bootstrap. The saved rows participate in sorting and paging. Single
message reads, writes and tokened delta resolve against live mail
and the ordinary change log. See
[fixture change scripts](fixture-format.md#incremental-change-scripts).

### Delta sync query

```
GET <deltaLink-from-previous-cycle>
```

The change log compares the message's membership in this folder at the
token and at the current state. A message that began in the folder and
has since moved out or been deleted appears as an
`{"@removed": ..., "id": "<opaque>"}` item in `value[]`. A message that
moved in appears as a full message. An item touched during the window
and present at both ends appears once as an updated item, including a
draft content edit that preserves the Graph id. Items absent from the
folder at both ends are omitted. The client ignores the content of
`@removed` (`sync/mod.rs`).

A "no changes since last cycle" response is empty `value[]` with an
immediate `@odata.deltaLink`.

## Message model

`types.rs`, `parse.rs`. The non-trivial fields:

- `id` (string, required).
- `conversationId` (string, optional). Falls back to `id` for
  threading.
- `subject`, `bodyPreview` (string, optional).
- `body`: `{"contentType": "html"|"text", "content": "..."}`.
- `from`: `{"emailAddress": {"address": "...", "name": "..."}}`.
- `toRecipients`, `ccRecipients`, `bccRecipients`, `replyTo`: arrays
  of the same recipient shape.
- `receivedDateTime`, `sentDateTime`: ISO 8601 strings (RFC 3339 or
  naive accepted).
- `isRead`, `isDraft`, `hasAttachments`: bool.
- `importance`: stored Graph metadata, `"low"|"normal"|"high"`.
  Messages start at `"normal"` and message PATCH can overwrite it.
- `parentFolderId`: opaque folder id.
- `categories`: array of strings (custom keyword labels).
- `flag`: `{"flagStatus": "flagged"|"notFlagged"|"complete"}`.
- `inferenceClassification`: `"focused"|"other"`. `"focused"` adds a
  FOCUSED label client-side.
- `isReadReceiptRequested`: stored boolean, default false. Structured
  send can set it at draft creation, and the Sent copy retains it. It
  is Graph metadata and does not synthesize a MIME header.
- `internetMessageHeaders`: `[{"name": "...", "value": "..."}]`.
  Headers ratatoskr looks up case-insensitively (see `parse.rs`):
  `Message-ID`, `References`, `In-Reply-To`,
  `Authentication-Results`, `List-Unsubscribe`,
  `List-Unsubscribe-Post`, `Disposition-Notification-To`.
- `internetMessageId`: string.
- `attachments`: array of attachment objects.
- `singleValueExtendedProperties`: array of extended-property
  objects. Carries Exchange reactions, the reply-threading properties
  and the last-verb marker. See the sections below.

Mapping from saehrimnir's fixture:

- fixture `keywords` containing `$seen` -> `isRead: true`.
- fixture `keywords` containing `$flagged` -> `flag.flagStatus =
  "flagged"`.
- non-`$`-prefixed keywords -> `categories[]` entries.
- fixture `body_html` -> `body: {contentType: "html", content: "..."}`
  whenever an HTML representation is stored (empty included), else
  `body_text` -> `body: {contentType: "text", content: "..."}`. Graph
  has one body, real Graph serves HTML by default, and the client
  routes the content by `contentType`.
  The structured draft create stores `body.content` as HTML when
  `body.contentType` is `html` (any case; the client sends `HTML`), else
  as plain text. `$filter` `contains(body/content, ...)` and KQL
  `body:` match either stored representation, so adding HTML never
  hides a plain-text match.
- fixture `from`, `to`, `cc`, `bcc`, `reply_to` -> the recipient
  arrays in their natural shape.
- fixture `received_at`, `sent_at` -> ISO 8601 strings.
- `internetMessageHeaders` -> every field of the message's assembled
  header block, in order, each value unfolded with its leading
  whitespace dropped: the same block IMAP `BODY[HEADER]`, `$value` and
  JMAP `header:*` read. For an ordinary email that block is rendered
  from the canonical fields (`From`, `To`, `Date`, `Subject`,
  `Message-ID`, `In-Reply-To`, `References`, `MIME-Version`,
  `Content-Type`, ...); for a `body_raw_bytes` email it is the raw
  block verbatim, which is how a fixture stages `Authentication-Results`
  / `List-Unsubscribe` / `Disposition-Notification-To`.
- fixture `message_id` -> the standalone `internetMessageId` (first
  entry), canonical even for a raw-bytes email, like the other
  convenience properties.
- fixture `reaction_type`, `reaction_count`, and the `In-Reply-To` /
  `References` fields of the assembled header block, plus the stored
  last-verb marker ->
  `singleValueExtendedProperties` entries (below).

## Message reactions (`singleValueExtendedProperties`)

Exchange stores a message's reaction state as named properties in the
property set `{41F28F13-83F4-4114-A584-EEDB5A6B0BFF}`. Two are
modelled:

| Property id                                                            | Fixture field    |
|------------------------------------------------------------------------|------------------|
| `String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name OwnerReactionType`  | `reaction_type`  |
| `Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name ReactionsCount`    | `reaction_count` |

Two request shapes reach them, and both are served off one projection
and one filter-selection rule:

```
# 1. expand on the message
GET /v1.0/me/messages/{id}
    ?$expand=singleValueExtendedProperties($filter=id eq '<owner id>'
                                            or id eq '<count id>')

# 2. the nested property collection - THE shape the reaction refresh
#    drives, one sub-request per message, chunked ~20 per $batch
GET /v1.0/me/messages/{id}/singleValueExtendedProperties
    ?$filter=id eq '<owner id>' or id eq '<count id>'
```

Shape 1 returns the whole message projection with a
`singleValueExtendedProperties` array on it; shape 2 returns only
`{ "@odata.context": ..., "value": [ { id, value } ] }`. Do not
conflate them: a consumer driving shape 2 reads `value`, and serving
it the message projection (or a 501) is invisible to it except as a
failure.

Serving rules (both shapes):

- The `$expand` value is split on commas outside parentheses and
  outside quoted literals, so the inner `$select` of a sibling
  `attachments(...)` clause, the `or`-joined `$filter` disjunction and
  a parenthesis inside a quoted property id all survive intact.
  Navigation clauses are recognized by their exact name.
- The `$filter` grammar (expand option and nested collection alike)
  is `id eq '<id>'`, any number joined by `or`. An id the mock does
  not model selects nothing; anything outside the grammar (`ne`,
  `and`, another expand option, an unbalanced clause) is a 400
  `BadRequest` naming the unsupported piece - per route, per item in
  `$batch` - never an empty or a full selection.
- Only properties the `$filter` selected are emitted. A
  `singleValueExtendedProperties` expand with no `(...)` options, or a
  nested-collection read with no `$filter`, means "every extended
  property on the item" and yields every modelled property the item
  carries, including reply threading and the last-verb marker.
- A selected property whose fixture slot is unset is OMITTED, not
  emitted with an empty value. "Absent" and "present but empty" are
  different states to a consumer reconciling reaction rows: absent is
  how a removed reaction reads back.
- `value` is a JSON string on both properties, including the count -
  Graph's `singleValueLegacyExtendedProperty` resource types `value`
  as `String` regardless of the underlying MAPI type.
- The `singleValueExtendedProperties` key is always present on a
  projected message (an unexpanded read gets `[]`), so a consumer can
  read it unconditionally.
- A property id matches by its parts: the type must be the property's
  own (`Integer` for the count, `String` for the owner reaction). The type, the
  GUID, the `Name` keyword and the name compare case-insensitively and
  any run of whitespace separates them - deliberately more liberal
  than real Graph, which is case-sensitive on the name, so a consumer
  spelling variant still resolves.
- The same projection backs the folder message list and
  `messages/delta`, so an initial-sync page carries reactions without
  a per-message follow-up.
- A reaction-only collection read for a message with no reaction
  staged returns a clean 200 with an empty collection. The consumer's three-lane batch accounting
  treats a non-2xx item as `failed` and refuses to read it as a state,
  so degrading "no reaction" to an error strands the cached reaction
  instead of clearing it. A genuinely unknown message id is still a
  per-item 404.

Reactions are authorable in a fixture (`reaction_type` /
`reaction_count` on `[[email]]`) and mutable mid-run through the
`email_reaction` change-script op, which applies as a regular email
update so the change surfaces in the next delta cycle. See
`reference/fixture-format.md` and `fixtures/graph-reactions.{toml,lua}`.
Tests: `tests/graph.rs` (standalone + batched reads, per-property
filter, absent case) and
`tests/step.rs::fixture_step_drives_reaction_add_change_and_clear`.

Graph serves reaction property reads and DELETE clears. Direct and
batched message PATCH return 400 `ErrorInvalidRequest` when the body
names either reaction property and leave the entire update unapplied.
JSON draft create refuses both reaction ids with 400 `ErrorInvalidRequest`.
Message-list property filters, expanded and nested reads, and property
DELETE all use the canonical reaction slots.

## Last verb executed (`Integer 0x1081`)

Direct and batched message PATCH store one signed 32-bit
`PidTagLastVerbExecuted` value per message. Bifrost sends `"102"` for
reply and `"104"` for forward. The next write replaces the value. A
duplicate marker id or an invalid integer string refuses the whole PATCH
with 400 `ErrorInvalidRequest`. A non-string value fails the property-array
validation with 400 `InvalidRequest`.

The marker starts unset and updates Graph metadata in place. The
extended-property projection returns it as a decimal string, the
message-list property filter compares that string, and property DELETE
clears it. Microsoft documents the property and verb values in
[MS-OXOMSG § 2.2.1.14](https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxomsg/87a8b6b8-59a4-4859-9dcd-8b0f36e3d729).
Bifrost's marker-only Graph PATCH remains unverified against a live tenant.

## Reply threading (`String 0x1042` / `String 0x1039`)

Graph refuses standard headers in a JSON message's
`internetMessageHeaders`, and `createReply` needs the parent's Graph id,
so the client's Graph draft create, draft update and send carry reply
threading as the MAPI properties Exchange converts to and from the
header fields (MS-OXCMAIL):

| Property id     | MAPI property              | Header field  |
|-----------------|----------------------------|---------------|
| `String 0x1042` | `PidTagInReplyToId`        | `In-Reply-To` |
| `String 0x1039` | `PidTagInternetReferences` | `References`  |

The property IS the header field. There is no separate stored pair:

- Read: the value is the field as the message's assembled header block
  carries it (the block `$value`, IMAP and `internetMessageHeaders`
  serve): the first field of that name, folds unfolded (line break
  dropped, the whitespace after it kept), the one space after the
  colon stripped; a present empty field reads `""`. So a value written
  here reads back exactly, and a received or raw-bytes message exposes
  its own header (what MIME-to-MAPI conversion does). The id matches by
  type and tag (`String`, hex `0x1042` / `0x1039`, case-insensitive).
- Write, on a JSON draft create (`POST .../messages`, beside the
  send's lookup pair) and on a PATCH (routed or `$batch`): the value
  becomes the message's `In-Reply-To` / `References` field byte for
  byte, so the draft's header block carries it and the Sent copy a
  send files is delivered with it, on every surface that reads the
  message. Nothing is ever normalized: a value is refused (400
  `ErrorInvalidRequest`, nothing applied, no draft minted) when it
  holds a control character, is blank, has a leading, trailing or
  repeated space, or would not fit one 998-character header line with
  its field name (the renderer does not fold); and when one body names
  the same property twice. No message-id grammar is imposed beyond
  that.
- Clear: `DELETE .../singleValueExtendedProperties/String%200x1042`
  (the PATCH-then-DELETE the client's draft update sends; an empty value
  would still be a header). 204; 404 when the message does not carry
  the field.
- Who may be written: a write or a clear needs a structured draft,
  judged on the STORED message before any other field of the request
  applies (a PATCH adding a `$draft` category cannot let itself
  through). A message without `$draft` is refused 400
  `ErrorInvalidPropertyUpdateSentMessage`; a raw-MIME draft (its header
  block is served verbatim) and a draft whose field was given raw by a
  JMAP `header:*` create are refused 400 `ErrorInvalidRequest`. A
  present property that may not be cleared is that 400, never a 404.
- Content identity: a write or clear that changes the field changes
  the message's content, so the email under the Graph id is replaced
  (see "Draft content identity" below). A write that leaves the field
  as it was (a replayed PATCH) replaces nothing.

Coverage limit, a visible difference from Exchange rather than a
silent one: Exchange stores the string verbatim; the mock refuses a
valid value it cannot reproduce byte for byte, such as a parent
Message-ID carrying a comment with a double space.

Tests: `tests/graph.rs` (`graph_json_draft_threading_reaches_the_sent_headers`,
`graph_draft_threading_updates_and_clears_with_fresh_uids`,
`graph_threading_writes_refuse_what_they_cannot_store`,
`graph_threading_properties_read_any_message_header`).

### Draft content identity

Exchange edits a draft in place: the Graph item id a create returned
addresses the draft across every edit, and the client's draft update
relies on it (PATCH, then the property DELETE, then a GET of the same
id). JMAP cannot see that as one message (RFC 8621 section 4: only
`keywords` and `mailboxIds` of an Email change, and a `blobId` names
fixed bytes), nor can Gmail (a message id names fixed content; Gmail's
own draft edit mints a new message under the draft handle). So the
Graph message id is a handle over replaceable content
(`Email::graph_id`, `Fixture::replace_email_content`):

- A Graph write that changes a draft's content - a content PATCH
  (`subject`, `body`, `from`, recipients, `replyTo`), a threading
  write, or a threading clear - retires the email under the item and
  puts a new one, with a freshly minted `mock-email-<n>` id, in its
  place, in one transition. "Changes content" is judged field by field
  on what JMAP and Gmail serve as fixed (`Email::same_content`: the
  header fields, the stored body strings, attachments, raw bytes), so
  a flag, category, reaction, last-verb or `isReadReceiptRequested` write,
  and a replayed edit, replace nothing.
- Graph keeps the item id on every read and write (`id`,
  attachment `@odata.id`, `$filter=id eq`, the EWS handle
  `translateExchangeIds` returns), and its change feeds are keyed by it:
  `messages/delta` reports the edit as one updated row, a later delete
  of the replacement through any protocol as the item's tombstone.
  Both direct writes and scripted changes publish on account state
  advances. The Graph notification classifies message changes by the
  item, so a replacement there reads `updated`.
- JMAP sees the old Email destroyed and a new one created
  (`Email/changes`; a draft also carrying IMAP `\Deleted` is invisible
  to JMAP at both ends, so neither is reported); the old id and its
  `blob-<id>` URLs no longer resolve. Gmail history records `messagesDeleted` for the old message
  and `messagesAdded` for the new one; a Gmail draft handle naming the
  old message follows to the new one. IMAP sees the old UID expunged
  and a new UID in each mailbox (a client never sees new bytes under a
  cached UID). An `EmailSubmission` row keeps naming the old Email.
- The retired id stays reserved until `POST /test/fixture/reset`: never
  minted again, and a change-script `email_create` of it, or of an id
  whose blob ids would alias its own, is refused (see
  `reference/fixture-format.md`). The Graph item id is always the
  first id of its chain, so it is reserved too and never collides with
  another email's own id.
- The conversation (`conversationId`, the JMAP thread) and the email's
  position in fixture order are kept.

Tests: `tests/graph_draft_identity.rs`, plus the threading and content
PATCH tests in `tests/graph.rs`.

## Attachment model

`types.rs`:

```json
{
  "id": "<opaque>",
  "name": "report.pdf",
  "contentType": "application/pdf",
  "size": 1024000,
  "isInline": false,
  "contentId": null,
  "contentBytes": "<base64 or null>"
}
```

`contentBytes` is null for attachments larger than ~100 KiB; the
client downloads them via `/$value`. v0 mock has no fixture
attachments yet so the array is always empty. When fixtures grow
attachments, this is the moment to fill it in.

## Wire-format strictness

- camelCase everywhere (`types.rs` uses
  `#[serde(rename_all = "camelCase")]`).
- The client accepts ISO 8601 dates with or without timezone, with
  or without fractional seconds. The mock always emits
  `<yyyy>-<mm>-<dd>T<HH>:<MM>:<SS>Z` (full UTC). What the mock
  accepts from the client is strict RFC 3339 shape (`T` separator,
  seconds present, `.` fraction of at most nine digits), with or
  without an offset as each route above states; jiff's wider forms
  (space separator, missing seconds, comma fraction) are refused.
- `@odata.nextLink` MUST be an absolute URL or the client breaks
  (`sync/folders.rs`).
- 401 triggers token refresh; the mock returns 401 only under
  `[oauth] enforce = true`.
- 429 triggers exponential-backoff retry; v0 never emits.

## Account settings and webhook subscriptions (`src/graph/settings.rs`)

These routes do not advance the fixture change log. Mailbox settings
and message rules return shaped responses without storing writes.

- `GET /v1.0/me/mailboxSettings` (+ `/users/{u}`) -> a disabled
  `automaticRepliesSetting` (the client reads it as "vacation off").
  `PATCH` echoes the submitted setting (`vacation_set` ignores the
  response body).
- `GET /v1.0/me/mailFolders/{folder}/messageRules` -> empty `value`;
  POST create echoes the body with a minted id; PATCH echoes; DELETE
  204; GET-by-id 404 (no rules stored).
- `POST /v1.0/subscriptions` -> 201 with a minted id + echoed
  `expirationDateTime` / `resource`; PATCH renew echoes the new
  expiration; DELETE 204. Only driven in
  `PushMode::GraphSubscriptions`. Supported collections are `messages`,
  `events`, `contacts`, and `mailFolders/{folder}/messages` under `me`
  or `users/{user}`. The folder also accepts the
  `mailFolders('inbox')/messages` spelling. User and folder path
  segments accept percent encoding. A folder alias binds to the
  resolved mailbox at registration. Unknown users or folders return
  404 and unsupported resources return 400. Public-folder
  registrations are retained for the exclusion log.
- `changeType` accepts a comma-separated list of `created`, `updated`
  and `deleted` (all three when omitted). Each committed account
  transition sends one POST per matching subscription with every
  matching item in transition order. Presence at both ends of the
  subscribed collection is `updated`; presence only after is
  `created`, and presence only before is `deleted`. A move can
  therefore be an update account-wide, a deletion in its source
  folder and a creation in its destination folder. Draft replacement
  retains its Graph item ID. Event and contact notifications use
  their respective `resourceData.@odata.type`. CalDAV unlisting sends
  `deleted` for the events that become hidden. Edits to retained
  events while the calendar is unlisted are silent. Restoring the
  collection sends `created` for its retained events. Per-calendar
  delta links resume from stored event history on restoration.

## Constants worth knowing

- `BATCH_SIZE = 50` (messages per page on initial sync).
- `CONCURRENCY_LIMIT = 3` (per mailbox).
- Folder pagination `$top = 250`.
- Reactions GUID: `{41F28F13-83F4-4114-A584-EEDB5A6B0BFF}` (see the
  message-reactions section).
- Reaction `$batch` chunk size: ~20 messages per batch.

## OneDrive attachment hosting (`src/graph/drive.rs`)

The client hosts an over-limit attachment in the signed-in user's
OneDrive and sends a link. It
always uses the primary `/me` client, even for a shared mailbox.

- `POST /v1.0/{me | users/{u}}/drive/root:/{path}:/createUploadSession`
  (bearer) opens a session for `{path}` (the client sends
  `Attachments/{name}`, with `%`, `#`, `?` percent-encoded). Only
  `@microsoft.graph.conflictBehavior: "rename"` (what the client sends) is
  modelled; any other value, or none, is 400. 200
  `{ uploadUrl, expirationDateTime, nextExpectedRanges: ["0-"] }`. The
  expiry is a constant; nothing expires a session.
- `uploadUrl` is `{listener base}/upload/onedrive/upload-N`, built from
  the listener's bound address (`cloud::MountBase`), never the request
  `Host`: the client admits a plain-http upload URL only on its configured
  Graph origin. The session routes sit OUTSIDE the bearer layer (the
  URL is the credential, and the client sends no token there) but inside
  the request tap.
- `PUT {uploadUrl}` with `Content-Range: bytes a-b/total`: 202
  `{ nextExpectedRanges: ["N-"] }` until the last byte, then 201 with the
  driveItem `{ id: "driveitem-N", name, size, file: { mimeType } }`.
  The byte rule (shared with Google Drive) is in `src/cloud.rs`: the
  total is pinned by the first chunk; a gap is 416; overlap bytes must
  repeat what was received (else 416) and only the tail is appended; a
  window is acknowledged at most up to its own end, so a replayed
  chunk gets the answer it earned; a replay of the final window returns
  the same item, never a second one. A malformed range or a body whose
  length disagrees is 400; an unknown session 404. Chunk bodies up to
  64 MiB are accepted (the client sends 5 MiB). `conflictBehavior: rename`
  resolves at commit: a name the account's drive already holds becomes
  `stem 1.ext`, `stem 2.ext`, ...
- `DELETE {uploadUrl}` cancels a live session (204). A committed or
  unknown session is 404 and its file stays.
- `POST /v1.0/{me | users/{u}}/drive/items/{id}/createLink` (bearer)
  `{ type: view | edit | embed, scope: anonymous | organization | users }`
  -> 201 for a new link, 200 for a repeated one,
  `{ id, roles, link: { type, scope, webUrl } }`. An item the account
  does not own is 404 `itemNotFound`.

Uploads are process-volatile (`SharedHandles::cloud`), visible on
`GET /test/cloud/files`, and cleared by `POST /test/fixture/reset`,
whose id counters never rewind (see `reference/orchestration.md`).

## `translateExchangeIds` (`src/graph/exchange_ids.rs`)

`POST /v1.0/{me | users/{u}}/translateExchangeIds`
`{ inputIds, sourceIdType, targetIdType }`, driven by the client before an
EWS move between a public folder and a mailbox
(`account/public_write.rs`) and before an EWS streaming `Subscribe` on
mailbox folders (`account/push/ews.rs`).

- Only `restId` -> `ewsId` and `ewsId` -> `restId` are modelled; any
  other pair is 400. More than 1000 inputs is 400.
- The mock's EWS id of a mailbox record is `ews.` + the lowercase hex of
  its REST id: a pure function, always free of whitespace and control
  characters (the client refuses a translated id holding either). It is
  untyped - EWS types a handle by position, so a message and a mailbox
  may share a REST id. Authored message and mailbox ids are non-empty. A
  public-folder id may never start `ews.`.
- One answer per input, in input order: `{ sourceId, targetId }` when
  the id names a message or mailbox of the prefix's account, else
  `{ sourceId, errorDetails: { code: "ErrorInvalidIdMalformed",
  message } }`. Never a whole-request failure for one bad id.

The EWS side of these ids is `reference/ratatoskr-ews-surface.md`
"MoveItem across a mailbox".

## Module layout

EWS + Autodiscover (public folders, EWS-streaming push) is its own
listener (`src/ews/`, `--ews-port`), not under `src/graph/` - it's a
separate SOAP wire paradigm. See `reference/ratatoskr-ews-surface.md`.

`src/graph/` keeps one sibling file per resource family (`mail.rs`,
`calendar.rs`, `contacts.rs`, `label_sync.rs`, `group_sync.rs`,
`profile.rs`, `directory.rs`, `settings.rs`, `drive.rs`, `exchange_ids.rs`) with OData
plumbing in `odata.rs`; a new family is a new file merged in
`graph::router`.
