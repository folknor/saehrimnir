# JMAP calendars

Use the [JMAP API](jmap.md) with `urn:ietf:params:jmap:calendars`.
Events are JSCalendar objects. To try a date range with
`fixtures/calendar-pull-small.toml`, put this array in `methodCalls`.
Use the returned series ids in `CalendarEvent/get`.

```json
[
  ["Calendar/get", {"accountId":"account-1"}, "calendars"],
  ["CalendarEvent/query", {
    "accountId":"account-1",
    "timeZone":"Europe/Oslo",
    "filter":{
      "inCalendar":"cal-work",
      "after":"2026-01-01T00:00:00",
      "before":"2027-01-01T00:00:00"
    }
  }, "events"]
]
```

## Calendar/get and access rights

Omit `ids` or send null to list calendars. Each entry has `id`, `name`,
`color`, `isDefault`, `myRights`, `isVisible: true`, `isSubscribed: true`,
`sortOrder: 0` and `timeZone` (UTC if unset). The response `state` is
the requesting account's data state. `Calendar/set` returns `unknownMethod`.

The fixture calendar's `access_role` determines `myRights`.

| Role | Advertised rights |
|---|---|
| Owner | All |
| Writer | All except `mayShare` and `mayDelete` on the calendar |
| Reader | `mayReadFreeBusy` and `mayReadItems` |
| Free/busy reader | `mayReadFreeBusy` |

Both reader roles can still read full events. `CalendarEvent/set`
returns per-item `forbidden` for creates, updates, moves into or out
of, and deletes in a calendar with either reader role.

