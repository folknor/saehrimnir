# CalDAV

Point the client at `http://127.0.0.1:<CALDAV>/` using the `CALDAV`
port from the readiness file (`--caldav-port`). The listener shares
[calendars and events](../fixture-format.md#calendars-and-events-optional)
with Graph, [Google Calendar](gcal.md) and JMAP.

1. [Discover the principal and calendar home](#discovery-flow), then
   list calendars and their supported reports.
2. Use [collection synchronization](#collection-synchronization) to
   maintain a complete cache, or [calendar-query](#calendar-query)
   to select events by time and text.
3. Keep the href and ETag for each resource. A recurring series and
   its edited instances share one href. [Write the full resource](#mutations)
   with `If-Match` to avoid overwriting a concurrent change.

## Wire shape at a glance

| Verb       | Path                                            | Purpose |
|------------|-------------------------------------------------|---------|
| `PROPFIND` | `/`                                             | Discover principal (`current-user-principal`). |
| `PROPFIND` | `/.well-known/caldav`                           | Same as `/` (RFC 6764 fallback hint). |
| `PROPFIND` | `/principals/{user}/`                           | Discover `calendar-home-set`. |
| `PROPFIND` | `/calendars/{user}/` (Depth=1)                  | List calendar collections (displayname, ctag, color, privilege-set). |
| `PROPFIND` | `/calendars/{user}/{cal}/` (Depth=0)            | Calendar-level CTag (CalendarServer extension) and RFC 6578 `sync-token`. |
| `PROPFIND` | `/calendars/{user}/{cal}/` (Depth=1)            | List event resources (getetag, getcontenttype). |
| `REPORT`   | `/calendars/{user}/{cal}/`                      | `calendar-multiget` (fetch by hrefs), `calendar-query` (time-range and property text filters), or `sync-collection` (RFC 6578 delta). |
| `PROPFIND` | Event URL | Read event properties, including `getetag`. |
| `GET`      | `/calendars/{user}/{cal}/{event}.ics`           | Single iCalendar body + ETag. |
| `PUT`      | `/calendars/{user}/{cal}/{event}.ics`           | Create/update; honours `If-Match` / `If-None-Match: *`; 409 when the id is live at another resource. |
| `DELETE`   | `/calendars/{user}/{cal}/{event}.ics`           | Remove; honours `If-Match`. |
| `DELETE`   | `/calendars/{user}/{cal}/`                      | Unlist the calendar collection (its events stay; `MKCALENDAR` restores it). |
| `MOVE`     | `/calendars/{user}/{cal}/{event}.ics`           | Relocate the event to another calendar of the same principal (see "Mutations"). |
| `MKCALENDAR` | `/calendars/{user}/{cal}/`                    | Create a calendar collection; 405 when it exists. |
| `POST`     | `/calendars/{user}/outbox/`                     | Capture an explicit iTIP REPLY while `[caldav] scheduling` is on. |
| `OPTIONS`  | `/calendars/{user}/outbox/`                     | When scheduling is on, advertises `Allow: POST, OPTIONS`; other verbs there receive 405. |
| `OPTIONS` | Other paths | Advertise `DAV: 1, calendar-access` and `Allow`. |
| `POST` | Outside the active outbox | 404. |
| other      | any                                             | `405 Method Not Allowed` with `Allow`. |

Use the fixture ids of `[[account]]`, `[[calendar]]` and `[[event]]`
for `{user}`, `{cal}` and `{event}`. All must be nonempty and cannot
be `.` or `..`. A calendar under the wrong principal and an unknown
principal both give 404.

Generated hrefs percent-encode each path segment before XML escaping.
An encoded slash stays inside the id. Malformed escapes, invalid UTF-8
and empty segments are refused. A collection path may end in one slash.
An event path cannot. A final `.ics` is stripped once. Use the returned
href for ids that themselves end in `.ics`.

## Discovery flow

The server accepts any credentials by default. With `[oauth] enforce = true`,
a valid [bearer token](oauth.md) is required. Authentication failures
have an empty body and a `WWW-Authenticate` challenge. Credentials select
the principal during discovery. For explicit resource URLs the account
in the path determines the scope.

Bodies over 2 MiB return 413. Send XML and iCalendar as UTF-8.
The examples use `D` for `DAV:`, `C` for `urn:ietf:params:xml:ns:caldav`,
`CS` for `http://calendarserver.org/ns/` and `IC` for `http://apple.com/ns/ical/`.

PROPFIND uses namespace-qualified properties directly under
`DAV:prop`. A malformed body or conflicting selector returns 400.
An empty body and `DAV:allprop` return the resource's available base DAV
properties. Use `DAV:include` with allprop to request additional
properties, or `DAV:propname` for the names of all available properties.
Explicitly requested unavailable properties appear in a 404 propstat.
Depth defaults to 0. `Depth: 1` and `Depth: infinity` both list one
level of members. Request extension properties, `sync-token`,
`current-user-privilege-set` and `supported-report-set` explicitly.
`allprop` alone omits them.

1. Send PROPFIND to `/` or `/.well-known/caldav` with this body.

   ```xml
   <propfind xmlns="DAV:"><prop><current-user-principal/></prop></propfind>
   ```

   The mock returns `207 Multi-Status` with `current-user-principal`
   resolving to `/principals/{user}/`. `principal-URL` works too. The fallback path
   returns the same multistatus directly. A recognized bearer token or a
   Basic username matching an account id selects the discovered
   principal. Otherwise discovery uses
   the primary account. An explicit principal URL resolves the account
   named in its path.

2. Send PROPFIND with `Depth: 0` to `/principals/{user}/`. Request
   the calendar home and scheduling properties together.

   ```xml
   <propfind xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
     <prop>
       <C:calendar-home-set/>
       <C:calendar-user-address-set/>
       <C:schedule-outbox-URL/>
     </prop>
   </propfind>
   ```

   Returns `<C:calendar-home-set><href>/calendars/{user}/</href></C:calendar-home-set>`.
   See [Scheduling](#scheduling) for the optional properties. When requested,
   `DAV:displayname` returns the fixture account name
   for the `{user}` in the principal URL.

3. Send PROPFIND to `/calendars/{user}/` with `Depth: 1`. The 207
   contains the home itself (a collection) and one row per calendar
   (both `D:collection` and `C:calendar`). For example, use this body.

   ```xml
   <D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"
               xmlns:CS="http://calendarserver.org/ns/" xmlns:IC="http://apple.com/ns/ical/">
     <D:prop>
       <D:resourcetype/><D:displayname/><IC:calendar-color/><CS:getctag/>
       <D:current-user-privilege-set/><D:sync-token/><D:supported-report-set/>
       <C:supported-calendar-component-set/><C:calendar-timezone/>
     </D:prop>
   </D:propfind>
   ```

   The component set advertises VEVENT. A calendar's fixture `time_zone`
   affects time comparisons but does not supply a `C:calendar-timezone`
   property. Only MKCALENDAR can store the full definition.

## MKCALENDAR

Send MKCALENDAR to `/calendars/{user}/{cal}/`. An empty body creates
an owner calendar named after the id, with no color or explicit zone.
Success returns 201. The new calendar is never marked as default.
An id already listed anywhere in the fixture gives 405.

For a custom name or color, use a `C:mkcalendar` document. A nonempty
body with malformed XML or the wrong root gives 400.

```xml
<C:mkcalendar xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:D="DAV:"
              xmlns:IC="http://apple.com/ns/ical/">
  <D:set><D:prop>
    <D:displayname>Work</D:displayname>
    <IC:calendar-color>#336699</IC:calendar-color>
  </D:prop></D:set>
</C:mkcalendar>
```

An optional `C:calendar-timezone` under `D:set/D:prop` takes the same
iCalendar text as a [query timezone](#calendar-query), with an IANA
TZID. An empty, repeated or invalid definition returns 403
`C:valid-calendar-data` and creates nothing. The submitted text is
returned on request. Calculations use the named zone's bundled rules.
It supplies the default zone for all-day and floating times.

DELETE on a collection returns 204 and unlists it. Its events stay
stored but GET and REPORT return 404 until the owner uses MKCALENDAR
with the same id. This restores the events with **new collection
settings**. Another principal cannot take an id with retained events
(403). Collection DELETE ignores `If-Match`.

## Calendar roles

The fixture's `access_role` determines `D:current-user-privilege-set`
and write access. All roles can read full events.

| Role | Advertised privileges | Allowed writes |
|---|---|---|
| `owner` | `read`, `write`, `write-properties`, `write-content`, `read-current-user-privilege-set` | Events and calendar deletion |
| `writer` | Same as owner | Events only |
| `reader` | `read`, `read-current-user-privilege-set` | None |
| `freeBusyReader` | `C:read-free-busy` | None |

Denied writes return 403 `D:need-privileges` before checking HTTP
preconditions. The error names `write-content` on the event for
replacement, `bind` on the destination calendar for creation or MOVE,
`unbind` on the source calendar for event DELETE or MOVE, or `unbind`
on the home for calendar DELETE.

## Event listing and fetch

PROPFIND with `Depth: 1` on a calendar returns the collection and one
row per event resource. On an event ask for `D:getetag`, `D:resourcetype`
(empty) or `D:getcontenttype` (`text/calendar; component=vevent`).
GET returns the iCalendar body as `text/calendar; charset=utf-8` with
an ETag. Request `C:calendar-data` via REPORT to get the body in XML.

Send REPORT to a calendar URL. A REPORT on the home returns 404.
The root element's name and namespace select the report. Malformed
XML, undeclared prefixes and unknown entities return 400. An unsupported
report returns 403 `D:supported-report`.

- Use `D:prop` to select any of the event properties above, including
  `C:calendar-data`. Unavailable properties get a 404 propstat.
- Query and multiget default to `D:getetag` and `C:calendar-data` when
  no selector is present. They also accept `D:allprop` (base DAV
  properties plus any `D:include`) or `D:propname` (names only).
  Sync requires `D:prop`.
- Use an empty `C:calendar-data` element for the entire calendar object.
  Component subsets and recurrence expansion return 400. If supplied,
  `content-type` and `version` must be `text/calendar` and `2.0`.
  Other formats return 403 `C:supported-calendar-data`.

`REPORT calendar-multiget` reads the root's `<D:href>` children and
returns one row per href, echoing the trimmed href. Each href must be
a path-absolute reference or a same-origin absolute HTTP URI. Absolute
URIs are compared against the request authority, with port 80 as the
default. A foreign or malformed href, a URI with a query or fragment,
or any other href that fails to name a calendar member receives a
status-only 404 row.

### Calendar-query

For example, send this REPORT to find resources with a VEVENT whose
summary contains `planning` and whose time overlaps January 2026.

```xml
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="VEVENT">
        <C:time-range start="20260101T000000Z" end="20260201T000000Z"/>
        <C:prop-filter name="SUMMARY">
          <C:text-match>planning</C:text-match>
        </C:prop-filter>
      </C:comp-filter>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>
```

Omitting `C:filter` or selecting just `VCALENDAR` matches the collection.
A present filter needs exactly one top-level `C:comp-filter`. An empty
filter is 400. Matches are returned as whole resources in fixture order.

- Use UTC `YYYYMMDDTHHMMSSZ` bounds. Compact times without `Z` and
  compact dates (`YYYYMMDD`, midnight) are also read as UTC. Strict
  RFC 3339 instants with offsets retain fractional seconds. Omit either
  bound to leave it open. Invalid bounds or an end at or before the
  start give 400.
- An occurrence matches if it ends after the lower bound and starts
  before the upper bound. A zero-length event matches at its start,
  including the lower bound and excluding the upper bound.
- DATE and floating values use the request's `C:timezone`, then the
  calendar zone, then UTC. To supply `C:timezone`, put it directly
  under `C:calendar-query`. Its text must be an iCalendar object with
  exactly one VTIMEZONE and no other top-level component, one TZID
  and at least one STANDARD or DAYLIGHT observance. Each needs DTSTART,
  TZOFFSETFROM and TZOFFSETTO. The named zone's bundled rules apply.
  Malformed definitions or unknown zones give 403 `C:valid-calendar-data`.
- The time range and all property tests must match the same VEVENT.
  The mock evaluates the served iCalendar data. It expands the master
  with RDATEs, skipping exclusions and slots claimed by detached
  VEVENTs. A detached event matches at its edited time. `STATUS` does
  not affect the time test, so cancelled events can match.
- When the mock cannot evaluate a fixture's `raw_ical` timing, it
  uses the structured start, end and recurrence without instance
  edits. Text filters still see the served body. This fallback covers
  malformed data, multiple masters or rules, unsupported rules,
  EXRULE, unsupported RDATEs, RANGE overrides, duplicate slot claims
  and an instant identifying a floating master's override.
- Leave `C:prop-filter` empty to test presence. Use a single
  `C:is-not-defined` child to test absence or one `C:text-match` to
  find a substring. Nested properties such as a VALARM's DESCRIPTION
  do not count. TEXT escapes are decoded. Unknown escapes retain their
  backslash. ATTENDEE matching uses the served URI, so
  `mailto:ops%2Bday@example.test` matches `ops%2Bday` but misses `ops+day`.
- `negate-condition="yes"` applies per property occurrence. A single
  nonmatching value suffices. A missing property fails either way.
- `collation` defaults to `i;ascii-casemap` (ASCII folding).
  `i;octet` compares exactly and `i;unicode-casemap` compares keys
  after RFC 5051 simple titlecase and compatibility decomposition
  (NFKD). Unknown collations return 403 `C:supported-collation`.
- A comp-filter naming another component (VTODO, ...) matches
  nothing. Shapes not modelled (`param-filter`, a time-range on a
  property, a comp-filter nested under VEVENT, several comp-filters)
  are 403 `<C:supported-filter/>`, so filter locally if needed.

Set `caldav_empty_report = true` on a calendar to return an empty 207
for every valid calendar-query even when the calendar has events.
PROPFIND, GET and multiget still expose them. This lets a harness test
how a client handles a suspiciously empty listing.

### Floating times

A floating DTSTART / DTEND / EXDATE / RECURRENCE-ID / `UNTIL` is a civil
reading with no instant of its own (RFC 4791 7.3 reads it in the
REPORT's `C:timezone`, else the collection zone). The rules:

- A floating-start series recurs in the civil domain: `UNTIL`, `COUNT`,
  exclusions and detached edits all apply to civil readings, so its
  set of occurrences (and each one's identity) is the same in every
  frame. Oslo's spring-forward 02:30 and 03:30 stay two occurrences
  even though both read 01:30Z there.
- A range read then frames each occurrence: a floating start is its
  clock read in the frame; a DTEND pair lasts the exact span between
  the master's two endpoints, each resolved by its own kind in that
  frame (so a floating end beside a zoned start, or the reverse, is
  framed alone); a `DURATION` counts from the framed start, nominal in
  the frame.
- A frame that inverts an interval (a mixed pair, or a gap) makes it a
  zero-length point at its start, matched by the point rule; it is
  never dropped or swapped.
- Served bytes never depend on the frame, so the body and ETag are the
  same under any REPORT. MOVE carries the bytes unchanged and the
  destination's zone frames the next read.
- On a mixed master (one floating endpoint, one zoned), every detached
  VEVENT's end is stored as written, never inherited: an inherited
  end would last a frame-dependent span no single served DTEND
  reproduces.

### DST folds

CalDAV emits a zoned endpoint in its written zone. A distinct DTEND
TZID is preserved, including on a detached VEVENT. Range REPORTs
normally evaluate the served iCalendar representation, expanding
recurrence in the DTSTART zone. See the `calendar-query` rules above for fallback
behavior when the evaluator cannot expand the served body.

An ambiguous TZID local time resolves to the earlier instant. When the
stored instant falls on the later side of a fold, GET and REPORT still
emit the local time with its TZID. Range matching interprets that local
time on the earlier side. A PUT of the served time likewise resolves to
the earlier side, subject to ordinary write validation.

## Collection synchronization

Use `REPORT` with `Depth: 0` on the calendar. For the initial
inventory send an empty token. For later polls put the token returned
by the last successful sync inside `D:sync-token`.

```xml
<D:sync-collection xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:sync-token/>
  <D:sync-level>1</D:sync-level>
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
</D:sync-collection>
```

Treat the token as opaque. It identifies one owner, calendar, fixture
reset and position in the account's change log. Activity elsewhere in
the account can advance or expire the token even for a quiet calendar.

A missing Depth header defaults to 0. Other depths return 400.
Supply exactly one `D:sync-token`, one `D:sync-level` (`1` or
`infinite`, equivalent here) and one `D:prop`.

| Result | Meaning |
|---|---|
| 207, empty token in request | Every member, in fixture order |
| 207, retained token | Net changes since the token. New and updated members have property rows. Deleted or moved-out members have a status-only 404 row. |
| 403 `D:valid-sync-token` | Malformed token, wrong collection, reset fixture or expired position |
| 507 `D:number-of-matches-within-limits` | The requested `D:limit/D:nresults` is too small. No partial result is returned. |

Every successful sync report ends with the current `D:sync-token`.
Save it even if the report contains no member rows. On `valid-sync-token`,
start over with an empty token. On 507 retry the same token with a
larger limit or omit the limit.

A deleted calendar keeps its events and `MKCALENDAR` restores it, so
a token issued before the delete can resume after restoration if
still retained. A REPORT during the gap returns 404.

A `caldav_empty_report` calendar advertises no `sync-token` (and no
`sync-collection` in `supported-report-set`), and a sync-collection
on it is 403 `<D:supported-report/>`.

## iCalendar projection

The structured projection emits one VCALENDAR with a master VEVENT:

- `UID` - the fixture's `event.id`.
- `SUMMARY` - `event.subject`.
- `DESCRIPTION` - `event.body_text` if set.
- `LOCATION` - `event.location` if set.
- `DTSTART` / `DTEND` - UTC timestamps, TZID wall-clock times,
  floating times or DATE values for all-day events. A stored duration
  can replace DTEND.
- `STATUS` is optional and accepts `CONFIRMED`, `TENTATIVE` or
  `CANCELLED`. A cancelled VEVENT remains a live resource and can
  match a calendar-query. A detached VEVENT inherits the master status
  when it omits `STATUS`; use `STATUS:CONFIRMED` to assign a confirmed
  occurrence and `EXDATE` to delete one from the schedule.
- `TRANSP` projects availability as `OPAQUE` or `TRANSPARENT`.
  A full PUT that echoes the coarse availability keeps any finer
  state set by Graph. `CLASS` is series-wide and projects as
  `PUBLIC`, `PRIVATE` or `CONFIDENTIAL`.
- `ORGANIZER` and `ATTENDEE` carry a calendar URI with optional
  `CN`. PUT also accepts a legacy bare mailbox. A header-free,
  single-mailbox `mailto:` is decoded once for the shared address
  model, while its ASCII URI spelling is kept for the CalDAV wire.
  Other absolute URIs are stored as calendar addresses. Relative
  addresses and malformed escapes are refused. The attendee can
  write `ROLE`, `CUTYPE`, `PARTSTAT` and `RSVP`. An organizer
  with exactly one matching attendee is one participant, projected
  as both lines. A PUT echo preserves same-participant metadata the
  wire cannot express, including an organizer-only response.
  `PARTSTAT` can be `NEEDS-ACTION`, `ACCEPTED`, `DECLINED`, `TENTATIVE`
  or `DELEGATED`. Unknown values default to `NEEDS-ACTION`.
- `CN` is a parameter value, not TEXT: RFC 6868 caret escapes (`^^`,
  `^'` for a quote, `^n` for a line break), quoted when it holds `:`,
  `;` or `,`. PUT reads content lines quote-aware, so a colon or
  semicolon inside a quoted parameter does not split the line.
- TEXT values escape backslash, `;`, `,` and line breaks; a CRLF pair
  and a lone CR are each one `\n`.
- `RRULE` keeps its spelling except for `UNTIL`. All-day series use
  DATE, floating series a bare local time, and zoned or UTC series a
  UTC instant. A Graph end date on a timed series becomes the last
  whole second of that local day. A JMAP local cutoff uses the later
  instant during a fold or the last second before a gap. CalDAV
  represents these cutoffs only to whole seconds.
- `RDATE` then `EXDATE` (after `RRULE`) -
  one line per inclusion and per exclusion: `VALUE=DATE` for an all-day
  series, `TZID=<zone>` wall clock for a zoned one, bare for a floating
  one, UTC otherwise and for a zoned exclusion whose wall clock a fold
  makes ambiguous. PUT accepts comma-separated values and multiple
  lines.
- `VALARM` - an alarm a PUT wrote is served as its stored content
  lines, verbatim and unfolded; any other reminder (fixture, JMAP) as
  `ACTION`, `DESCRIPTION:Reminder` for a DISPLAY alarm, and `TRIGGER`
  (`RELATED=END`, `VALUE=DATE-TIME`). An EMAIL alarm also emits
  `ATTENDEE` for each fixture-authored recipient, `SUMMARY` for the
  subject and `DESCRIPTION` for the body. For a JMAP alert or a fixture
  EMAIL reminder without an `email` table, the attendee is the owning
  principal's `mailto:` address, and both text fields are `Reminder`.
  This fallback applies to masters and edited occurrences.

A fixture's `raw_ical` overrides the structured projection verbatim.
Structured events with a TZID omit `VTIMEZONE`. The client must resolve
the zone by name.

### What a PUT stores

Send one master VEVENT with `DTSTART`. For example, PUT the following
to `/calendars/a1/work/planning.ics` with `If-None-Match: *` on an
existing `work` calendar.

```text
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Example//Calendar//EN
BEGIN:VEVENT
UID:planning
DTSTART:20260115T100000Z
DTEND:20260115T103000Z
SUMMARY:Planning
END:VEVENT
END:VCALENDAR
```

PUT keeps unmodelled VEVENT properties such as `ATTACH`, `URL`, `DTSTAMP`
and `X-` extensions as CalDAV-only content lines. GET and REPORT serve
them after the structured properties and before alarms, unfolded with
CRLF endings. They retain their spelling, parameters, repetitions and
relative order. Each VEVENT has its own lines. A detached VEVENT can
differ from its generated occurrence solely in these properties.
The VCALENDAR wrapper keeps extra properties after the server's
`VERSION` and `PRODID`.

A full PUT replaces these lines, so omitting one removes it. MOVE
and structured edits through other protocols preserve them. Deleting
the event or removing a recurrence slot retires its lines, even if the
id or slot is later reused. Property filters see the same VEVENT lines
as GET. A modelled property the server cannot hold is 400, as are
`EXRULE` and a VEVENT carrying both `DTEND` and `DURATION`.

Parameters on structured VEVENT properties must be supported by the
projection. The supported names are `VALUE` and `TZID` on date and time
properties, `CN` on `ORGANIZER`, and `CN`, `PARTSTAT`, `ROLE`,
`CUTYPE` and `RSVP` on `ATTENDEE`. A parameter outside this list,
such as `LANGUAGE` on `SUMMARY` or an extension on `DTSTART`, causes
PUT to return 400 before changing the stored event. This also applies
to detached VEVENTs.

To test readback after a successful but lossy PUT, enable either or
both [server quirks](../fixture-format.md#server-quirks) under
`[quirks.caldav]`.

- `drop_unmodelled_properties = true` discards the extra VCALENDAR
  and VEVENT lines described above. A detached VEVENT that differs
  only in those lines disappears from the resource.
- `drop_unsupported_parameters = true` accepts and drops unsupported
  parameters on structured VEVENT properties. For example,
  `SUMMARY;LANGUAGE=en:Planning` reads back as `SUMMARY:Planning`.
  Parameters on retained extra lines survive.

Both switches apply to masters and detached instances. Content line
syntax, component nesting, alarms and recurrence checks still apply.
A PUT that loses content returns no ETag. GET and REPORT supply the
validator and calendar data for the retained content.

PUT replaces any fixture `raw_ical` with the parsed event. Keep
single-valued properties unique. For example, if you repeat SUMMARY,
the last value wins.

#### Times and recurrence

- Times resolve against their own parameters. `TZID` names an IANA
  or Windows zone, read from the bundled tzdb; a `VTIMEZONE` in the
  body is not consulted (the bundled rules win), and an unknown TZID
  is 400 whether or not the body defines it. A timed DTSTART and DTEND
  each keep their own spelling: a resolved named zone (including an
  explicit `TZID=Etc/UTC`), a UTC `Z` value, or a floating clock.
  Structured endpoints without an explicit spelling use the event
  zone, or UTC when there is no event zone. The DTSTART zone anchors
  the series. A `TZID` DTSTART in a DST gap resolves to an instant
  and retains the written clock for GET and recurrence. `VALUE=DATE`
  (or a bare date) is all-day. Floating clocks are stored and served
  bare. The mock compares two floating times as local clocks and
  two zoned times as instants. An end before the start returns 400
  unless the pair mixes a floating and a zoned endpoint.
- On a floating DTSTART, EXDATE and RDATE values must be bare (civil
  keys; a `Z` or `TZID` value is 400), and a detached VEVENT is claimed
  by a bare `RECURRENCE-ID` only. On a zoned DTSTART a bare EXDATE or
  RDATE is read in the DTSTART's zone, as a bare `RECURRENCE-ID` is.
- `RDATE` inclusions: the series is DTSTART, the RRULE's instances and
  every RDATE, one instance per date (an RDATE equal to a rule instance
  is that instance, and is stored and served as written). `COUNT` and
  `UNTIL` bound the RRULE alone, so an RDATE past either is still an
  instance; an `EXDATE` removes an RDATE instance like any other. An
  RDATE-only VEVENT (no RRULE) is a series. Each value takes the
  EXDATE kinds above and is refused (400) when it is `VALUE=PERIOD` (an
  instance with its own span is not modelled), before DTSTART (DTSTART
  stays the first instance), a wall clock its zone skips (a gap), or,
  on a zoned series, an instant on the second side of a fold (its wall
  clock names the first side, so no `RECURRENCE-ID` or JMAP key could
  address it). A detached VEVENT carrying RDATE is 400.
- An `EXDATE` with no RRULE and no RDATE to exclude from is 400 (a
  single event keeps no exclusion). In EXDATE and RDATE, a `VALUE` or
  `TZID` parameter written twice, a `TZID` on a DATE value, and a
  `TZID` beside a `Z` value are 400.
- DTEND has DTSTART's value type, else 400. An absent end follows
  RFC 5545: `DURATION` (whole days nominal, added to the written start
  clock in its zone; a DATE start takes whole days only), else one day
  for a DATE start and zero for a DATE-TIME one. A `DURATION` is kept
  as written: GET serves `DURATION` back (weeks as days) and every
  occurrence of the series ends by it (RFC 5545 3.8.5.3), where a
  `DTEND` gives every occurrence the exact first span. A JMAP duration
  with a fraction, which RFC 5545 cannot write, is served as the
  `DTEND` it reaches. The raw-body time-range evaluator applies the
  same rule to a raw VEVENT's `DURATION` and gap DTSTART.
- The RRULE `UNTIL` must have DTSTART's value kind, and `COUNT` with
  `UNTIL` is refused. An `EXDATE` must be a DATE for an all-day
  series and a DATE-TIME for a timed one.
- `EXRULE` and a second RRULE return 400. An RRULE the expander
  does not model (a sub-daily `FREQ`, `RSCALE`, an extension part, an
  RFC 5545 MUST-NOT combination) is 400. A recurring event must start
  on a whole second and its exclusions and inclusions name whole
  seconds.
- The resource name `{x}_{YYYYMMDD}` / `{x}_{YYYYMMDDTHHMMSSZ}` /
  `{x}_{YYYYMMDDTHHMMSS}` (a floating series' civil slot) is
  reserved for recurrence instance ids (the Google and Graph listeners
  address occurrences by it): a PUT to such a name is 403.

#### Framing and alarms

- Each END must close the innermost BEGIN. PUT accepts top-level
  VEVENT and VTIMEZONE components with an optional VCALENDAR wrapper,
  VALARM inside VEVENT and STANDARD or DAYLIGHT inside VTIMEZONE.
  Other components and properties outside a component are 400.
- The body's line grammar is checked before anything is read. An
  ASCII control character inside a line (except tab), an empty line
  (other than after the final line break), a continuation
  line with no line before it, and any line that is not
  `NAME *(;PARAM=VALUE *(,VALUE)):value` (token names, each value a
  closed quoted string or unquoted text, no parameter on BEGIN / END)
  is 400, in any component. Nothing malformed is skipped. The raw-body
  REPORT reader stays lenient.
- PUT keeps VALARM content lines in order, including DESCRIPTION,
  REPEAT, DURATION, ATTENDEE, parameters and extensions. Each alarm
  needs exactly one `TRIGGER` and at most one `ACTION` token. A trigger
  takes a duration (optional `RELATED=START` or `RELATED=END`) or
  `VALUE=DATE-TIME` with a UTC value. Repeated trigger parameters and
  nested components return 400. The server accepts an alarm containing
  only a TRIGGER and does not check per-action completeness.

## Scheduling

OPTIONS advertises `DAV: 1, calendar-access` even on the outbox.
Check the principal's scheduling properties to decide whether to POST
an explicit iTIP reply. The mock captures requests and can simulate
recipient responses. It never delivers invitations or replies.

With `[caldav] scheduling = true` (the default), principal PROPFIND
returns the requested `calendar-user-address-set` (the account's
`mailto:` address) and `schedule-outbox-URL`
(`/calendars/{user}/outbox/`). Each property is selected independently.
With scheduling disabled, an explicit request for either
scheduling property receives a 404 propstat for that property, and the
outbox POST returns 404.

While scheduling is enabled, the fixture reserves the calendar id
`outbox` for the scheduling endpoint. With scheduling disabled, that
id is available for ordinary calendars.

The outbox captures the iTIP REPLY and returns HTTP 200 with
`Content-Type: application/xml; charset=utf-8`. The body is empty by
default. Set `[caldav] schedule_response_xml` to serve a fixture-authored
body verbatim on every outbox POST. A CalDAV `schedule-response` can
report separate results using a `response` per recipient, each with a
`recipient` containing a DAV `href` and a CalDAV `request-status`.
The outbox accepts the POST without validating the iTIP message or
requiring Originator or Recipient. It logs those headers and the body
but changes no event. PUT the event with the attendee's updated PARTSTAT
to persist the RSVP. See the [fixture example](../fixture-format.md#caldav-server-capabilities-optional)
and [request log](../request-log.md#caldav). Nonempty UTF-8 event PUT
bodies also get an extra log row before validation and preconditions.

## Mutations

Event PUT returns 201 on creation or 204 on replacement. A missing
master UID defaults to the URL id. A conflicting UID returns 400.
A live id anywhere else in the fixture gives 409 before checking
preconditions. To relocate an event use MOVE. DELETE on an event
removes it and returns 204, or 404 for a missing event.

PUT, DELETE, and MOVE check `If-Match` using strong ETag comparison
(RFC 9110 section 13.1.1). The field is a bare `*`, which matches any
existing event, or a list of quoted entity tags. Weak validators never
match, a quoted `"*"` is an ordinary tag, and a member with trailing
junk after its closing quote is malformed and matches nothing. Several
field lines form one list; a line that is not visible ASCII voids the
whole field. A failed comparison returns `412 Precondition Failed`.
PUT with `If-Match` also returns 412 if the event is absent.
`If-None-Match: *` is create-only: an existing event at the URL
returns 412.

MOVE keeps the same id and principal. An account-wide sync sees
one update. The source calendar reports a removal and the destination
reports a creation.

Use a path-absolute `Destination` or an absolute HTTP URI on the
request's origin. Scheme and host comparisons ignore case and the
default port is 80. `Overwrite` is ignored.

| MOVE status | Meaning |
|---|---|
| 201 | Success. `Location` names the destination and `ETag` carries its fresh validator. |
| 400 | Missing or malformed Destination, including a query or fragment |
| 403 | Wrong resource type, another principal, different event id, same calendar or insufficient privileges |
| 404 | Missing source |
| 409 | Missing destination calendar |
| 412 | Source `If-Match` failed |
| 502 | Another origin |

## ETags and CTags

PUT returns a strong ETag only if a GET would return exactly the bytes
sent. If the header is missing, fetch the validator with GET or PROPFIND.
MOVE leaves the stored bytes unchanged and returns a new tag.

An event's ETag changes on a write through any protocol. A calendar's
CTag changes when the calendar changes or an event is created, updated,
removed or moved into or out of it. Compare a tag only with an earlier
tag for the same resource. Tags can coincide across resources but
never revert for a resource, even after log eviction or fixture reset.

## Edited instances

An edited instance appears as a detached VEVENT after the master.
Detached components appear in slot order with the master's `UID` and
the edited properties, without RRULE or EXDATE. `RECURRENCE-ID`
identifies the original slot as a DATE for an all-day series, local
time with TZID for a zoned series, a bare clock for a floating series
or UTC otherwise. An edit changes the resource ETag and collection
CTag. A deleted instance appears as an EXDATE on the master.

PUT accepts one recurring master with detached VEVENTs. Each needs
the master's UID and time kind. Detached events cannot change the
organizer or CLASS, or carry RRULE, RDATE or EXDATE. Each
`RECURRENCE-ID` must name a generated, non-excluded slot. A DATE names an
all-day slot, a UTC value names an instant, and local values match the
series' civil keys, including aliases at a DST gap. Two detached
components claiming one slot, a resource with no master, and
`RECURRENCE-ID;RANGE=THISANDFUTURE` return 400. A detached VEVENT can
assign a cancelled status. An EXDATE removes the slot from the schedule.

A detached component is compared with the original slot and the
prior effective instance. Values carried over from the prior resource
keep their existing inheritance or explicit assignment. Omitting a
description or location clears a value that would otherwise
inherit. A PUT replaces the whole resource, so omitting a detached
component removes its edit.

## Out of scope

- `COPY`, and a `MOVE` of a collection or across principals.
- `MKCOL` (creating calendar home, principal, etc).
- `ACL` modifications.
- Calendar color / display name updates via `PROPPATCH`.
- Delegation (`calendar-proxy-read-for` / `-write-for`).
- Free-busy queries.
- Scheduling inbox, scheduling delivery, and iMIP.
- `RDATE;VALUE=PERIOD`, and of the detached VEVENTs a PUT writes, the
  shapes "Edited instances" refuses (`RANGE`, a slot claimed twice, no
  master).
- Structured VEVENT attachments (`ATTACH` survives as a content line by default).
  A body's VTIMEZONE is accepted but
  never evaluated: its TZID is resolved from the bundled tzdb, and none
  is emitted.
