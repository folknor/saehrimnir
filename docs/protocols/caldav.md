# Ratatoskr's CalDAV client surface

The CalDAV wire contract the mock serves to ratatoskr's CalDAV client.
The listener projects the same `[[calendar]]` / `[[event]]` fixture
records Graph, Google and JMAP serve, so a write through any of them is
visible through the others (a CalDAV PUT surfaces in a Graph
`calendarView/delta`, and the reverse). Principals resolve against every
declared account id: a calendar addressed under the wrong principal is
404, as is an unknown principal.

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
| `GET`      | `/calendars/{user}/{cal}/{event}.ics`           | Single iCalendar body + ETag. |
| `PUT`      | `/calendars/{user}/{cal}/{event}.ics`           | Create/update; honours `If-Match` / `If-None-Match: *`; 409 when the id is live at another resource. |
| `DELETE`   | `/calendars/{user}/{cal}/{event}.ics`           | Remove; honours `If-Match`. |
| `DELETE`   | `/calendars/{user}/{cal}/`                      | Unlist the calendar collection (its events stay; `MKCALENDAR` restores it). |
| `MOVE`     | `/calendars/{user}/{cal}/{event}.ics`           | Relocate the event to another calendar of the same principal (see "Mutations"). |
| `MKCALENDAR` | `/calendars/{user}/{cal}/`                    | Create a calendar collection; 405 when it exists. |
| `POST`     | `/calendars/{user}/outbox/`                     | Capture an explicit iTIP REPLY while `[caldav] scheduling` is on. |
| OPTIONS    | `/calendars/{user}/outbox/`                     | When scheduling is on, advertises `Allow: POST, OPTIONS`; other verbs there receive 405. |
| other      | any                                             | `405 Method Not Allowed` with `Allow`. |

`{user}` is the fixture's `account.id`. `{cal}` is the
`Calendar::id` from `[[calendar]]`. `{event}` is the `Event::id`;
the generated event URL ends in `<id>.ics`, and incoming paths also
accept the bare id. Generated hrefs percent-encode each segment outside
RFC 3986 unreserved before XML escaping. Incoming paths are decoded per
segment as UTF-8, so an id holding a slash, percent sign, question mark
or hash still names one resource. Malformed escapes, invalid UTF-8 and
empty segments are refused. A collection path may end in one slash.
Account, calendar and event ids must be non-empty and cannot be `.` or
`..`. MKCALENDAR also rejects decoded dot segments.

A calendar's members are the events whose calendar id AND owning
account match the URL. `DELETE` on a calendar keeps its events, so
the owner is what keeps those retained events out of another
principal's collection; for the same reason `MKCALENDAR` of an id
whose retained events belong to another principal is refused 403
(the owner can still restore it). While a calendar is unlisted, its
events are not resources: `GET` on them is 404.

## Discovery flow

PROPFIND uses namespace-qualified properties directly under
`DAV:prop`. A malformed body or conflicting selector returns 400.
An empty body and `DAV:allprop` return the resource's available base DAV
properties. Use `DAV:include` with allprop to request additional
properties, or `DAV:propname` for the names of all available properties.
Explicitly requested unavailable properties appear in a 404 propstat.
Depth defaults to 0, and the mock lists at most one level of members.

1. PROPFIND on `/` (or `/.well-known/caldav` as fallback) with body:

   ```xml
   <propfind xmlns="DAV:"><prop><current-user-principal/></prop></propfind>
   ```

   The mock returns `207 Multi-Status` with `current-user-principal`
   resolving to `/principals/{user}/`. The fallback path
   responds identically; ratatoskr doesn't redirect so we don't
   either. A recognized bearer token or a Basic username matching an
   account id selects the discovered principal. Otherwise discovery uses
   the primary account. An explicit principal URL resolves the account
   named in its path.

2. Depth 0 PROPFIND on `/principals/{user}/`. The client requests the
   calendar home and the scheduling properties together.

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
   See Scheduling for the scheduling properties. When requested,
   `DAV:displayname` returns the fixture account name
   for the `{user}` in the principal URL.

