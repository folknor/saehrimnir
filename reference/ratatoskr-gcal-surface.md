# Ratatoskr's Google Calendar client surface

What the v0 mock has to satisfy. Distilled from
`<ratatoskr>/crates/calendar/src/google.rs` on 2026-05-10.

## Connection

- Real Google Calendar host:
  `https://www.googleapis.com/calendar/v3`. Shares
  `googleapis.com` with several other Google services but the
  `/calendar/v3` prefix is what differentiates the surface. We
  host it on a dedicated listener (`--gcal-port`) so the
  eventual `RATATOSKR_TEST_GCAL_ENDPOINT` override can point at
  exactly this port.
- Bearer auth via the same Google OAuth token Gmail uses.

## Endpoints invoked

In order:

1. `GET /calendar/v3/users/me/calendarList` - first call. Reads
   each entry's `id`, `summary`, `backgroundColor`, `primary`,
   `accessRole` (one of `"owner"`, `"writer"`, `"reader"`,
   `"freeBusyReader"`; only owner / writer permit mutation).
   Source: `google.rs`. Mock: each entry also carries `timeZone`, the
   fixture `[[calendar]] time_zone` (`UTC` when unset): the zone whose
   midnights place an all-day date on this listener's range reads, as
   Google reads all-day dates in the calendar's zone.

2. `GET /calendar/v3/calendars/{id}/events` - paged events.
   Query params:
   - `maxResults=250` (default).
   - First call: `timeMin=<now-90d>` / `timeMax=<now+365d>` /
     `singleEvents=true`.
   - Subsequent calls: `syncToken=<previous>` instead of
     `timeMin`/`timeMax`.
   - All calls: optional `pageToken` for mid-list paging.
   - Event search: `singleEvents=true&orderBy=startTime&q=...` with
     `showDeleted=true` when the caller requests cancelled events
     (see "Event search" below).
   - Mock: a supplied `timeMin` / `timeMax` must be a strict RFC 3339
     date-time WITH an offset (Google requires it), else 400
     `badRequest`; an absent one is open. The sub-second part is
     ignored, as Google documents. Both present with `timeMax <=
     timeMin` is 400. `singleEvents=true` expands recurring events
     (see "Recurrence instances" below). An all-day date overlaps the
     window as the calendar zone's midnight-to-midnight (see item 1).
   Sync-token recovery: `google.rs` matches on `"410"`
   or `"sync token"` (case-insensitive) substrings, returns an
   empty result + `new_sync_token: None` so the caller drops
   the saved token and re-bootstraps.

3. `POST /calendar/v3/calendars/{id}/events` - create. Echoes
   the created event in the 200 response. `start` / `end`
   `dateTime` is a strict RFC 3339 date-time; per the Calendar v3
   contract an offset is required unless `timeZone` names the zone.
   So an offset wins, else the reading is placed in the IANA
   `timeZone` (bundled tzdb). No offset and no zone, a `timeZone`
   that is not a string or not a known IANA id (checked even when
   the offset wins), or a non-RFC 3339 shape: 400. The fraction is
   kept. The start's `timeZone` is stored as the event's zone (UTC
   as none) and read back on both halves' `timeZone` - the zone
   Google expands a recurrence in, so a weekly 09:00 Oslo series
   keeps 09:00 across DST - while `dateTime` stays the absolute UTC
   instant. An event keeps ONE zone, the start's; an `end` naming
   another zone resolves to its own instant. An offsetless start that
   falls in a DST gap of its zone is stored at the resolved instant
   with the written clock kept as the series anchor, so later
   occurrences repeat the written clock.
4. `PATCH /calendar/v3/calendars/{id}/events/{eid}` - update. Each
   supplied `start` / `end` half replaces its side under the same
   rules (an absent half keeps the stored one); a malformed half, or
   halves mixing timed and all-day, is 400. A supplied `start` that
   names a `timeZone` replaces the stored zone (`UTC` as none); one
   spelled with only an offset keeps it. Google ends are instants: an
   `end` replaces a duration another protocol wrote, and a start moved
   alone carries that duration along.
5. `DELETE /calendar/v3/calendars/{id}/events/{eid}` - 204 / no
   body.
