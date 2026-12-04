# CALLAST chain

Item: the last calendar entries in TODO.md plus Gmail `CATEGORY_*`.
Spar session 01a23e7f-91c9-79d2-a465-ce854eb89b62 (codex, review).

## Link 1 (landed)

- One UNTIL cutoff: `Until::lowered` lowers a timed floating bound to
  `last_instant` floored to the second, as a DATE bound already did, so
  the served UTC `UNTIL` (CalDAV, Google) equals the expander cutoff.
  Oslo autumn 02:30 lowers to the second 02:30 (01:30Z); a spring-gap
  02:30 to 00:59:59Z. A floating DTSTART keeps its civil UNTIL.
- VALARM stored whole (`Reminder::ical`), served verbatim; refusals only
  for what JMAP derives (one TRIGGER, at most one token ACTION) and for
  unparseable lines / nested components. RFC per-action completeness is
  deliberately not enforced.
- Later-fold instants: accepted wire limitation, documented in the
  CalDAV "DST folds" and JMAP "Durations" sections, comments at the
  emit sites.

## Link 2: RDATE

bifrost writes `RDATE:` lines on CalDAV PUT
(`research/bifrost/crates/caldav/src/ical.rs`, recurrence emit) and
reads them on Google. Starting positions from the spar:

- A series is the union of DTSTART, RRULE slots and explicit RDATE
  inclusions, deduplicated before exclusions; COUNT and UNTIL govern
  only the RRULE part. An RDATE-only series (no RRULE) is a series.
- Each inclusion needs a stable slot identity, so instance ids,
  occurrence edits, deletes (exclusion) and Graph delta agree.
- Decide the supported forms (DATE, DATE-TIME UTC / TZID / floating
  per DTSTART kind) and refuse `VALUE=PERIOD` unless its per-instance
  span is modelled.
- Acceptance: every supported RDATE form drives REPORT from the served
  body, raw authored fixtures included (today a raw body with RDATE
  falls back to structured timing).
- JMAP: an extra slot is a `recurrenceOverrides` key with `{}`; land
  the write inverse in the same link (the writer today refuses unknown
  slots and empty patches). Define removal of such a key.
- Google: `RDATE:` lines on read and write (bare values, matching the
  EXDATE treatment and bifrost#12).
- Graph: serve the full expanded set through `calendarView` and delta
  with ordinary occurrence ids; omit the master's `recurrence` when no
  Graph pattern says the whole schedule (an RDATE redundant with the
  rule does not suppress it). Scalar writes keep the inclusions; a
  timing or recurrence write whose effect on them is undefined fails
  atomically.

## Link 3: Gmail categories

bifrost resolves a `CATEGORY_*` label learned from `labels.list` for an
explicit flag Add / Remove (`flags.rs` `user_label_id_from_flag`) and
leaves categories untouched on an exact Set. The mock never lists them
and refuses them on write, so none of that is exercised.

- `labels.list` always lists `CATEGORY_PERSONAL`, `_SOCIAL`,
  `_PROMOTIONS`, `_UPDATES`, `_FORUMS` as system labels.
- Per-message membership in its own Email field (not a keyword: IMAP
  and JMAP must not see it), authorable in TOML and Lua.
- At most one category per message; adding one replaces the previous.
  Every modify form accepts them; history reports the label delta.