3. PROPFIND on `/calendars/{user}/` with Depth=1 listing
   `resourcetype`, `displayname`, `IC:calendar-color`,
   `current-user-privilege-set` and `sync-token` (the client's
   calendar-listing PROPFIND; `CS:getctag`, `supported-report-set` and
   `supported-calendar-component-set` are served too when asked).
   Returns one `<response>` per calendar plus the home collection
   itself (with `resourcetype = collection` only - no `calendar`
   flag). Each calendar response carries `resourcetype =
   "collection calendar"`, the configured `displayname`, a CTag (see
   "ETag / CTag" below), the collection's sync token (see
   "Collection synchronization"), and the privilege-set the fixture
   calendar role projects (see "Calendar roles"). Only requested
   properties are emitted. `C:calendar-timezone` is served only for a
   calendar a MKCALENDAR created with one, as submitted (see
   "MKCALENDAR").

## MKCALENDAR

`MKCALENDAR` reads `displayname`, Apple `calendar-color` and
`C:calendar-timezone` from its `<D:set><D:prop>` block and creates an
owner calendar. The body is parsed strictly (not XML is 400) and
`calendar-timezone` is read only from `C:mkcalendar` > `D:set` >
`D:prop`. It must be a VTIMEZONE definition of the shape `<C:timezone>`
takes (see the calendar-query time-range) whose TZID names an IANA zone
in the bundled tzdb; an empty or repeated element, or anything else,
fails the whole MKCALENDAR with 403 `<C:valid-calendar-data/>` and
creates nothing. The TZID becomes the calendar's zone, framing its all-day
dates on CalDAV REPORTs that name no `<C:timezone>` and on Google and
Graph reads. The submitted text is served back as `calendar-timezone`
when requested; reads compute with the tzdb zone, not its observances.

## Calendar roles

Each calendar's fixture `access_role` (`[[calendar]] access_role`, the
Google `accessRole` vocabulary) is projected as its
`current-user-privilege-set`: owner and writer hold `read` / `write` /
`write-properties` / `write-content` /
`read-current-user-privilege-set`, a reader `read` /
`read-current-user-privilege-set`, a free/busy reader only
`C:read-free-busy`. A client reads `write` in the set as its event-write
capability. An event write the role withholds is 403 with
`<D:need-privileges>` naming the privilege the write needs and the
resource it needs it on (RFC 3744): a PUT update `write-content` on
the event, a PUT create `bind` on the calendar, a DELETE `unbind` on
the calendar, a MOVE `unbind` on the source calendar or `bind` on the
destination one. A DELETE of the calendar collection is the owner's
alone (403 naming `unbind` on the calendar home for a writer). The
role is judged once the target resolves, before If-Match /
If-None-Match. Reads are not gated: the role simulates write
capability, not free/busy isolation. Every calendar listener enforces
the same rule.

## Event listing and fetch

PROPFIND with Depth=1 on a calendar URL returns one
`<response>` per VEVENT plus the calendar collection itself.
Event responses carry `getetag` and `getcontenttype =
"text/calendar; component=vevent"`.

REPORT bodies are parsed strictly and namespace-aware: a malformed
body (unbalanced, an undeclared prefix, an entity other than the five
predefined ones or a character reference) is 400, and the report is
chosen by the expanded name of the root element. A root naming no
modelled report is 403 with `<D:supported-report/>`. Each member row
can select `resourcetype` (empty for an event), `getetag`,
`getcontenttype` and `C:calendar-data` with `D:prop`. Unavailable
properties get a 404 propstat. Query and multiget also accept
`D:allprop` (base DAV properties, plus any `D:include`) and
`D:propname` (available names). They default to `getetag` and
`calendar-data` when the body has no selector. Sync-collection requires
`D:prop`. Data is the full calendar object, as requested by the client
with a bare `C:calendar-data` element. Component subsets and recurrence
expansion return 400. Unsupported calendar data formats return 403
with `C:supported-calendar-data`.

`REPORT calendar-multiget` reads the root's `<D:href>` children and
returns one row per href, echoing the href as sent. Each href must be
a path-absolute reference or a same-origin absolute HTTP URI. Absolute
URIs are compared against the request authority, with port 80 as the
default. A foreign or malformed href, a URI with a query or fragment,
or any other href that fails to name a calendar member receives a
status-only 404 row.

`REPORT calendar-query` evaluates the filter under
`VCALENDAR` > `VEVENT`:

