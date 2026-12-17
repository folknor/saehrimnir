# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-1 IMAP partial body FETCH is not parsed

- Status: verified (client side in bifrost, parser read in the mock).
- The client reads raw bodies in chunks: `UID FETCH <uid>
  (BODY.PEEK[]<0.4194304>)`, then later ranged chunks, expecting
  `BODY[]<0>` replies (`research/bifrost/crates/imap/src/account/scripted/blob.rs`,
  `account/blob.rs`). A whole `BODY.PEEK[]` is still used for small
  messages.
- The mock's `parse_fetch_attrs` / `parse_part_section` only accept
  `BODY[]`, `BODY.PEEK[]` and `BODY[section]` with no `<origin.count>`
  suffix, so the first ranged read most likely replies `BAD`.
- The raw-read test (`uid_fetch_body_peek_always_carries_uid` in
  `tests/imap.rs`) pins only the whole-body form.
- Footprint: `src/imap.rs`, `tests/imap.rs`, `reference/ratatoskr-imap-surface.md`.

### B-2 Graph directory search ignores `$search`

- Status: unverified.
- The client's directory search (`research/bifrost/crates/graph/src/account/contacts.rs`)
  sends an advanced `$search` with `ConsistencyLevel: eventual`, and only on
  an unsupported-query rejection retries with a `startswith` `$filter`.
  `list_users` reads only `$filter`, so a `$search` returns every account
  unfiltered.
- The client treats a 403 as a real `NoPermission` error (unlike Google,
  where an unauthorized directory is empty). Decide whether the mock should
  be able to stage a tenant without directory read.
- Footprint: `src/graph/profile.rs`, `tests/graph.rs`, `reference/ratatoskr-graph-surface.md`.

### B-3 EWS public calendar and contact folders

- Status: unverified.
- The client now has `ews/calendar.rs` and `ews/contacts.rs` (plus
  `calendar_public.rs`, `contacts/public.rs`): `FindItem` with a
  `CalendarView` start / end window, or a contacts `Restriction`
  (`Contains`) with `IndexedPageItemView` paging, then `GetItem` with
  calendar / contact property shapes.
- `src/ews` handles neither `CalendarView` nor `Restriction`. The surface
  doc now lists this as out of scope. Confirm the client reaches these
  only over public folders, then decide scope.
- Footprint: `src/ews/`, `tests/ews.rs`, `fixtures/ews-*.toml`, `reference/ratatoskr-ews-surface.md`.

### B-4 Google Calendar event search `q=`

- Status: unverified.
- The client searches events with `events?singleEvents=true[&showDeleted=true]&orderBy=startTime&q=...`
  (`research/bifrost/crates/google/src/account/calendar.rs`). No `q`
  handling was found in `src/gcal`, so the search probably returns the
  unfiltered range.
- Footprint: `src/gcal/events.rs`, `tests/gcal.rs`, `reference/ratatoskr-gcal-surface.md`.

### B-5 Gmail `batchDelete` refusal fallback and `batchModify` 404 bisect

- Status: unverified.
- The client falls back to a TRASH patch when `batchDelete` is refused,
  and bisects a `batchModify` that 404s (`research/bifrost/crates/google/src/account/mutation.rs`),
  up to 1000 ids per request. Check whether the mock can stage the refusal
  and the 404 that drive these paths, and what it returns for a batch
  naming an unknown id.
- Footprint: `src/gmail/mail.rs`, `tests/gmail.rs`, `reference/ratatoskr-gmail-surface.md`.

### B-6 JMAP search-filtered `Email/query`

- Status: verified by the reference agent against the client (known gap).
- The client issues search-filtered `Email/query`; the mock answers
  `unsupportedFilter`. Listed in the jmap-surface table already.
- Footprint: `src/jmap.rs`, `tests/api.rs`, `reference/ratatoskr-jmap-surface.md`.

## Test gaps

### B-7 JMAP empty `createdIds` on send paths

- Status: unverified.
- The client now sends `createdIds: {}` on its send paths and reads the
  `submit0` entry of the echoed map as evidence of what was created
  (`research/bifrost/crates/jmap/src/sync/pim/submission.rs`). The mock
  echoes `createdIds` iff the request carried one, so this probably works.
  Pin that exact shape with a test.
- Footprint: `tests/submission.rs`.

### B-8 Graph contact photo read on every open