6. `POST /calendar/v3/calendars/{id}/events/{eid}/move?destination=<cal>`
   with body `{}` - Google `events.move`. The client issues it when an
   update names a different calendar, then PATCHes the event at the
   destination under the SAME event id, so the mock keeps the id and
   answers 200 with the moved event. `destination` is a query value
   and is percent-decoded. One `event_updated` transition: the change
   log reads a cross-calendar move as an update account-wide and as a
   tombstone in the source plus a create in the destination for the
   per-calendar walks (this listener's sync tokens, Graph
   `calendarView/delta`). A same-calendar move answers the event and
   records no change-log transition (it is still request-logged and
   its Lua hook still fires). Missing `destination` is 400 `required`; an event
   not in the source calendar, or a destination that is not a calendar
   of the account, is 404. Google lets only the organizer move an
   event and hands it to the destination calendar's owner; every
   calendar here belongs to one account principal, so the organizer is
   kept, and an event whose explicit organizer is someone other than
   the account (an attendee copy) is 403 `cannotChangeOrganizer`,
   same-calendar moves included. An event with no organizer is the
   account's own.

PATCH, DELETE and `move` check the event's placement - account,
calendar and id together - under the same write guard that commits,
so a request addressed to the calendar an event has just left 404s
rather than landing on it.

### accessRole

`calendarList` serves each calendar's fixture `access_role`
(`[[calendar]] access_role`, owner by default; a CalDAV MKCALENDAR
creates an owner calendar). The client derives its write capability
from it (owner and writer write). The mock enforces the same rule:
create, PATCH and DELETE on a `reader` or `freeBusyReader` calendar
are 403 `requiredAccessLevel`, and `move` needs write access at both
ends. The role is checked under the write guard, after placement and
before the version check below. The same role is projected and
enforced by every calendar listener (Graph `canEdit`, the CalDAV
privilege set, JMAP `myRights`), all through
`CalendarRole::can_write_events`. Reads are not gated by role: it
simulates write capability, not free/busy isolation.

### Event etag and If-Match

Each event's `etag` is a quoted strong validator: the DAV record
tag (`Fixture::dav_record_tag`), which moves on every transition that
touches the event through any protocol, never returns to an earlier
value, and does not move when another event changes. The client hands it
back as `If-Match` on PATCH (field updates and the RSVP attendee
PATCH) and DELETE. Both honour it under RFC 9110 section 13.1.1
strong comparison: a bare `*` matches the existing event, a listed
quoted tag must equal the current one (a weak `W/` tag, a quoted
`"*"`, or a member with trailing junk never matches), and a stale tag
is 412 `conditionNotMet`. Several field lines form one list; a line
that is not visible ASCII voids the whole field. The client refuses to
send a version with a move, so `move` reads none.

### Recurrence lines

`recurrence` entries are iCalendar content lines. On write, `RRULE`
is stored as written after RFC 5545 checks against the start's kind:
an all-day start takes a DATE `UNTIL`, a timed one a UTC `UNTIL`, and
`COUNT` with `UNTIL` is refused. `EXDATE` and `RDATE` lines are read
with their parameters: `TZID=<zone>` is that zone's wall clock,
`VALUE=DATE` or a bare eight-digit value is a date, `Z` is UTC, and a
bare timed value is read as UTC digits. An `RDATE` is an extra
instance (the series is the start, the rule's instances and every
RDATE; `COUNT` and `UNTIL` bound the rule alone; an RDATE-only
`recurrence` makes a series). A DATE value on a timed series, a
DATE-TIME one on an all-day series, a DATE with a TZID, a `VALUE` or
`TZID` given twice, an unknown zone, an `RDATE;VALUE=PERIOD`, an RDATE
before the start, in a gap of its zone or on a fold's second side, an
`EXDATE` with no RRULE or RDATE, an entry that is not exactly one
well-formed content line, or any other property is 400, never dropped.
A PATCH `recurrence` replaces the rule, inclusions and exclusions
together (null clears all three; edits on surviving instances carry),
and a timed / all-day flip must restate it when either list is
non-empty.

On read the RRULE `UNTIL` is lowered to the start's kind (a stored
DATE bound beside a timed start becomes the last second of that local
day in UTC). Inclusions then exclusions follow the rule, served
parameter-less - a bare `YYYYMMDD` for an all-day series, else UTC -
because the client reads recurrence lines by the literal `EXDATE:` /
`RDATE:` prefix and drops a parameterised line, and it writes the same
parameter-less form. CalDAV serves the RFC forms instead.
`singleEvents=true` lists RDATE instances under ordinary instance ids
(`{id}_{YYYYMMDDTHHMMSSZ}`), which GET, PATCH and DELETE address as
any other instance.

A stored fractional second is printed on a timed `dateTime`.

## Lua callbacks

`on("gcal", <command>, fn)` hooks: `calendar_list`, `list_events`
(`req.calendar`, `req.sync_token`, `req.q`), `get_event`, and the mutating
verbs `create_event` (`req.calendar`), `patch_event` / `delete_event`
(`req.calendar`, `req.event`) and `move_event` (`req.calendar`,
`req.event`, `req.destination`). The mutating hooks fire after the
request is logged and before any fixture lock or placement check.
For `list_events`, `req.q` is the decoded search query as supplied,
including an empty string for `?q=`. It is absent when the request omits `q`.

