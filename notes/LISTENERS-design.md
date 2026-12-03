# LISTENERS chain: next link

The first link landed the shared listener plumbing (`src/listener.rs`),
the `main.rs` bind table, RFC 6750-classified bearer refusals, the
`/test/requests` eviction header, Gmail Pub/Sub gated on mail-bearing
transitions, and the Gmail cursor eviction floor. What follows is the
part of the item that could not land there, with the design the spar
(codex session 01a23d62-e636-70b0-bdff-ea1c695a9e48) converged on.

## 1. bz saehrimnir#7 barrier: "hold page N until history.list has been served"

Fixture shape: `AnnounceTrigger` gains an optional `hold_until`
(request-line prefix, same spelling as `before`), loaded and validated in
both TOML and Lua (`src/fixture.rs`, `src/lua.rs`,
`reference/fixture-format.md` "Request-ordered change triggers").
Reject a `hold_until` that also matches `before` (self-hold can only time
out).

Mechanism, with the correctness points the spar established:

- **One ordered section.** Today `fire_for_request` bumps the `nth`
  counter under one mutex and applies the step later under the cursor
  mutex, so two concurrent matches can claim successive steps and apply
  them in reverse. Counting, the cursor commit and barrier registration
  must be one ordered operation with an explicit lock order
  (cursor, then counters, then barrier registry; fixture write guard
  inside the commit as today) and no guard held across the wait.
- **Arm inside the commit, before push fan-out.** Registering after
  `advance_change_cursor` returns misses a fast `history.list` that
  completes in between. Arming before the commit admits a read that
  snapshotted the old fixture. So the waiter is installed, with the
  announced account(s) and the committed per-account Gmail watermark,
  after `record_transition` and before `emit_state_advance`.
  Completions are latched, so one that lands before the held request's
  first poll still counts. A cursor mismatch, an exhausted script or a
  failed mutation installs no waiter.
- **Release predicate is protocol-semantic, not path + completion.** A
  matching path that completed proves nothing: another account's read of
  `/users/me/history`, a 404, a `startHistoryId` at or past the announced
  record, a `historyTypes` filter excluding it, or a Lua override
  answering 2xx without the record. The Gmail history handler
  (`src/gmail/mail.rs`) must REPORT what it served: resolved account,
  reset epoch, and the record ids that survived filtering. The barrier
  releases only on a served set containing the announced record with a
  change of a requested type. So the hook lives in the handler, not the
  middleware.
- **Reset cancels.** `POST /test/fixture/reset` must cancel waiters of
  the old epoch and stop pre-reset completions or delayed triggers from
  satisfying or mutating the replay.
- **Outcome is assertable.** `released` / `timeout` / `reset`, each its
  own correlated request-log row naming the held request (the file sink
  is append-only, so do not rewrite the held row). The fixed failsafe
  timeout releases fail-open, but loudly, so a race gate can assert the
  release was `released`. The `ANNOUNCE` row is documented today as
  immediately ahead of the request's own row; write the pair before
  parking, or document correlation instead of adjacency.
- **Which listeners satisfy it.** Graph, Gmail, gcal and People run the
  request tap; JMAP, DAV and EWS do not. State it.
- **The ceiling.** Release proves the response was BUILT, not that the
  consumer received, decoded and applied it. A gate needing "consumer
  applied the change before page N" needs a consumer-side ack; say so in
  `src/announce.rs`' module docs.

## 2. bz saehrimnir#7 stale inventory

A destroyed object keeps appearing in inventory listings for a bounded
window after the feed retracted it. Lives in the listing handlers
(`src/gmail/mail.rs` messages/threads list, `src/graph/mail.rs` folder
message list). Rules: apply stale visibility BEFORE sorting and paging;
keep it out of the change feed and out of every mutation / single-get
lookup; make it lifetime-aware for reissued ids (never list a retired
snapshot and its live replacement under one wire id). Check the
consuming gate against research/bifrost `crates/sync/src/backfill/`
(its runner documents `LiveSupersedes` as deliberately unpopulated and
consumers as tolerating repeated Created).

## 3. Gmail per-message historyId

Every message / thread body carries the account head
(`Fixture::gmail_history_id`); bifrost reads a message's `historyId` as
its `ServerVersion` (research/bifrost
`crates/google/src/account/inventory.rs`), so one edit moves every
message's version. `Fixture::email_modseq` is the right counter space
but NOT the right value: it advances from email `presence`, and a
mailbox role change can produce `email_label_changes` with no presence
change, so a Gmail-visible label move would leave the version unchanged.
Needs a per-email Gmail version that also advances on derived label
changes, kept outside the ring like `email_modseqs`, read at the
`message_value` call site in `src/gmail/mail.rs`. `messagesAdded`
snapshots keep the record id.

## 4. JMAP bearer challenge

`routes::enforce_bearer` (`src/routes.rs`) still answers every class 401
with a bare `Bearer` challenge. `BearerFailure` serializes as its
message, so the call site compiles unchanged; it should apply
`failure.apply(...)` like the other listeners.

## 5. `SharedHandles::for_test` baseline

TODO.md entry stands: one constructor capturing the baseline at load,
every router reusing it, every `AppState::for_test` caller moved. Needs
the test files that are other agents' this round.

## Link 2 implementation

Built both halves of bz saehrimnir issue 7, JMAP bearer classification,
and Gmail per-message historyId. The integration tests exercise both
fixture formats, positive and negative history releases, reset and
replay, Graph tombstones and tokenless inventory, Gmail hydration,
snapshot expiry and id reuse, and a derived Gmail label version.

Decisions made in this link:

- A hold requires a response containing the committed record for
  every account with Gmail history from that step. A step with no
  Gmail history can only time out or be reset. This keeps one
  account's history response from proving another account saw its
  record. The failsafe is five seconds. Reset cancels a held request
  with a protocol-shaped 409 so its handler cannot act on the replay.
- Correlate barrier outcomes and held requests by process-monotonic id
  because concurrent requests can log between the ANNOUNCE and HTTP
  rows. The log keeps the outcome as its own row.
- A change step's optional stale_inventory_transitions counts account
  transitions starting at the retirement. This gives the harness a
  deterministic expiry without page retries consuming the window.
  Snapshot rows use the retired lifetime's placement. They expire
  when the owning account reaches the cutoff or a live reissue
  supersedes the id. Reset restores the baseline.
- Tokenless Graph folder delta is a listing for this purpose. Bifrost's
  Graph inventory lane in crates/graph/src/account/inventory.rs
  enumerates that route. Latest and tokened delta still exclude stale
  rows, including the fallback after an unrecognized cursor. Gmail
  inventory in crates/google/src/account/inventory.rs hydrates listed
  ids individually, so its subsequent GET can already return 404.

No open design decision was handed back. The implementation is
uncommitted: the full shared gate stopped on a non-ASCII en dash in
the CALRES design note. Cargo tests and all-target Clippy passed.
The two completed TODO entries were removed in the mixed working
copy of TODO.md.

## Next link

Move the for_test baseline to the shared construction point and
migrate the router test callers together. Drop the unused third
TokenStore::mint argument and migrate its test call sites in the same
wide-footprint cleanup, when the test files are free. These two items
remain in TODO.md. Delete this plan when that last link lands.