- `Calendar/changes` follows [account-wide changes](jmap.md#state-and-changes).
- Event reads and writes resolve only events whose parent calendar is
  listed in the event's account. CalDAV DELETE unlists the calendar,
  so `CalendarEvent/get` and `/query` omit its events, and explicit
  reads, updates and destroys report `notFound` for their ids. Moving
  an event through `calendarIds` also requires a listed source.
  MKCALENDAR restores access to the retained events.

## CalendarEvent/get

Omit `ids` or send null to list all events, including cancelled
events. Each has `id`, `uid`, `calendarIds`, `title`, `start`, `duration`,
`timeZone`, `isOrigin` and `status` (confirmed, tentative or cancelled).
Optional properties include `description`, `freeBusyStatus` (free or
busy), `privacy` (public, private or secret) and a single named
location under `locations.loc1`.

Timed starts use the local clock in the event's zone. All-day events
use a date like `2026-06-02`, `showWithoutTime: true` and UTC. See
[durations](#durations) for daylight saving transitions.

`participants` contains address-derived keys and the stored roles,
kind, response and `expectReply` where present. A participant can
be the owner, an attendee, or both. The owner has key `org` and
also supplies `organizerCalendarAddress`. The mock synthesizes an accepted
response for an organizer with no authored or written response. Mailbox participants serve the
decoded `email`, canonical `calendarAddress` and `sendTo.imip`.
URI-only participants serve `calendarAddress` without a mailbox.
Writes resolve `calendarAddress`, then `sendTo.imip`, then
`email`. The iMIP form requires a single mailbox and no headers.
Mailbox identity compares the unquoted local part exactly and the
domain case-insensitively. The non-owner key derives from that
identity with byte escaping, or a hash when it would exceed the
JMAP Id limit. Duplicate identities get distinct suffixes in
roster order and are ineligible for an ambiguous RSVP.
The server-set `isOrigin` is true with no organizer or when the
organizer's mailbox matches the account's own scheduling address
under the mock's case-insensitive account lookup convention.

## CalendarEvent/query

See [JMAP query paging and sorting](jmap.md#queries).
Range filters support `inCalendar`, `after` and `before`, with a
request `timeZone` for interpreting local bounds. The `text` filter matches a
case-insensitive substring in the title or description of the master
or any live edited instance, independently of the date range.

The mock accepts `position`, `limit`, `calculateTotal`, and
`anchor` / `anchorOffset`. `calculateTotal` must be a boolean when
supplied. The sort accepts `start`, `uid`, and `recurrenceId` in
comparator order. `isAscending` defaults to true. Missing, null, or
empty `sort` defaults to ascending `start`. Sort by the stored start
of the series or single event, using instants for zoned events and
UTC readings of all-day and floating labels. `uid` is the event id,
compared using the common text collation rules.
Every stored event ties on `recurrenceId`. When all comparators tie,
the smaller id sorts first. A malformed comparator returns
`invalidArguments` and an unsupported property or collation returns
`unsupportedSort`. Resolve the anchor against the filtered, sorted ids.
An anchor missing from those results returns `anchorNotFound`.

Filters accept nested `AND`, `OR` and `NOT`. `NOT` matches
when none of its children match. Every branch is validated before
evaluation. Malformed operators return `invalidArguments`, and unknown
conditions return `unsupportedFilter`.

With `expandRecurrences` omitted or false, the query returns stored
series ids. A true value returns `cannotCalculateOccurrences` with
a description identifying expanded queries as unsupported, before
validating the filter and even for a zero-width window. Other values,
including null, return `invalidArguments`. The calendar account
capability reports `maxExpandedQueryDuration: "PT0S"` because the
JMAP surface only serves unexpanded queries.

Each time predicate matches independently, as specified for unexpanded
series in
[JMAP Calendars draft-26 section 5.11.1](https://www.ietf.org/archive/id/draft-ietf-jmap-calendars-26.html#section-5.11.1).
A live occurrence must end strictly after `after`, and a live
occurrence must start strictly before `before`. A recurring series
may therefore match even if no occurrence overlaps the window.
Exclusions and overrides apply to each occurrence before evaluation.

Bounds are JSCalendar `LocalDateTime`s (no suffix, upper-case `T`,
fractional precision kept). Timed occurrence endpoints are read as
civil labels in the query's `timeZone` (an IANA id, default `Etc/UTC`).
Floating endpoints and durations are evaluated in that zone. All-day
events compare their date labels at midnight. Gap labels are valid
thresholds, and the repeated readings of a fold compare by their
local digits. A `UTCDate`, a Unix integer, an unknown zone, or a null
`timeZone` returns `invalidArguments`.

## CalendarEvent/changes

Changes cover all calendars in the account. A move between listed
calendars is one update. Unlisting a calendar reports
its events as destroyed. Restoring it reports retained events as
created to a client that last synced while they were hidden.
A window spanning both steps reports surviving events as updated.
The method returns `cannotCalculateChanges` for unknown or evicted states, or
when no safe transition boundary fits `maxChanges`. Unlisting
a calendar and hiding its events is one transition.
The final calendar's removal still sends the `CalendarEvent`
WebSocket state change when it hides events.

## CalendarEvent/set

Create, update and destroy events in the request account. Changes
also appear in Graph and CalDAV. Guard a write with a string `ifInState`
to get `stateMismatch` if the account has changed. A wrong type for any
[set argument](jmap.md#set-arguments) gives `invalidArguments` before
any event changes. With the
[`ignore_malformed_set_buckets` quirk](jmap.md#server-quirks), the server
skips a mistyped `create` or `update` and processes the remaining
operations. State guards and destroy lists still require valid types.

Create requires `calendarIds` and `start`. The title defaults to an
empty string. Duration defaults to one hour (`PT1H`) for timed events
or one day (`P1D`) with `showWithoutTime: true`. For example, this
method call creates a one-hour meeting in the sample calendar.

```json
["CalendarEvent/set", {
  "accountId": "account-1",
  "create": {
    "meeting": {
      "calendarIds": {"cal-work": true},
      "title": "Planning",
      "start": "2026-06-02T09:00:00",
      "timeZone": "Europe/Oslo"
    }
  }
}, "add"]
```

Set `calendarIds` to a map with one calendar id mapped to true.
To move an event you can replace
that map or patch both memberships at once with
`{"calendarIds/old":null,"calendarIds/new":true}`.

The account advertises `maxCalendarsPerEvent: 1`,
`mayCreateCalendar: false`, and `maxParticipantsPerEvent: 256`.
The participant limit includes the organizer and applies to the base
event and each occurrence's effective participant set.
`minDateTime` and `maxDateTime` are inclusive UTC bounds,
`1970-01-01T00:00:00Z` through `2099-12-31T23:59:59Z`.
They cover the stored JSCalendar dates in `start`, the recurrence
rule cutoff, explicit recurrence keys and override starts, and
absolute alerts. All-day and still-floating values use their labels
read as UTC. Durations and generated occurrences can extend beyond
the bounds. An update may retain a staged out-of-range date in its
original property or slot and may retain or reduce a staged
over-limit participant count. A write exceeding these limits returns
a per-item `invalidProperties` error.

### Time zones and floating events

Use a known IANA id in `timeZone` or the item fails with
`invalidProperties`. A null zone on write means UTC. The server
interprets a timed `start` in the supplied zone.

CalDAV can create floating events. `CalendarEvent/get` serves one
with `timeZone: null` and its civil
`start` when every endpoint floats, and as it reads in its
calendar's zone when it mixes a floating and a zoned endpoint
(JSCalendar has one `timeZone` and a duration, so it cannot spell
the pair). `CalendarEvent/query` frames floating times in the
query's `timeZone`. A write touching timing (`start`, `duration`,
`timeZone`, `showWithoutTime`, `recurrenceRules`, or an override
entry that moves time), and any write to a mixed event, first
commits the event as it reads in its calendar's zone. A title, participant or
exclusion-only patch keeps it floating. An echo of a served
`timeZone: null` with a new start therefore lands on UTC. A
zone-only patch keeps the local `start` and moves the instant. A
duration-only patch keeps the start instant exactly.

### Participants, locations and alerts

- A path patch
  `participants/{id}/participationStatus` resolves `{id}` through
  the same address-derived scheme `/get` emits, and is
  `invalidProperties` for a missing participant, an address shared by
  several rows, another sub-property or an unknown status. The owner can be addressed through `org`.
- Master and occurrence `locations` writes accept one named location.
  The projected key is `loc1`. Other location fields and additional
  locations are refused. `alerts` writes accept whole-second absolute
  UTC or signed relative triggers measured from the start or end, and
  `display` (the default) or `email` actions. The mock assigns
  `alert1`, `alert2`, and so on, reading existing `alertN` keys in numeric
  order before other keys in byte order. A key such as `alert0`,
  `alert+1` or `alert01` is not numeric and sorts with the others, and
  never matches an existing alarm by position. Relative offsets
  with weeks mixed with other units become nominal days plus exact time
  in iCalendar syntax. `null` or an empty map clears locations or
  the JMAP-visible alerts. Unrepresentable CalDAV alarms, including
  AUDIO, are omitted on reads and survive an alerts-map write. An
  unchanged visible alarm with the same projected key preserves
  its original VALARM lines or fixture-authored email fields, even when
  the duration spelling differs. Replacing or deleting a visible alarm
  removes its old VALARM data. CalDAV projects a new JMAP email alert
  with the owning principal as recipient and `Reminder` as subject
  and body. Occurrence alert echoes match the pre-write occurrence
  at its served slot. Removing the whole slot edit removes its
  alarm override.
  An omitted nested `@type` implies Location or Alert respectively.
  Alert metadata, enabled default alerts and paths below either map
  are refused.
- A successful whole `locations`, `alerts` or `participants` write
  returns the canonical property in the item's `created` or `updated`
  result when it differs from the supplied value. An occurrence map
  correction returns the enclosing `recurrenceOverrides` property
  when the stored slots have distinct projected keys. A cleared map
  reads as absent and is echoed as null when it needs a correction.
- Whole participant maps accept one owner and validate participant
  fields, role sets, kinds and responses. Occurrence writes must keep
  the series owner address. They can change its response. A
  `participationStatus` can be needs-action, accepted, declined,
  tentative or delegated.
- Create and update validate status, availability, privacy and known
  property shapes. The server ignores `id` and `isOrigin` on write.
  Unsupported properties give `invalidProperties`.
  An `excludedDates: null` compatibility clear is accepted, and
  unsupported exclusion rules fail the write. `uid` is assigned by
  the server and an update may echo it. `organizerCalendarAddress`
  must match the owner participant if supplied. A draft
  `recurrenceRule` object or a legacy `recurrenceRules` array is
  accepted, with reads using the legacy array. Supplying both fails.
  Occurrence overrides can assign status and availability. Privacy
  belongs to the whole series.

### Recurrence rules and overrides

- A sub-daily `frequency`, a non-Gregorian `rscale`, a `skip` other
  than `omit`, a leap month, an unknown rule property, a second rule or
  an invalid RFC 5545 combination gives `invalidProperties`. Recurring
  starts and exclusions must fall on whole seconds.
- For timed events `until` stays at the same local time when the
  event changes zone. For all-day series it is a date. On read,
  a UTC cutoff from CalDAV or Google becomes local time in the event
  zone. A stored date becomes midnight for all-day events and
  23:59:59 for timed events. Combining `count` with `until` fails.

Use `recurrenceOverrides` for extra dates, exclusions and changes to
individual occurrences. Keys are the original local start times in
the event zone, at midnight for all-day events. A new key must be
a whole second at or after the series start and a time the clock
actually shows in that zone. Extra dates can form a series even
without a rule. Neither `count` nor `until` limits them.

| Value at a key | Effect |
|---|---|
| `null` | Clear the inclusion, exclusion and edit |
| `{}` or `{"excluded":false}` | Include the date explicitly, even if the rule generates it. Reads back as `{}` |
| `{"excluded":true}` | Exclude an existing occurrence. Other properties alongside this flag are refused |
| Nonempty patch, optionally with `excluded: false` | Edit this occurrence, adding it if the rule does not generate it |

A patch may set `start`, `duration`, `title`, `description`, `locations`,
`alerts`, `status`, `freeBusyStatus`, the full `participants` map or
`participants/<id>/participationStatus`. Other values follow the master.
A duration appears in the patch on read only when the edit sets the
end. A null description, locations, participants or alerts value clears
that property on this occurrence.

Replace one entry with a `recurrenceOverrides/<key>` path. Supplying
the map replaces it in full and null clears it. An exclusion or edit
takes the place of an explicit inclusion on read. Echoing the exclusion
keeps the underlying inclusion. You cannot exclude a new date absent
from the series.

Replacing `recurrenceRules` changes only the rule. Use null or an empty
array to remove it. Edits and exclusions disappear when the series
no longer includes their slots. Changing the zone or switching all-day
mode reinterprets the local keys. The write fails if an inclusion
becomes invalid, two inclusions or edits collide, or an edit meets an
exclusion. Supply a replacement map to drop conflicting entries in the
same request. A local key cannot distinguish two readings of a repeated
hour, so an inclusion at the second reading is refused.

## ParticipantIdentity/get

To RSVP, match a participant's `calendarAddress` against the
account's scheduling address. Each account has one read-only
identity with `id` of `participant-<accountId>`, the account name,
its `mailto:` calendar address and `isDefault: true`.

## Durations

The server adds whole days to the written local start first, then
adds the exact hours, minutes and seconds. For example, starting at
noon the day before a one-hour spring advance, `P1D` ends at noon
after 23 elapsed hours and `PT24H` ends at 13:00. Each occurrence
uses its own start. A start-only patch moves the end with it.

- A duration retains this distinction on read. `PT24H` stays `PT24H`
  and `P1W` becomes `P7D`. An end written as an instant through Graph,
  Google, CalDAV `DTEND` or a fixture `end` yields the exact span,
  for example `PT26H`. All-day events use a day count.
- A time in a daylight saving gap resolves past the gap, while
  `start` retains the written digits. A weekly 02:30 event still
  recurs at 02:30 the next week. Whole days also count from the
  written time.
- When an hour repeats, a local time resolves to the earlier instant.
  If another protocol or fixture supplied the later instant, JMAP
  keeps the zone and local digits. A client can read the start early
  by the offset change. An exact duration can shift the apparent end
  by the same amount. A second-reading end is representable when the
  start is unambiguous.

## Calendar validation

- On `CalendarEvent/set` the mock
  accepts a LocalDateTime like `2026-03-18T12:30:00` for a timed
  `start`, with an optional fraction. A suffix such as `Z` or an
  offset gives per-item `invalidProperties`. A rule cutoff must be a
  whole-second LocalDateTime - a fraction, another shape or `null`
  is `invalidProperties` naming `recurrenceRules`, since the stored
  RRULE `UNTIL` has no fraction and dropping it would make the series
  endless.
- `CalendarEvent/set` accepts durations in weeks, days, hours,
  minutes, and seconds. Years and calendar months are rejected with
  `invalidProperties`. Seconds may have a nonzero fraction of up to
  nine digits with no trailing zero. A negative duration and a leading
  sign other than `+` are refused, and an all-day event takes only a
  positive whole number of days. Timed events retain fractional
  starts and durations on reads and when a patch moves the start.
