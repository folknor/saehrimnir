# CALRES chain: calendar residues

Source: TODO.md "Calendar time zones and durations" plus the gcal
accessRole / If-Match entries and the CalDAV half of the DAV PUT ETag
entry. Sparred with codex (session 01a23d92-0bb0-77b2-9a27-fabb0734c78e).

## Link 1 (landed)

Everything except occurrence expansion: UNTIL value kinds
(`recurrence::Until`, authored kind stored, iCalendar emitters lower it
via `lower_rrule`, exact `last_instant` via
`last_at_or_before_local`), EXDATE value kinds (CalDAV RFC forms, gcal
parameter-less for bifrost's prefix reader, JMAP
`recurrenceOverrides` exclusions only), JMAP nominal durations
(`jscalendar::Nominal`), Graph relativeYearly and refusals, fractional
seconds on Graph / gcal output, `Event::real_span` deleted, CalDAV PUT
storing TZID + the VALARM subset with strict component parsing, PUT
ETag only for verbatim bodies, strict shared If-Match
(`caldav::etag`), gcal etag from `dav_record_tag` + If-Match on PATCH
/ DELETE, `CalendarRole` with gcal 403s, `ParticipantIdentity/get`
handler (dispatcher line pending in src/jmap.rs).

Rulings link 2 must not reopen:

- The stored RRULE keeps the authored UNTIL kind; emitters lower it.
  Flips reinterpret the authored bound for the current event type.
- Floating UNTIL lowers by the compatible rule on the wire; range
  matching uses the exact last admitted instant.
- gcal serves EXDATE parameter-less (bifrost reads by literal prefix);
  CalDAV serves RFC forms.
- CalDAV PUT: bundled tzdb wins over a body VTIMEZONE; unknown TZID
  is 400; VALARM beyond the served subset is 400.
- Link 1 is lossy on authored duration kind (P1D vs PT24H, CalDAV
  DURATION vs DTEND): the event stores two instants.

## Link 2 (landed)

Sparred with codex (session 01a23dba-f56b-7470-b4e8-6b124b147706).
What bifrost drives, traced in research/bifrost: Google range reads
`singleEvents=true&showDeleted=true&orderBy=startTime&timeMin&timeMax`
and reads instance `id`, times, `status` and `originalStartTime` (never
`recurringEventId`, never a syncToken on calendars); Graph reads
`originalStart` as the recurrence id (never `seriesMasterId` / `type`,
never `calendarView/delta`); JMAP never sets `expandRecurrences`,
CalDAV never sends `<C:expand>`.

Built: one expander (`src/recurrence/expand.rs`, `Series::occurrences`)
over a `ParsedRule` grown to the whole RFC 5545 DAILY..YEARLY
vocabulary, with `unmodelled` listing the rest; Google `singleEvents`
instance rows and instance-id GET / DELETE; Graph `calendarView`
occurrences and occurrence routes (calendar segment now scopes every
event route); JMAP `CalendarEvent/query` and CalDAV `time-range`
matching by occurrence (CalDAV per VEVENT, raw bodies by their own
master plus RECURRENCE-ID overrides, DATE values in the REPORT's
`C:timezone`); `event_matches_range` deleted; JMAP rule codec stores or
refuses every JSCalendar rule field; Graph projects a rule only when a
pattern says the same series (`graph_shape`), reads and writes
`firstDayOfWeek`, and refuses a series start its pattern does not
generate.

Rulings later links must not reopen:

- Generation per FREQ period in the anchor civil frame (dateutil
  semantics; YEARLY BYWEEKNO partitions by calendar year), BYSETPOS
  over the whole period before the DTSTART clip, BYSECOND=60 as 59.
- Invalid dates are never generated and never count. A gap wall clock
  resolves by RFC 5545 3.3.5 (jiff compatible); a fold takes its first
  side. Resolved instants leave through an ordered buffer bounded by
  the 26-hour civil-to-instant offset.
- Coincident instants are one occurrence, counted once; COUNT counts
  distinct instants and is decided before EXDATE, overrides and
  windows. All-day series key by date and never collapse.
- DTSTART is always the first occurrence at its stored instant (a
  later-fold start keeps its side); resolved instants before it are
  dropped. An unsynchronized DTSTART is a mock policy for raw
  iCalendar and fixtures; Graph writes refuse it.
- Occurrence end = start + exact stored span (the DTEND rule).
- Instance ids `{master}_{YYYYMMDDTHHMMSSZ}` / `{master}_{YYYYMMDD}`;
  the shape is a reserved namespace, routed only through instance
  lookup; a stored reserved-shape id is a loud 500 on list and lookup.
  DELETE of an instance adds an exclusion to the master; PATCH, RSVP
  and move of an instance are 400.
- Every write keeps a recurring series on a whole-second start and
  whole-second exclusions; gcal and Graph refuse a timed/all-day flip
  that would carry exclusions (JMAP re-keys them by local key, the
  link 1 policy, documented as lossy at its code site).
- Writes refuse rules the expander does not model (sub-daily FREQ,
  RSCALE, extension parts) and RFC 5545 MUST-NOT combinations.
- syncToken + singleEvents=true is 400 and an expanded list carries no
  nextSyncToken; Graph calendarView/delta stays master-shaped.
- Per-endpoint predicates: Google, Graph, JMAP `end > lo && start < hi`;
  CalDAV the RFC 4791 9.9 table (zero-length point rule).
- Open windows cap each series at 1000 occurrences after filters;
  bounded windows are never capped. Graph calendarView keeps absent
  bounds open (real Graph requires both): tightening it needs
  tests/graph.rs, which another agent owned when this landed.
- Search is finite: seek when no COUNT, a 400-year Gregorian cycle
  (`C / gcd(C, INTERVAL)` periods) proves a candidate-free rule empty,
  and the date domain ends generation.

## Link 3 (open): what needs `src/fixture.rs`

Each of these needs a field or a check in the shared fixture module:

1. Authored duration kind on `Event` (nominal `P1D` / CalDAV
   `DURATION` vs exact `DTEND`), so an occurrence crossing DST ends by
   the authored semantics. Link 2 uses the exact span for every event.
2. The written civil anchor: a wire write in a DST gap stores the
   resolved instant, so `local(start)` is the anchor and later
   occurrences repeat the resolved clock (an authored Oslo 02:30 on
   2026-03-29 recurs at 03:30). Link 2's correctness claim excludes
   such series.
3. A calendar zone (`[[calendar]] time_zone`): Google reads all-day
   dates in the calendar zone; link 2 reads them in UTC on Google and
   Graph.
4. Fixture-load and change-script refusal of reserved instance-id
   shapes, of rules the expander does not model, and of fractional
   recurring starts / exclusions (writes already refuse them; until
   then a fixture can author them and gets the loud 500 or DTSTART-only
   expansion).
5. `Event::raw_ical`'s doc in `src/fixture.rs` still says the
   structured start / end drive the CalDAV time-range; a readable raw
   body is now evaluated by its own VEVENTs (the fixture-format
   reference already says so).
6. Graph `calendarView` with an absent bound is still served (open,
   capped); real Graph requires both. Make it 400 and update
   tests/graph.rs `graph_calendar_view_filters_by_range`, which pins
   the open form.
7. Graph `calendarView/delta` serves masters where real Graph serves
   occurrences (no consumer: bifrost never calls it).
