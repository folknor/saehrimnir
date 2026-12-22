# Google Calendar

Point the client at
`http://127.0.0.1:<GCAL>/calendar/v3` with the port from the readiness
file (`--gcal-port`). A recognized bearer token selects the account. Otherwise
requests use the primary account unless `[oauth] enforce = true` requires a valid
[bearer token](oauth.md). Calendar errors carry `error.code`,
`error.message` and `error.errors[0].reason`. Malformed query parameters
such as `maxResults=abc` can return a bare 400 before Calendar handles
the request.

## Discover calendars

`GET /calendar/v3/users/me/calendarList` returns all listed calendars
in `items[]` with an account-wide `etag`. Each entry has `id`, `summary`,
`accessRole` and `timeZone` (fixture `time_zone`, default `UTC`).
`backgroundColor` appears when set and `primary: true` marks the default.
Use the returned id in `/calendar/v3/calendars/{id}/events`. There is
no special `primary` alias. See the
[calendar and event fixture fields](../fixture-format.md#calendars-and-events-optional).

## List events

Choose a request according to what the client needs to cache. These
examples use a calendar whose fixture id is `work`.

| Goal | GET under `/calendar/v3/calendars/work/` | Sync token on last page |
|---|---|---|
| Sync events and series masters | `events?maxResults=250` | Yes |
| Display individual occurrences in June | `events?singleEvents=true&orderBy=startTime&timeMin=2026-06-01T00:00:00Z&timeMax=2026-07-01T00:00:00Z` | No |
| Search for a meeting | `events?singleEvents=true&q=planning` | No |

Read `items[]`. The envelope's `summary` is the calendar id. Follow
`nextPageToken` by repeating the request with `pageToken`. `maxResults`
defaults to 250 and is clamped to 1 through 2500. A page token is a
`p.<offset>` into the current matches. An unparseable token restarts
at zero. An offset beyond the result gives 400 `badRequest`. Keep
the data stable while paging.

- The default order is by id. `orderBy=startTime` uses start then id.
  For a master, the sort key uses the series start even when a later
  occurrence matched the window. An unexpanded floating start sorts by
  its written clock as if UTC. Expanded recurring instances sort by
  their effective start in the calendar zone.
- A matching event ends after `timeMin` and starts before `timeMax`.
  Omit either bound to leave it open. Use RFC 3339 with an offset
  (encode `+` as `%2B`). Fractions on bounds are ignored. Malformed
  bounds or `timeMax <= timeMin` return 400 `badRequest`. All-day dates
  run from midnight to midnight in the calendar's zone.
- `singleEvents=true` expands recurring events. Otherwise a series
  appears once when any non-excluded occurrence overlaps. Use expansion
  to see [individual edits and cancellations](#recurrence-instances).
- Ordinary lists hide events with `status: "cancelled"` unless you
  include `showDeleted=true`. Expansion uses each occurrence's effective
  status. A retained cancelled event still has a full representation.

## Incremental sync

1. List without `singleEvents=true` or `q`. Save `nextSyncToken` from
   the final page. Even a time-limited master list issues a token,
   but the following delta covers the entire calendar.
2. Repeat the GET with `syncToken` set to the saved token. The response
   contains all net changes in one `items` array and a new `nextSyncToken`.
   Paging, range, sorting and `showDeleted` options do not filter a delta.
   Combining `syncToken` with `singleEvents=true` or any `q` (even `q=`)
   returns 400 `badRequest`.
3. Store created and updated events, including full cancelled events.
   Remove deleted or moved-out events identified by a short tombstone
   such as `{"kind":"calendar#event","id":"meeting","status":"cancelled"}`.
   An instance edit changes the master ETag. Refresh expanded views
   separately to see the edited occurrence.
4. Save the returned token even when `items` is empty. Tokens track
   account state, so changes elsewhere may advance the token. Polling
   with the current token returns `items: []` and the same token.
   On 410 `fullSyncRequired` (unknown or evicted token), restart with
   a full list.

When a CalDAV DELETE unlists the calendar, its event list, item
and occurrence URLs return 404 `notFound`. A move requires a
listed source and destination. CalDAV MKCALENDAR restores the
retained items. A previous list token can resume if still retained.

## Event search

The mock trims `q` and searches for a literal substring after lowercasing
both the query and the candidate fields. Absent, empty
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

## Read and write one event

Use `/calendar/v3/calendars/{id}/events` as the collection URL.

| Request | Result |
|---|---|
| `GET .../events/{eid}` | One event or instance, including a retained cancellation |
| `POST .../events` | 200 with the created event and server-assigned `mock-event-<n>` id |
| `PATCH .../events/{eid}` | 200 with the updated event or instance |
| `DELETE .../events/{eid}` | 204 with no body |
| `POST .../events/{eid}/move?destination={otherId}` | 200 with the moved event |

A missing calendar, event in another calendar or resource outside the
account gives 404 `notFound`. Changes are shared with Graph, CalDAV and
JMAP. Create and PATCH take JSON objects up to 1 MiB (400 if larger). For example, POST
this to create a weekly meeting that stays at 09:00 across a DST change.

```json
{
  "summary": "Planning",
  "start": {"dateTime": "2026-03-23T09:00:00", "timeZone": "Europe/Oslo"},
  "end": {"dateTime": "2026-03-23T09:30:00", "timeZone": "Europe/Oslo"},
  "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=3"]
}
```

### Event fields

- Reads include `kind: "calendar#event"`, `id`, `iCalUID` in the form
  `{id}@saehrimnir.test`, `etag`, `summary` (default empty), `status`,
  `start` and `end`. Create assigns the id even if the body supplies one.
  Unknown properties are ignored. Do not rely on a successful write to
  validate a field outside this list.
- `description` and `location` are optional strings. PATCH with `null`
  clears them. A non-string value also clears them, while a non-string
  `summary` is ignored.
- `status` accepts `confirmed` (default), `tentative` or `cancelled`.
  `transparency` accepts `opaque` or `transparent`. `visibility` accepts
  `public`, `private`, `confidential` or `default`. On a master, `null`
  clears these settings. Unset transparency and visibility are omitted,
  as is `default` visibility.
- `organizer` and each `attendees` entry take `email` and optional
  `displayName`. Attendees can have `optional` or `resource` flags and
  `responseStatus` (`needsAction`, `accepted`, `declined`, `tentative`).
  Missing or unknown responses default to `needsAction`. A delegated
  attendee also reads as `needsAction`.
  An attending organizer appears with `organizer: true`.
- Send `attendees` as an array. PATCH replaces the mailbox attendee list,
  so send `[]` to clear it or omit the field to keep it. On a master,
  `"organizer": null` clears a mailbox organizer. The server rejects the
  whole write with 400 `invalid` if `attendees` is not an array or if any
  attendee or organizer lacks a valid email address.
  URI-only participants are hidden on read and survive a mailbox
  attendee edit. Echoing visible fields preserves richer
  metadata for the same participants.

To test partial writes, enable these independent
[server quirks](../fixture-format.md#server-quirks) under `[quirks.gcal]`.

- `skip_invalid_attendees = true` skips entries without a valid email.
  Valid entries keep their order and responses. If every entry is
  skipped, the supplied array clears the mailbox attendees.
- `ignore_non_array_attendees = true` treats a non-array `attendees`
  (including `null`) as omitted. A new event has no attendees. PATCH
  keeps the current list and an instance still inherits later changes
  to the series when it did so before the write.
- `drop_invalid_organizer = true` treats an organizer without a valid
  email like `null`. POST omits it and PATCH clears a mailbox organizer.
  Instance PATCH still rejects any `organizer`.

### Dates and times

Create requires both `start` and `end`. Use `{"date":"2026-06-01"}` on
both sides for all-day dates, with an exclusive end date. For timed
events, use `dateTime` with an RFC 3339 offset or supply an IANA
`timeZone` for a local clock reading. An explicit offset determines the
instant. Any supplied zone must still be a known IANA name or the write
returns 400. Fractions are preserved.

The response shows UTC instants and the start's zone on both endpoints
(default `UTC`). An end in another zone resolves to its own instant.
For an offsetless start in a DST gap, the mock preserves the written
clock for later occurrences.

PATCH replaces each supplied endpoint. Mixing timed and all-day values
or sending a malformed endpoint returns 400. A named start replaces the
zone. An offset alone keeps the old zone. An omitted end keeps the old
end unless a duration from another protocol moves with the start.
Writing an end replaces that duration.

On create or when changing either endpoint, the resulting end must
be at or after the start for timed events and on a later date for
all-day events. The mock compares timed values after resolving offsets
and time zones. An invalid interval returns 400 `invalid` and leaves
the calendar unchanged.

Two switches under `[quirks.gcal]` relax these comparisons on POST and
PATCH, including [edits to one occurrence](#edit-a-single-occurrence).
Set `allow_reversed_spans = true` to accept an end before the start,
timed or all-day. Set `allow_zero_day_events = true` to accept the same
all-day date at both ends. Endpoint parsing, matching value kinds and
recurrence checks still apply.

GET returns the stored endpoints. A reversed series master generates
zero-duration occurrences. An explicit end on one occurrence keeps its
value, even across later changes to the series title. The usual window
tests still apply, so a reversed event can appear in a wide window and
disappear when `timeMin` reaches its end.

### Move between calendars

Percent-encode the destination id in the query. Missing or empty
`destination` gives 400 `required`. A move preserves the id and
organizer. It appears as a removal in the source and an addition in
the destination. A same-calendar move still runs the Lua hook and
permission checks but makes no change. A foreign organizer (including
a URI-only organizer) gives 403 `cannotChangeOrganizer` even for a
same-calendar move. An event with no organizer belongs to the account.

### Calendar permissions

`accessRole` comes from the fixture's `access_role`, defaulting to
`owner`. A CalDAV MKCALENDAR creates an owner calendar. Owners and
writers can change events. On `reader` and `freeBusyReader` calendars,
writes return 403 `requiredAccessLevel`. A move needs write access at
both ends. The mock checks placement, then permission, then the
version. All roles can read full events.

### Event ETag and If-Match

The `etag` is a quoted strong validator shared with CalDAV. A write
to the event through any protocol changes it. Other events do not
affect it. Send the quoted value in `If-Match` on PATCH or DELETE.
A bare `*` matches an existing event. A quoted tag must match the
current value. Weak tags, a quoted `"*"` and members with trailing
junk never match. Multiple field lines form one list. Bytes outside
visible ASCII invalidate the field. A stale tag gives 412
`conditionNotMet`. The `move` route ignores `If-Match`.

## Recurrence lines

Supply `recurrence` as an array of iCalendar content lines, one property
per entry. A PATCH that includes it replaces the whole schedule, including
inclusions and exclusions. Omitting it retains the existing schedule.
`null` clears recurrence. Edits survive on slots the new series keeps.
Restate `recurrence` when switching between all-day and timed events
with inclusions or exclusions.

| Property | Write rules |
|---|---|
| `RRULE` | One rule. Use a DATE `UNTIL` for an all-day event and UTC `UNTIL` for a timed event. Choose either `COUNT` or `UNTIL` if bounding the rule. |
| `RDATE` | Adds instances independently of `COUNT` and `UNTIL`. RDATE alone can make a series. |
| `EXDATE` | Removes instances, including those added by RDATE. Requires a rule or an RDATE. |

For inclusions and exclusions, use `VALUE=DATE` or eight date digits
for all-day series. Timed values use `TZID` for a zone's local time.
Bare timed values and values ending in `Z` use UTC. Use whole seconds
for a recurring start, inclusions and exclusions.

The server returns 400 for unsupported lines or rules (including
sub-daily frequency, `RSCALE` and extension parts), mixed date kinds,
a TZID on a date, duplicate VALUE or TZID parameters, unknown zones,
`RDATE;VALUE=PERIOD`, or an RDATE before the start, in a DST gap or on
the second side of a fold.

On read, the rule's `UNTIL` uses the start's value kind. A stored
date cutoff on a timed event becomes the last whole second of that
local day expressed in UTC. Inclusions then exclusions follow, each
without parameters, using `YYYYMMDD` or a UTC timestamp.

## Recurrence instances

With `singleEvents=true`, each recurring event is replaced by its instances.

- An instance is listed when it ends after `timeMin` and starts before
  `timeMax` (an absent bound is open). Its id is
  `{masterId}_{YYYYMMDDTHHMMSSZ}` (UTC start), `{masterId}_{YYYYMMDD}`
  (all-day) or `{masterId}_{YYYYMMDDTHHMMSS}` (a floating series' civil
  slot). The id names the original slot. Each instance carries
  `recurringEventId`, `originalStartTime` (the slot's start in the
  master's shape, unchanged by a move), the instance's effective
  `start` / `end` and fields (an edited instance's own, see below), the
  master's `iCalUID` and `etag`, and no `recurrence`. An edited
  instance is listed at its effective time, never at its slot.
- An excluded occurrence is absent, or with `showDeleted=true` a
  cancelled stub `{id, status: "cancelled", recurringEventId,
  originalStartTime}`.
- With no `timeMax` each series yields at most 1000 instances (counted
  after the window, `showDeleted` and search filters); a bounded window is
  served whole.
- An expanded list carries no `nextSyncToken`, and `syncToken` with
  `singleEvents=true` is 400.
- Without `singleEvents` a recurring master is listed when one of its
  live occurrences overlaps the window.

These id shapes are reserved. The fixture loader and change steps
reject stored events with instance-shaped ids.

### Edit a single occurrence

Use the instance id in the usual event URL. Writes check the series
permissions and ETag. A successful edit or deletion changes that ETag
for the whole series.

- GET returns the instance or, for an excluded slot, the cancelled stub.
  A slot the series does not generate returns 404.
- DELETE adds an exclusion to the master and drops any edit at that
  slot. DELETE or PATCH on an already excluded instance returns 410
  `deleted` after permission and precondition checks. Setting
  `status: "cancelled"` by PATCH keeps a full, editable instance.
- PATCH can override `summary`, `description`, `location`, `attendees`,
  `start`, `end`, `status` and `transparency`. Unchanged inherited
  properties follow later series edits. A start-only edit keeps the
  instance's current end. The response shows the effective instance.
  A non-null `recurrence`, any `organizer` or `visibility`, or switching
  between timed and all-day returns 400.
- An instance cannot move to another calendar. Use PATCH to change
  its time. The `move` route returns 400 after the role check.

### Floating times from CalDAV

[CalDAV floating times](caldav.md#floating-times) read in the calendar
zone, or UTC by default. Floating series use civil instance ids without
`Z`. A metadata-only PATCH on a fully floating event or deleting one
occurrence keeps it floating.

A PATCH that changes timing (`start`, `end` or the schedule), or a
PATCH on an event mixing floating and zoned endpoints, first converts
the event to the calendar zone. Exclusions and edits follow the civil
slot. An instance PATCH can therefore return a new zoned instance id.
A conversion that would lose an edit or merge two excluded slots
returns 400.

## Unsupported operations

Calendar creation or editing, free/busy queries, `eventTypes`,
`attachments` and `conferenceData` are outside this listener's scope.

## Request log

Event create and patch add a row with the parsed JSON body. Event delete and
move add a row with the event id, and move includes the destination. See the
[request-log contract](../request-log.md#google-calendar) for the row shapes.

## Lua callbacks

In [Lua scenarios](../lua.md), use `on("gcal", command, fn)`. Read hooks include `calendar_list`,
`list_events`
(`req.calendar`, `req.sync_token`, `req.q`), `get_event`. Write hooks include
`create_event` (`req.calendar`), `patch_event` / `delete_event`
(`req.calendar`, `req.event`) and `move_event` (`req.calendar`,
`req.event`, `req.destination`). The mutating hooks fire after the
request is logged and before checking the target calendar or event.
For `list_events`, `req.q` is the decoded search query as supplied,
including an empty string for `?q=`. It is absent when the request omits `q`.

An override's `status` that is a quoted HTTP error code
(`status = "429"`, 400 to 599) is answered with that HTTP status and
a Google error reason (401 `authError`, 403
`forbidden`, 404 `notFound`, 409 `conflict`, 410 `fullSyncRequired`,
412 `conditionNotMet`, 429 `rateLimitExceeded`, 5xx `backendError`,
other 4xx `badRequest`); any other `status` is HTTP 400 with `status`
as the reason. For example, override `patch_event` to test a failure
after `move_event` has already succeeded.

A callback execution failure returns HTTP 500 `backendError` before
the operation runs. See [Lua callback execution failures](../fixture-format.md#lua-callback-execution-failures).
