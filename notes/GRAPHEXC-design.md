# GRAPHEXC: edited single occurrences (recurrence exceptions)

Chain design. Spar session 01a23e1e-b412-70c1-857f-ad4c2ae9a1e2 (codex,
review profile) reached consensus on everything below.

## Why

bifrost's Graph inventory is bounded `calendarView/delta`, so it holds
occurrence ids (`{master}_YYYYMMDDTHHMMSSZ` / `_YYYYMMDD`) and PATCHes,
RSVPs and time-moves them. The mock answered 400 for all three. Google
instance PATCH was 400 too. bifrost Google uses only `singleEvents=true`.

## Model (shape A: sparse per-slot patch on the master)

- `Event::overrides: BTreeMap<Stamp, EventOverride>`, keyed by the
  slot's `Stamp` (UTC start of the GENERATED occurrence, or its date
  label). A DAV RECURRENCE-ID resolves through the occurrence's civil
  aliases; two inputs claiming one slot are refused.
- `EventOverride` holds a value only for a field a write explicitly
  assigned: `start` (+ written clock in a gap), `end` as an instant or a
  nominal duration, `subject`, `body_text` / `location` with explicit
  clear, a whole `attendees` replacement, per-address participant
  statuses, `reminders`. Unset fields inherit LIVE from the master.
  `body_preview` follows the effective body.
- An override is never dropped because it equals the master. It leaves
  only by explicit removal: JMAP patch removal, DAV detached VEVENT
  absence in a whole-resource PUT, delete of the occurrence (which
  removes it and adds the EXDATE atomically), or slot pruning.
- A slot has one state: inherited, overridden or excluded.
- Pruning: any series-reshaping write (rule, start, zone, all-day kind,
  written clock), every surface plus change scripts, drops overrides
  and exclusions whose slot the new series no longer generates, inside
  the same mutate. The effective interval of every surviving override
  is validated before the write commits (refused, not pruned).
- Participant statuses: an RSVP from an address absent from the slot's
  effective list is discarded; a status is pruned when its address
  leaves the slot's effective list.
- A new override for a slot the series does not generate is refused (no
  RDATE).
- An override may not switch all-day kind.

## Reads

- One expander window helper: suppress overridden base slots before any
  range filter, scan overrides independently of the base seek, merge by
  effective start with an id tiebreak, Google's cap applied after the
  merge. Every range read uses it.
- Graph: an overridden row is `type: exception`, keeps `seriesMasterId`
  and `originalStart` (the slot), carries no `recurrence`. The instance
  id survives a time move, so frozen delta rounds see one changed row.
- Google: instance GET, PATCH response and `singleEvents` rows share
  one effective serializer, `originalStartTime` from the slot.
- CalDAV: master VEVENT plus one RECURRENCE-ID VEVENT per override
  (RECURRENCE-ID from the generated occurrence's first civil reading in
  the series zone; `Z` for UTC; DATE for all-day), one serializer for
  GET / REPORT / the PUT ETag test. calendar-query pairs properties and
  time per VEVENT: master properties vs surviving base occurrences,
  each detached VEVENT vs its effective interval. `raw_ical` keeps its
  own path, and its malformed-body fallback keeps base-series timing.
- JMAP: `recurrenceOverrides` carries patches beside exclusions.
  `CalendarEvent/query` text searches master plus live overrides
  (series-level, documented).
- `raw_ical` gets no write guard: it stays a DAV-only response
  override independent of structured state, exactly as for master
  edits today.

## Writes

- Graph PATCH on an instance writes the override; RSVP on an instance
  writes the slot's participant status; DELETE removes override + adds
  EXDATE. A time move must stay strictly between the previous and next
  occurrence days (`ErrorOccurrenceCrossingBoundary`). The role check
  runs on the series' calendar first.
- Google PATCH on an instance writes the override. Instance `/move`
  stays refused.
- CalDAV PUT whose only VEVENT carries RECURRENCE-ID is refused. A
  single-master PUT replaces the resource (drops overrides).
- JMAP whole-map `recurrenceOverrides` replacement drops patches;
  entries other than exclusions stay refused until link 2.

## Chain

- Link 1 (landed): model, pruning (edits and exclusions of vanished
  slots, `settle_overrides(before)` on every event write), expander
  merge, Graph + Google reads and writes, CalDAV + JMAP read
  projections and query pairing. Review findings applied: an RSVP equal
  to the inherited answer is still recorded on the slot; the Graph
  boundary check runs only when the start moves; JMAP emits `duration`
  only for a pinned end. Google start-only PATCH pins the end, as
  Google's own master PATCH does (ruling). DST fold-side spelling filed
  in TODO.md (pre-existing for single events). bifrost#18 filed (JMAP
  mapper refuses modified overrides).
- Link 2: CalDAV PUT ingest of detached VEVENTs (diff vs generated slot
  and prior state, equal values keep their prior inherit / explicit
  state), JMAP `recurrenceOverrides` patch writes (resolved through slot
  lookup), TOML / Lua authoring of overrides.
- Residue in TODO.md: Google unexpanded-lane exception rows with a
  withdrawal history (no consumer drives it).