- Status: unverified (doc fixed).
- The client GETs `photo/$value` on every contact open: 404 means no
  photo, any other failure or a non-image body is a photo outage. The
  mock's 404 for no photo matches. Check there is a test for the no-photo
  404 and for a URI-only photo.
- Footprint: `tests/graph_contacts_model.rs`.

### B-9 `BifrostSendDraft` marker string

- Status: unverified.
- `tests/graph.rs` still carries `Name BifrostSendDraft` as a wire
  property name (const and assertion). Check the client still sends that
  exact property.
- Footprint: `tests/graph.rs`.

## Unverified claims (reworded, not checked)

Each of these now reads as client behaviour with its original content.
Check against `research/bifrost` and fix or delete. Grouped by footprint.

### B-10 IMAP claims

- The inventory FETCH attribute list `(UID FLAGS ENVELOPE RFC822.SIZE
  MODSEQ)`: no literal match found in `crates/imap/src/account/inventory.rs`
  or `hydration.rs`.
- The UID SEARCH criteria set the client sends.
- Footprint: `src/imap.rs`, `tests/imap.rs`, `AGENTS.md`, `reference/ratatoskr-imap-surface.md`.

### B-11 Graph claims

- `$batch` write set (PATCH / DELETE / POST move).
- Reaction clear tolerates 404 but not 501.
- Cached etags and `If-Match`, RSVP shape, `canEdit` read as write
  capability, "reads in UTC" on PATCH.
- Footprint: `src/graph/`, `tests/graph.rs`, `AGENTS.md`, `reference/ratatoskr-graph-surface.md`.

### B-12 JMAP claims

- The client refuses a re-served mailbox anchor.
- `sessionState` vs session `state` equality.
- The `Thread/changes` comment in AGENTS.md says the delta cycle walks
  `Email/changes` / `Mailbox/changes` (not checked directly).
- The unfiltered inventory / anchor walks, `maxDelayedSend` gating
  scheduled send.
- `tests/jmap_calendar.rs`: the old "re-filters the time range
  client-side" claim was dropped; `calendar_ops.rs` says only cancelled
  events are filtered client-side. Check the mock's coarse overlap test is
  still good enough.
- Footprint: `src/jmap*.rs`, `src/jmap_calendar/`, `tests/api.rs`, `tests/jmap_calendar.rs`, `AGENTS.md`, `reference/ratatoskr-jmap-surface.md`.

### B-13 CalDAV / CardDAV claims

- The four CalDAV event-search legs.
- The scheduling PROPFIND walk (single-prop, Depth 0).
- `MOVE` with fallback to PUT-then-DELETE only on 405 / 501.
- The sync-token use.
- The vCard tokenizer message.
- Footprint: `src/caldav/`, `src/carddav/`, `tests/caldav.rs`, `tests/carddav.rs`, `AGENTS.md`, `reference/ratatoskr-caldav-surface.md`, `reference/ratatoskr-carddav-surface.md`.

### B-14 EWS claims

- The public-folder write set (UpdateItem / DeleteItem / MoveItem forms).
- Public folders polled rather than subscribed.
- Footprint: `src/ews/`, `tests/ews.rs`, `AGENTS.md`, `reference/ratatoskr-ews-surface.md`.

### B-15 Gmail claims

- `batchModify` request shapes; "reads no body from batchModify".
- Footprint: `src/gmail/`, `tests/gmail.rs`, `reference/ratatoskr-gmail-surface.md`.

## Docs

### B-16 Stale source headers in reference docs

- `reference/ratatoskr-jmap-surface.md` and `reference/fixture-format.md`
  cite `crates/jmap/src/...` in "Source:" lines beside
  `<ratatoskr>/crates/jmap/...` paths; unclear whether ratatoskr's old
  crate or bifrost's is meant. The imap and graph surface docs carry
  "Distilled from `<ratatoskr>/crates/...` 2026-05-06" headers that are
  likely stale. Reword so no drifting path or date is hard-coded.
- Footprint: `reference/ratatoskr-jmap-surface.md`, `reference/fixture-format.md`, `reference/ratatoskr-imap-surface.md`, `reference/ratatoskr-graph-surface.md`.

### B-17 Remaining "the client" density

- Several dozen "the client" mentions remain across `src/` and `tests/`,
  judged explanatory by the agents but not each re-verified. Sweep once
  the per-protocol items above have landed.
- Footprint: all of `src/` and `tests/` (run last, alone).
