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
   Source: `google.rs`.

2. `GET /calendar/v3/calendars/{id}/events` - paged events.
   Query params:
   - `maxResults=250` (default).
   - First call: `timeMin=<now-90d>` / `timeMax=<now+365d>` /
     `singleEvents=true`.
   - Subsequent calls: `syncToken=<previous>` instead of
     `timeMin`/`timeMax`.
   - All calls: optional `pageToken` for mid-list paging.
   - Mock: a supplied `timeMin` / `timeMax` must be a strict RFC 3339
     date-time WITH an offset (Google requires it), else 400
     `badRequest`; an absent one is open. The sub-second part is
     ignored, as Google documents. Both present with `timeMax <=
     timeMin` is 400.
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
   instant. An event keeps ONE zone: an `end.timeZone` naming a
   different one is 400.
4. `PATCH /calendar/v3/calendars/{id}/events/{eid}` - update. Each
   supplied `start` / `end` half replaces its side under the same
   rules (an absent half keeps the stored one); a malformed half, or
   halves mixing timed and all-day, is 400. A supplied `start`
   replaces the stored zone with its own `timeZone` (absent = none,
   as on create); an `end` naming a zone must name the event's.
5. `DELETE /calendar/v3/calendars/{id}/events/{eid}` - 204 / no
   body.
6. `POST /calendar/v3/calendars/{id}/events/{eid}/move?destination=<cal>`
   with body `{}` - Google `events.move`. bifrost issues it when an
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

`calendarList` `accessRole` is `"owner"` on every calendar today:
the fixture `[[calendar]]` carries no role, so mutations are never
refused for want of one.

## Lua callbacks

`on("gcal", <command>, fn)` hooks: `calendar_list`, `list_events`
(`req.calendar`, `req.sync_token`), `get_event`, and the mutating
verbs `create_event` (`req.calendar`), `patch_event` / `delete_event`
(`req.calendar`, `req.event`) and `move_event` (`req.calendar`,
`req.event`, `req.destination`). The mutating hooks fire after the
request is logged and before any fixture lock or placement check.
An override's `status` that is a quoted HTTP error code
(`status = "429"`, 400 to 599) is answered with that HTTP status and
the Google reason real Calendar sends for it (401 `authError`, 403
`forbidden`, 404 `notFound`, 409 `conflict`, 410 `fullSyncRequired`,
412 `conditionNotMet`, 429 `rateLimitExceeded`, 5xx `backendError`,
other 4xx `badRequest`); any other `status` is HTTP 400 with `status`
as the reason. That is how a script stages the rate-limit and auth
failures bifrost must recover from on the PATCH leg after a committed
move.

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
  "attendees": [<opaque values; pass-through>],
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
- No token → full event list, paged via `nextPageToken`,
  terminating page carries `nextSyncToken`. Mid-pages must NOT
  emit `nextSyncToken` (ratatoskr would persist it before
  reading the next page).

## Tombstones

Event deletes surface as `{ "id": "...", "status": "cancelled" }`
in the events list. ratatoskr's `google.rs` branch routes
`status == "cancelled"` to `deleted_remote_ids`. A `syncToken`
list walks the calendar's change-log presence (the same ledger
Graph / CalDAV / JMAP writes feed): an event that left the calendar
since the token - deleted, or moved to another calendar - comes back
as that stub, and an event that arrived or changed comes back whole.
A list without a token returns live events only.

## What v0 doesn't surface

- Recurrence-instance expansion. The mock returns master events
  even when the client passes `singleEvents=true` (ratatoskr's
  fixtures don't drive RRULE today).
- Calendar-level mutation (`POST /calendarList`, etc.).
- Free/busy queries.
- `eventTypes`, `attachments`, `conferenceData`. Reserved for
  fixture-format growth.
