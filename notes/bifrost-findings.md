# Findings from the bifrost-reference cleanup

Six agents rewrote the repo's bifrost mentions as client / wire behaviour
and checked the claims they could against `research/bifrost`. These are
everything they reported, as work items. "Verified" means the reporting
agent (or the orchestrator) looked at both sides; "unverified" means it was
reported from a grep or a partial read and needs checking before work.

Each item names the files it would touch, so items with disjoint footprints
can run side by side.

## Mock divergences (code)

### B-6 JMAP search-filtered `Email/query`

- Status: verified by the reference agent against the client (known gap).
- The client issues search-filtered `Email/query`; the mock answers
  `unsupportedFilter`. Listed in the jmap-surface table already.
- Footprint: `src/jmap.rs`, `tests/api.rs`, `reference/ratatoskr-jmap-surface.md`.

### B-37 Gmail Lua hooks cannot select a reason for HTTP 403

- A quoted `"403"` in a Gmail callback always produces `forbidden`.
  A symbolic status such as `insufficientPermissions` selects that
  reason on HTTP 400. This prevents a fixture from staging the other
  fallback reason or a structured 403 such as `domainPolicy` that the
  client should treat as a failure.
- Footprint: `src/gmail/mod.rs`, `src/lua.rs`, `tests/gmail.rs`,
  `reference/ratatoskr-gmail-surface.md`.

### B-30 EWS public mail FindItem ignores mail walk controls

- The client's public mail walker sends received/created-time restrictions,
  numbered/un-numbered article-window restrictions, ascending sort order
  and indexed page size and offset
  (`research/bifrost/crates/graph/src/ews/ops.rs`). Its parser reads the
  server's next offset on non-final pages.
- The mock's mail lane enumerates the full folder in fixture order and
  always marks the result final, regardless of those controls. This leaves
  bounded and multi-page public mail polling untestable at the wire.
- Footprint: `src/ews/mod.rs`, `tests/ews.rs`,
  `reference/ratatoskr-ews-surface.md`.


## Test gaps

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