An override's `status` that is a quoted HTTP error code
(`status = "429"`, 400 to 599) is answered with that HTTP status and
the Google reason real Calendar sends for it (401 `authError`, 403
`forbidden`, 404 `notFound`, 409 `conflict`, 410 `fullSyncRequired`,
412 `conditionNotMet`, 429 `rateLimitExceeded`, 5xx `backendError`,
other 4xx `badRequest`); any other `status` is HTTP 400 with `status`
as the reason. That is how a script stages the rate-limit and auth
failures the client must recover from on the PATCH leg after a committed
move.

A callback execution failure returns HTTP 500 `backendError` before
the operation runs. See [Lua callback execution failures](fixture-format.md#lua-callback-execution-failures).

## Event JSON shape

Per `google.rs` (`GoogleCalendarEvent` deserialiser):

```
{
  "id": "<remote id>",
  "iCalUID": "<uid>",
  "etag": "<etag>",
  "status": "confirmed" | "cancelled" | ...,
  "summary": "<title>",
  "description": "<body>",
  "location": "<plain string>",
  "start": { "dateTime": "<rfc3339>", "timeZone": "..." }
        | { "date": "<yyyy-mm-dd>" },
  "end":   <same shape>,
  "organizer": { "email": "...", "displayName": "..." },
  "attendees": [<mailbox participants with displayName, responseStatus and optional role flags>],
  "htmlLink": "<url?>",
  "recurrence": ["RRULE:..."],
  "visibility": "default" | "public" | "private" | "confidential",
  "transparency": "opaque" | "transparent"
}
```

ratatoskr's projection drops a lot of these (recurrence is
flattened to the first `RRULE:` line; transparency maps to a
busy/free string). The mock omits anything ratatoskr doesn't
read.

## Sync-token contract

- Token unknown (evicted from the change log - the seed too, once
  anything has been evicted) and not the current `state` →
  HTTP 410 with `error.errors[0].reason = "fullSyncRequired"`.
  ratatoskr's recovery branch matches on the substring
  `"sync token"` (case-insensitive) and the `"410"` substring.
- Token equals current `state` → empty `items[]`, same token
  echoed as `nextSyncToken`.
- No token → event list, paged via `nextPageToken`. The terminating
  page carries `nextSyncToken` for an unexpanded list without `q`.
  Mid-pages never emit `nextSyncToken` (ratatoskr would persist it
  before reading the next page).

## Event search

The mock treats `q` as a literal substring after trimming whitespace
and lowercasing both the query and the candidate fields. Absent, empty
and whitespace-only queries match all text. The substring must occur
within one field: `summary`, `description`, `location`, or an
organizer or attendee email address or display name.

An expanded search matches each instance's effective fields, including
edits. With `showDeleted=true`, an excluded instance matches its
master's text and is served as a stub. A retained cancelled instance
matches its own effective text and is served whole. Without expansion, the
search matches the master text. The range bounds still apply and
pagination walks the sorted set of matches.

Combining `q` with `syncToken` is 400 `badRequest`, even for
`q=`. A search page carries no `nextSyncToken`.

## Tombstones

A live event can carry `confirmed`, `tentative` or `cancelled`.
Create and PATCH accept these status values. Ordinary lists hide
live cancelled rows unless `showDeleted=true`; instance expansion
checks the effective occurrence status. GET and incremental sync
serve the full cancelled row. `transparency` and `visibility` project
the shared availability and privacy. A PATCH of an occurrence can
assign its status and transparency. Visibility is series-wide.

Google's roster contains only mailbox addresses. Reads omit URI-only
organizers and attendees. A mailbox roster PATCH carries URI-only
participants and retains richer same-row metadata when the visible
fields are echoed. The move check treats a URI-only organizer as
foreign to the account.

Event deletes surface as `{ "id": "...", "status": "cancelled" }`
in the events list. ratatoskr's `google.rs` branch routes
`status == "cancelled"` to `deleted_remote_ids`. A `syncToken`
list walks the calendar's change-log presence (the same ledger
Graph / CalDAV / JMAP writes feed): an event that left the calendar
since the token - deleted, or moved to another calendar - comes back
as that stub, and an event that arrived or changed comes back whole.
A list without a token returns live events and, for an expanded list
with `showDeleted=true`, cancelled recurrence instances.

## Recurrence instances (`singleEvents=true`)