- `<C:time-range start="20260101T000000Z" end="20260131T235959Z"/>`
  on the VEVENT. v0 honours UTC-shaped RFC 5545 timestamps
  (`YYYYMMDDTHHMMSSZ`; a strict RFC 3339 instant with an offset is
  accepted as a fallback, fraction kept) and returns events with an
  INSTANCE overlapping the range under RFC 4791 9.9 (a zero-length
  instance matches when its start lies in `[start, end)`). Either
  attribute may be absent (that side is open); a present one that does
  not parse, or an end not after the start, is 400. A recurring event
  is expanded by the expander shared with every calendar listener
  (wall clock kept in its zone across DST, COUNT, UNTIL, excluded
  occurrences skipped). DATE values are read in the zone the request's
  `<C:timezone>` names by TZID, else the collection's zone (RFC 4791
  7.3: the fixture `[[calendar]] time_zone`, or the zone a MKCALENDAR
  `calendar-timezone` named), else UTC. The client's REPORTs carry no
  `<C:timezone>`, so the collection zone is what frames them. A
  `<C:timezone>` must be an iCalendar object holding exactly one
  VTIMEZONE and no other component, with one TZID and at least one
  STANDARD / DAYLIGHT observance, each closed by its own name and
  carrying DTSTART, TZOFFSETFROM and TZOFFSETTO (lines unfolded, names
  case-insensitive); its TZID is resolved against the bundled tzdb and
  its own observances are not evaluated. A malformed definition or an unknown TZID is 403
  `<C:valid-calendar-data/>`. Floating DATE-TIMEs (no TZID, no `Z`)
  are read in the same frame (see "Floating times").
