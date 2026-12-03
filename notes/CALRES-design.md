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

## Link 2: occurrence expansion (open)

What bifrost drives (research/bifrost):

- Google: `events?singleEvents=true&showDeleted=true&orderBy=startTime
  &timeMin&timeMax` on every range read (`crates/google/src/account/
  calendar.rs` `events_in_range`), reading each instance's
  `originalStartTime` and treating a cancelled instance (only
  `originalStartTime`) as a deletion notice. The mock ignores both
  params today and serves masters.
- Graph: `calendarView?startDateTime&endDateTime` (`crates/graph/src/
  account/calendar.rs`). Which occurrence fields bifrost reads
  (`type`, `seriesMasterId`, occurrence ids) is NOT yet traced; trace it
  before designing the Graph projection.
- JMAP `CalendarEvent/query` and CalDAV `calendar-query` time-range
  return the stored resource, so they need a correct MATCH, not rows.

Shape agreed in the spar: one expander in `src/recurrence.rs` yielding
original recurrence keys with resolved start, computed end and
exclusion state, evaluated in the anchor zone. JMAP query and CalDAV
time-range use it as the match (replacing `event_matches_range`);
Google and Graph build instance rows from it.

Decisions link 2 must make (each to be sparred):

1. Instance ids: stable from master id + original key (Google's
   `{id}_{YYYYMMDDTHHMMSSZ}` / `_{YYYYMMDD}` convention), and how a
   write to an instance id is answered (refuse, or route to the master).
2. Gap and invalid-date generation: RFC 5545 skips invalid dates (Feb
   30) and they do not count toward COUNT; verify what it says for a
   generated wall clock in a DST gap before deciding (codex claimed
   skip; RFC 5545 3.3.5 may say resolve forward).
3. EXDATE filters the generated set and does not replenish COUNT.
4. Occurrence ends: whether `Event` grows a duration-kind slot so an
   occurrence across DST ends by the authored semantics (CalDAV
   `DTEND` = same exact duration, `DURATION`/JMAP `P1D` = nominal).
   Link 1 already collapses existing writes to two instants, so the
   slot only helps writes made after it lands.
5. Bound unwindowed expansion (an absent `timeMax` or an endless rule).
6. Delta interaction: a master-only sync-token delta cannot reconcile
   instance ids a client got from an expanded read after a rule edit or
   delete. Decide what `syncToken` + `singleEvents=true` serves.
7. Unmodelled RRULE parts (BYSETPOS, WKST with INTERVAL, BYWEEKNO ...)
   the expander meets: refuse to expand (serve the master) or extend
   `ParsedRule`.

Acceptance case: an Oslo weekly series whose master starts before a
DST transition, whose duration crosses it on a later instance, and
whose final eligible instance is excluded - every endpoint gives the
right instances without inferring anything from the master's elapsed
span or another protocol's response.