The client's range read is `singleEvents=true&showDeleted=true&orderBy=
startTime&timeMin&timeMax`. With `singleEvents=true` every recurring
event is replaced by its instances, generated by the shared expander
in `src/recurrence.rs` (its module docs hold the RFC 5545 rules: wall
clock kept in the event's zone across DST, invalid dates skipped,
DTSTART always the first instance, COUNT over distinct starts, EXDATE
after COUNT, exact span per instance):

- An instance is listed when it ends after `timeMin` and starts before
  `timeMax` (an absent bound is open). Its id is
  `{masterId}_{YYYYMMDDTHHMMSSZ}` (UTC start), `{masterId}_{YYYYMMDD}`
  (all-day) or `{masterId}_{YYYYMMDDTHHMMSS}` (a floating series' civil
  slot), Google's convention, naming the generated SLOT; it carries
  `recurringEventId`, `originalStartTime` (the slot's start in the
  master's shape, unchanged by a move), the instance's effective
  `start` / `end` and fields (an edited instance's own, see below), the
  master's `iCalUID` and `etag`, and no `recurrence`. An edited
  instance is listed at its effective time, never at its slot.
- An excluded occurrence is absent, or with `showDeleted=true` a
  cancelled stub `{id, status: "cancelled", recurringEventId,
  originalStartTime}`, the deletion notice the client reads.
- With no `timeMax` each series yields at most 1000 instances (counted
  after the window, `showDeleted` and search filters); a bounded window is
  served whole.
- An expanded list carries no `nextSyncToken`, and `syncToken` with
  `singleEvents=true` is 400: the change log records masters, so a
  master-only delta would hand out ids a client holding instance ids
  could not reconcile. The client never sends a `syncToken` to this listener.
- Without `singleEvents` a recurring master is listed when one of its
  live occurrences overlaps the window.

The instance id shape is reserved: a stored event may not carry an id
that splits as `{x}_{stamp}`. Lookup routes such an id only through
the series, so a stale instance id never reaches a stored record; a
fixture event holding one is refused at load and by the change script
(the 500 on list and lookup is a second line of defence).

- `GET .../events/{instanceId}` serves the instance; an excluded one
  the cancelled stub. A stamp the series does not generate is 404.
- `DELETE .../events/{instanceId}` cancels it, dropping any edit of
  it: an exclusion on the master (one `event_updated` on the master;
  `If-Match` and the role are the master's). A second DELETE is 410
  `deleted`.
- `PATCH .../events/{instanceId}` edits that instance alone (an
  exception), after the role and the master's `If-Match`: the
  properties the body names (`summary`, `description`, `location`,
  `attendees`, `start`, `end`, `status`, `transparency`) are recorded on the instance's slot and
  every other one keeps following the series, including later series
  edits. A `start` without an `end` keeps the instance's end. A
  non-null `recurrence`, an `organizer`, or times of the other kind
  (timed vs all-day) are 400; a PATCH of a cancelled instance is 410.
  The answer, an instance GET and the `singleEvents` rows serve the
  same instance. The edit is one `event_updated` on the master and
  moves its `etag`. The rules are shared with Graph, CalDAV and JMAP
  (`src/recurrence/overrides.rs`).
- `move` of an instance to another calendar is 400 after the role
  check: an instance cannot leave its series (a time move is a PATCH).

Every write leaves a recurring series on a whole-second start with
whole-second exclusions (400 otherwise), so instance ids and EXDATEs
compare exactly; a PATCH flipping a series between timed and all-day
must restate `recurrence` when it has exclusions; an RRULE the
expander does not model (a sub-daily `FREQ`, `RSCALE`, an extension
part, RFC 5545 MUST-NOT combinations) is 400.

Floating events (only CalDAV writes one; see the CalDAV surface,
"Floating times") read as they do in the calendar's zone (item 1's
`time_zone`, else UTC): list, GET, window membership and instance
rows alike. A floating series' instance ids keep its civil slot,
`{id}_{YYYYMMDDTHHMMSS}` (no `Z`), the same whatever the calendar
zone. A metadata patch or an instance DELETE keeps the event
floating; a write touching timing (`start`, `end`, `recurrence`, or
an instance's `start` / `end`), and any write to an event mixing a
floating and a zoned endpoint, first commits the event as it reads in
the calendar zone (`src/recurrence/floating.rs`), re-keying exclusions
and edits by their civil slot; an instance write then answers with
the zoned instance id. It is 400 rather than losing an edit or
exclusion (two landing on one zoned slot, an edit's slot gone, or the
addressed instance landing on another one's edit).

## What v0 doesn't surface

- Edited instances in the unexpanded (no `singleEvents`) list: it
  serves masters only, so an edit shows there only as the master's
  `etag` moving. The client reads Google calendars through
  `singleEvents=true` alone (its range read, and its `q=` event search).
- Calendar-level mutation (`POST /calendarList`, etc.).
- Free/busy queries.
- `eventTypes`, `attachments`, `conferenceData`. Reserved for
  fixture-format growth.