- The time-range and the prop-filters are judged on the same VEVENT.
  Every resource is timed by the bytes it SERVES, structured or raw,
  so a match never disagrees with the body a client reads: the
  master's instances minus those its `RECURRENCE-ID` VEVENTs claim (a
  TZID id by wall clock in the master's zone, a bare id by civil
  reading, a UTC one by instant, a DATE by date), each detached VEVENT
  by its own DTSTART / DTEND / DURATION; so an edited title matches
  only where the edited instance lies. `STATUS` is not consulted (the
  time-range tests instances). The master's instances include its
  `RDATE` inclusions, read as a PUT reads them. A raw body the
  evaluator cannot read - malformed, or holding EXRULE, an `RDATE` it
  could not store (`VALUE=PERIOD`, before DTSTART, on an override, a
  fold's second side), a `RANGE` override, several RRULEs or masters,
  an RRULE the expander does not model (even beside a readable RDATE:
  body-driven inclusions need the rest of the master timing to be
  readable), two
  overrides claiming one instance, or a floating master's override
  keyed by an instant - is timed by the event's structured `start` /
  `end` / rule instead (its generated instances, structured edits
  ignored: the bytes served are the raw ones).
- `<C:prop-filter name="...">` with no test (the property is
  defined), `<C:is-not-defined/>`, or `<C:text-match>` with
  `collation` and `negate-condition`. The client's event search sends
  four text-match reports, one each for SUMMARY, DESCRIPTION, LOCATION
  and ATTENDEE. Each requests `DAV:resourcetype` and `DAV:getetag`,
  then the client hydrates candidates and filters them locally. Matched
  against the SERVED iCalendar body, per VEVENT: every prop-filter
  must hold on the same VEVENT, a nested component's properties (a
  VALARM's DESCRIPTION) are not the event's, a raw multi-VEVENT
  resource matches when any one VEVENT does, and values are
  TEXT-decoded the way the client decodes them (an undefined escape
  keeps its backslash). A text-match fails on an absent property
  under either polarity; `negate-condition` applies to each
  occurrence. Collations: `i;octet` exact, `i;ascii-casemap` (the
  default) ASCII fold, and `i;unicode-casemap` uses RFC 5051 simple
  titlecase followed by compatibility decomposition (NFKD). Matching
  compares the resulting keys. The client's local Unicode lowercase
  search can produce different matches.
  The report matches a served ATTENDEE URI and the hydrated client
  matches the percent-decoded mailbox of a `mailto:` attendee. A
  served `mailto:ops%2Bday@example.test` matches `ops%2Bday` and
  misses `ops+day`. An unknown collation returns 403
  `<C:supported-collation/>`.
- A comp-filter naming another component (VTODO, ...) matches
  nothing. Shapes not modelled (`param-filter`, a time-range on a
  property, a comp-filter nested under VEVENT, several comp-filters)
  are 403 `<C:supported-filter/>`, on which a client falls back to
  filtering locally, rather than answered unfiltered.

A calendar flagged `caldav_empty_report` answers every
calendar-query with an empty 207 (see [fixture-format.md](../fixture-format.md)).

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

## Collection synchronization

RFC 6578. A calendar's `DAV:sync-token` is the URI
`urn:saehrimnir:caldav-sync:{owner}:{calendar}:{epoch}:{state}` (each
field percent-encoded): `state` is the owning account's change-log
state token at issue time, the position the next report walks from;
`owner` and `calendar` bind it to one collection; `epoch` is the
fixture's reset epoch, so a token from before
`POST /test/fixture/reset` never validates again. Clients treat it as
opaque.

The position is the account's current state, not the calendar's last
change: a quiet calendar in a busy account keeps a valid token until
the account's bounded change log has moved past it.

`REPORT sync-collection` (Depth 0 or absent; anything else is 400)
takes exactly one `<D:sync-token>`, one `<D:sync-level>` (`1`, or
`infinite`, which is the same for a calendar), and a `<D:prop>`:

- An empty token is an initial sync: every member, as 200 rows.
- A token issued for this collection in this epoch, still inside the
  change log, walks the calendar's changes since it (placement at the
  window's two ends): created and updated members are 200 rows with
  the requested properties; a member gone from the calendar
  (destroyed, or moved to another calendar) is a status-only 404 row.
  No change is a 207 with no rows.
- Any other token (malformed, another collection's, pre-reset, or
  evicted from the log) is 403 `<D:valid-sync-token/>`. The client
  surfaces `CursorInvalid` scoped to that calendar's events on this
  response or on HTTP 410.
- A `<D:limit><D:nresults>` smaller than the result is 507
  `<D:number-of-matches-within-limits/>` (the whole result or none;
  part of it with the head token would lose the rest). No report is
  ever truncated otherwise.

Every 207 ends with the collection's current `<D:sync-token>`.

A deleted calendar keeps its events and `MKCALENDAR` restores it, so
a token issued before the delete stays valid after the restore and
reports exactly what changed in between (a REPORT during the gap is
404, the calendar being gone).

A `caldav_empty_report` calendar advertises no `sync-token` (and no
`sync-collection` in `supported-report-set`), and a sync-collection
on it is 403 `<D:supported-report/>`: it stages the client's
empty-pull deletion guard, which lives on the tokenless snapshot
path, and a token would move the client onto deltas seeded from that
deliberately empty listing.

`GET` on an event URL returns the iCalendar body verbatim with
the `ETag` header set.

## iCalendar projection

The structured projection emits one VCALENDAR with a master VEVENT:

- `UID` - the fixture's `event.id`.
- `SUMMARY` - `event.subject`.
- `DESCRIPTION` - `event.body_text` if set.
- `LOCATION` - `event.location` if set.
- `DTSTART` / `DTEND` - UTC timestamps, TZID wall-clock times,
  or DATE values for all-day events.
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
- `CN` is a parameter value, not TEXT: RFC 6868 caret escapes (`^^`,
  `^'` for a quote, `^n` for a line break), quoted when it holds `:`,
  `;` or `,`. PUT reads content lines quote-aware, so a colon or
  semicolon inside a quoted parameter does not split the line.
- TEXT values escape backslash, `;`, `,` and line breaks; a CRLF pair
  and a lone CR are each one `\n`.
- `RRULE` - the stored rule value, verbatim except its `UNTIL`, which
  is lowered to the kind RFC 5545 requires beside the emitted DTSTART:
  a DATE beside an all-day start, UTC beside a timed one. The stored
  rule keeps the kind its writer authored (a Graph `endDate` is a
  DATE, a JMAP `until` a local reading); a DATE beside a timed start
  becomes the last whole second of that local day, a floating reading
  the last instant whose wall clock in the zone reads at or before it
  (a fold reading its second side, a gap reading the last second
  before the gap). That is the cutoff every structured reader and the
  range REPORT apply, so the served `UNTIL` and the occurrences agree;
  RFC 5545 has no fractional `UNTIL`, so the agreement is to the whole
  second, and a final start inside a DATE's last second is cut on this
  wire only.
- `RDATE` then `EXDATE` (after `RRULE`, the order the client writes) -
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

An authored raw iCalendar body overrides the structured projection.
No `VTIMEZONE` is emitted beside a TZID; the reader resolves the zone
by name.

### What a PUT stores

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

PUT stores every modeled VEVENT field: summary, description,
location, status, transparency, classification, participants, the times, the zone,
recurrence, exclusions and alarms. A PUT replaces any authored raw
body (which would otherwise go on serving the bytes it replaced).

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
  bare, never refused, and framed by every reader (see "Floating
  times"). A floating endpoint beside a zoned one (the client writes such
  a pair unchecked) is stored without an order check; two floating
  clocks compare civilly, two zoned ones as instants.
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
- The body's line grammar is checked before anything is read. An
  ASCII control character inside a line (except tab), an empty line
  (other than after the final line break), a continuation
  line with no line before it, and any line that is not
  `NAME *(;PARAM=VALUE *(,VALUE)):value` (token names, each value a
  closed quoted string or unquoted text, no parameter on BEGIN / END)
  is 400, in any component. Nothing malformed is skipped. The raw-body
  REPORT reader stays lenient.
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
- VALARM: stored whole, its content lines kept in order and served
  back verbatim, so an alarm the client splices back from an authored body
  (a DESCRIPTION, REPEAT / DURATION, ATTENDEE, an `X-` property, any
  parameter) passes. The fields JMAP projects are read from it, so the
  alarm needs exactly one `TRIGGER` (a duration, `RELATED=START|END`,
  or `VALUE=DATE-TIME` with a UTC value; each parameter once) and at
  most one `ACTION`, a token; a line that is not a content line, or a
  component nested in the alarm, is 400. RFC 5545 per-action
  completeness (DESCRIPTION on DISPLAY, ATTENDEE on EMAIL, REPEAT with
  DURATION) is not enforced: a TRIGGER-only alarm is stored as written.
- Each END must close the innermost BEGIN. PUT accepts top-level
  VEVENT and VTIMEZONE components with an optional VCALENDAR wrapper,
  VALARM inside VEVENT and STANDARD or DAYLIGHT inside VTIMEZONE.
  Other components and properties outside a component are 400.

- `EXRULE` has no slot and is 400, as is a second RRULE. An RRULE the expander
  does not model (a sub-daily `FREQ`, `RSCALE`, an extension part, an
  RFC 5545 MUST-NOT combination) is 400. A recurring event must start
  on a whole second and its exclusions and inclusions name whole
  seconds.
- The resource name `{x}_{YYYYMMDD}` / `{x}_{YYYYMMDDTHHMMSSZ}` /
  `{x}_{YYYYMMDDTHHMMSS}` (a floating series' civil slot) is
  reserved for recurrence instance ids (the Google and Graph listeners
  address occurrences by it): a PUT to such a name is 403.

## Scheduling

OPTIONS always returns `DAV: 1, calendar-access`, including on
principals and the scheduling outbox. The RSVP flow uses explicit
iTIP REPLY POSTs as in draft-desruisseaux-caldav-sched-04. The draft's
`calendar-schedule` token requires a scheduling inbox and per-recipient
responses. RFC 6638's `calendar-auto-schedule` token covers automatic
scheduling on calendar writes. The mock captures replies and can stage
scheduling responses.

With `[caldav] scheduling = true` (the default), principal PROPFIND
returns the requested `calendar-user-address-set` (the account's
`mailto:` address) and `schedule-outbox-URL`
(`/calendars/{user}/outbox/`). Each property is selected independently.
The client needs a scheduling address and an outbox URL to offer RSVP.
A configured Basic login mailbox can supply the address if discovery
returns none. With scheduling disabled, an explicit request for either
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
Use the event organizer's address to stage the result the RSVP client
checks before its event PUT. The request log captures the Originator
and Recipient headers and the iTIP body. The event PUT persists the
attendee's PARTSTAT.

## Mutations

`PUT` parses the request body as iCalendar and either creates
a new event (when no event with that id exists) or updates the
matching one.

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

**One live record per id.** A PUT whose URL id is live at another
resource - another calendar, or another account's - is refused with
`409 Conflict`, before any precondition is evaluated (RFC 9110
13.2.1 evaluates them only for a request that would otherwise
succeed). This is a limit of the mock's model, not an RFC rule:
RFC 4791 `no-uid-conflict` is scoped to one collection, so a real
server may hold one UID in two calendars. Here the resource name is
the record id, the loader declares `event.id` unique fixture-wide,
and every other protocol and the change log address a record by bare
id, so a second live record would collapse into the first. The
response names no foreign href and is not dressed as a DAV
precondition. Relocation goes through `MOVE`. The CalDAV PUT also
refuses a body `UID` other than the URL id (400).

`MOVE` relocates an event between two calendars of one principal
(RFC 4918 section 9.9). The client attempts a create-only PUT followed
by source cleanup when MOVE receives a confirmed 405 or 501 refusal.
The destination PUT would meet the 409 above while the source exists.
The move is one in-place calendar change recording
`event_updated`, so the change log reports an update account-wide, a
tombstone in the calendar it left and a create in the one it joined.
`Destination` may be path-absolute or an absolute `http` URI on the
request's own origin (scheme and host compared case-insensitively,
port defaulting to 80). A malformed or missing Destination is 400.
Queries and fragments are refused. Another origin is 502. Refusals: a destination that is not an
event resource, under another principal, under a different resource
name than the source id (the name IS the id), or equal to the source,
403; a destination calendar that does not exist, 409; then a source
`If-Match` mismatch, 412. Success is `201 Created` with the new
`ETag` and `Location` naming the destination. `Overwrite` is not
consulted: the destination can never be occupied while PUT refuses
a second live record.

DELETE removes the event from the fixture and records
`event_destroyed`. `If-Match` is checked the same way.

A PUT response carries the new strong ETag only when the body it
stored is the body a GET will now serve, byte for byte (RFC 4791
section 5.3.4): the mock stores the parsed record and serves its own
projection, so a body in any other form gets no ETag and the client
GETs or PROPFINDs for the validator (the client does not read the PUT
response ETag). A PUT of the served bytes, edited in the server's own
form, does get one. MOVE leaves the stored bytes unchanged and returns
the destination's fresh tag.

An unmodelled verb answers `405 Method Not Allowed` with the
listener's `Allow` list.

## ETag / CTag derivation

ETags and CTags are deterministic and opaque. An event's ETag moves
whenever that event is written through any protocol and stays put
otherwise; a calendar's CTag moves when the calendar itself changes
(created, recreated, properties) or when an event is created, updated,
destroyed in it or moved in or out. Both are monotone: a validator
never returns to an earlier value, not after change-log eviction and not
across `POST /test/fixture/reset`. Two resources touched in one
transition may share a value; a tag is only meaningful against the same
resource's earlier tag. The client only checks byte equality.

## Edited instances

An instance edited through Graph or Google (the per-slot override every
calendar listener shares) is served as a
detached VEVENT after the master, one per edited instance in slot
order: the master's `UID`, a `RECURRENCE-ID` naming the slot (`VALUE=DATE`
for an all-day series, the slot's generated wall clock with the series
`TZID` for a zoned one, UTC otherwise), and the instance's effective
properties with no RRULE or EXDATE. GET, every REPORT and the PUT ETag
comparison use the same serialization, so an edit moves the resource's
ETag and its collection's CTag. A deleted instance is an EXDATE on the
master and never a detached VEVENT.

PUT accepts one master and any detached VEVENTs with its UID. Each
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

## Authentication

By default, the listener accepts requests with any credentials or
without credentials. With `[oauth] enforce = true`, requests
require a valid bearer token. A refusal has an empty body and the
status and `WWW-Authenticate` challenge of its class (401 bare
`Bearer` with no credentials, 400 `invalid_request` for a malformed
Bearer header, 401 `invalid_token` for a rejected token); see
`docs/protocols/oauth.md`.

## Out of scope for v0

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
- Structured VEVENT attachments (`ATTACH` survives as a content line).
  A body's VTIMEZONE is accepted but
  never evaluated: its TZID is resolved from the bundled tzdb, and none
  is emitted.

The client sends no PROPPATCH, ACL,
free-busy, schedule-inbox or `param-filter` request, and writes RDATE
values bare, never as a PERIOD.

## DST folds

CalDAV serves a zoned time in that endpoint's written zone. A DTEND
under a different TZID keeps that zone, including in a detached VEVENT.
Range REPORTs time every resource by the body it serves and expand
recurrence in the DTSTART zone.

RFC 5545 chooses the earlier side when a local time is ambiguous in
its own zone. An instant on the later side, which only another
protocol's write or an authored fixture can store (a CalDAV write of
the same digits resolves to the earlier side), therefore reads back
earlier by the fold's offset change, from GET and range REPORTs alike,
while Graph and Google keep the stored instant; a GET-then-PUT of those bytes moves it there. This is an
accepted wire limitation, not a defect to fix here: the
mock keeps the zoned form, because a mixed zoned / UTC pair would fail
the client's end validation and a UTC DTSTART would move recurrence
expansion out of its zone.
