# TODO

Running task list, ordered by what ratatoskr is actively waiting on.
Per-protocol design notes live alongside in `reference/`; this file just
tracks what's next. Landed work is described in `CLAUDE.md` "Status".

## Priority (no particular order)

Concrete next-up items lifted above the per-protocol backlogs.

From the ratatoskr A5 / B8-groups gap report:

- **[done] B8-groups OData type-cast twins.** `/groups/{id}/
  transitiveMembers[/microsoft.graph.user]` and
  `/me`- / `/users/{id}`-`/memberOf/microsoft.graph.group`. All-pass
  in v0 (no nested groups; single member type). See CLAUDE.md.
- **[done] Graph shared-mailbox `/users/{id}` per-message twins.**
  Already implemented; pinned with tests (single-message GET,
  `$value`, `$batch` sub-requests, calendarView).
- **[done] IMAP NAMESPACE + MYRIGHTS/GETACL + `#user/` shared
  folders.** Fixture `[[acl]]` grants + other-users namespace read
  path. See CLAUDE.md "IMAP" + `reference/ratatoskr-imap-surface.md`.
- **[done] EWS SOAP + Autodiscover (A5b).** New listener
  (`src/ews/`, `--ews-port`): Autodiscover GetUserSettings,
  FindFolder / FindItem / GetItem over `[[public_folder]]` /
  `[[public_item]]`, and Subscribe / GetStreamingEvents /
  Unsubscribe streaming push wired through `PushHub`. See
  CLAUDE.md "EWS" + `reference/ratatoskr-ews-surface.md`. Follow-ups
  below.
- **[done] Shared mailboxes / public folders, uniform surface.**
  POX Autodiscover (`AlternativeMailboxes` projection); the EWS
  router co-mounted on the Graph listener (the harness has no EWS
  endpoint variable); `is_personal = false` accepted by the loader
  and projected onto the JMAP session's `isPersonal`;
  `[[public_folder]] folder_class` + `effective_rights`;
  `[[public_item]] body_html` + `[[public_item.attachment]]` served
  by `GetItem` / `GetAttachment`; IMAP shared-folder writes gated on
  the granted RFC 4314 rights rather than blanket-refused.
  `fixtures/shared-rights.toml` stages read-only and writable
  shared folders side by side.

- **[done] ACL mutation + push across namespaces.** Change-script
  `acl_grant` / `acl_revoke` ops (both loaders, plus a Lua
  `acl({...})` static builder so a Lua scenario can revoke what it
  declared) routed through the same `Fixture::mutate` path as every
  other op, advancing the owner's *and* the grantee's state token;
  `fixtures/imap-acl-lifecycle.toml` stages the mid-session grant
  and revoke a consumer needs to gate shared-mailbox lifecycle.
  Graph subscriptions classify their `resource` into a
  `PushNamespace` (personal / shared / public): a `users/{id}/...`
  resource binds to that principal's account, and a public-folder
  resource is excluded from the fan-out (recorded on
  `GET /test/push/graph/excluded`) instead of firing alongside the
  personal ones. `fixtures/push-namespaces.toml` stages personal +
  shared + public together.

The A5 / B8 report is now cleared. EWS follow-ups (only when
forced): EWS write ops (CreateItem / UpdateItem / DeleteItem),
SyncFolderHierarchy / SyncFolderItems delta, a held-open long-poll
`GetStreamingEvents`, the POX discovery cascade (SRV / CNAME /
redirect responses - only the direct POST is served), enforcement of
`EffectiveRights` (reported, not enforced - there is no write
surface), and Lua builders for the
public-folder tables (TOML-only today). Tighten
`reference/ratatoskr-ews-surface.md` against the real ratatoskr EWS
client when that integration lands (the doc was authored from the
EWS schemas + gap report, not a client citation).

## From the Gmail bulk-mutation slice

Landed: the fixture identity digest
(`GET /test/fixture/identity`), the Gmail archive / zero-container
reconciliation, and coverage of the previously-untested `batchModify`
/ `batchDelete` paths. Lateral findings from that work:

- **[done] JMAP `Email/set` could empty `mailbox_ids`.** Fixed in
  `apply_email_patch`: every shape that lands on an empty
  `mailboxIds` (full replace with `{}` or an all-`false` map, and
  `mailboxIds/<last-one>` set to `null` or `false`) is now a per-item
  `invalidProperties` `SetError`, applied to a clone so the refusal
  leaves no partial mutation, no state bump, and no transition.
  `Email/set` create and `Email/import` take the same rule (RFC 8621
  §4.6 requires the new Email to name a Mailbox). Deliberately the
  OPPOSITE of the Gmail fallback-to-archive, and the contrast is
  documented at both decision sites plus in the two surface notes;
  IMAP (`EXPUNGE` destroys) and Graph (always one non-empty parent)
  were already correct.
- **`apply_gmail_label` silently ignores unknown label ids.**
  `src/gmail/mail.rs`. Anything without a `Label_` prefix that is not
  a known system label is dropped on the floor; real Gmail 400s on an
  invalid label id. The `INBOX` / `TRASH` / `SPAM` add case is now
  refused (a fixture gap that would silently misplace a message), but
  a typo'd `Labl_work` or a Gmail category label
  (`CATEGORY_PERSONAL`, which the mock does not model) is still a
  silent no-op. Tighten once a fixture cares, or once a consumer
  starts driving category labels.
- **`fixtures/gmail-threads.lua` declares no junk mailbox.** Any
  future exclusive-container gate pointed at it would see `remove
  SPAM` as a no-op that passes for the wrong reason.
  `fixtures/gmail-bulk-move.lua` exists partly to avoid that; fold
  the two if the thread fixture ever needs spam coverage.

Defects surfaced while landing earlier slices, none in their scope:

- **IMAP COPY / MOVE cannot target a shared mailbox.** Target names
  resolve only in the authenticated account's personal namespace, so
  a `#user/<owner>/...` destination (e.g. archiving a message inside
  a shared folder to the owner's Archive) replies `NO [TRYCREATE]`.
  Resolving it means classifying the target by owner: same owner as
  the selection is a plain in-account copy; a different owner stays
  `NO [CANNOT]` until COPY can mint a target-owned email.
- **IMAP COPY / MOVE check `i` on the source, not the destination.**
  RFC 4314 puts COPY's `i` right on the destination mailbox, and
  RFC 6851 makes MOVE need the union of the STORE, COPY and EXPUNGE
  rights. The gate checks the selected source, so a read-only shared
  source over-refuses with `NOPERM`. Over-refusal only, no
  mis-write; fix together with the item above.
- **The Graph co-mount bypasses bearer enforcement.** Merging the EWS
  router into the Graph listener puts the EWS routes outside Graph's
  bearer middleware. That is correct for EWS itself (accept-all by
  design), but it means a fixture with `[oauth] enforce = true` has
  an unauthenticated hole on the Graph port: a request to an EWS path
  there skips the enforcement every other Graph route applies. Decide
  whether the merged routes should carry their own enforcement layer,
  or whether the co-mount should be gated off when enforcement is on.

## From the 2026-05-10 multi-agent review (today's slice)

Findings from a four-agent (bugs / security / perf / arch) sweep of
the four commits in today's slice (`2aff7e6..bb2ecef`: JMAP
calendar, cross-protocol raw_bytes + slow-paging, People API,
Google Calendar). Only items that need work end up here.

### Eventually (only when something forces it)

- **[perf] `CalendarEvent/changes` re-walks the change_log per
  calendar.** `src/jmap_calendar.rs:279-304`. O(C*T) where
  C = calendar count and T ≤ 256. Fixtures have ≤ ~10 calendars
  today; ~2,560 string compares per request is fine. Worth a
  `delta_since_any` helper if a fixture grows >50 calendars.
- **[perf] `Cow<str>` raw_bytes path always clones.**
  `src/jmap.rs:917-920`. The Owned arm calls `.to_string()` on
  an already-borrowed `&str`. `Cow::Borrowed(raw)` would work.
  Cleanup, not a hot path.
- **[arch] Three near-identical `mod.rs` files for the
  Google-family listeners.** `src/{gmail,gcal,people}/mod.rs`
  duplicate ~70 lines each (bearer middleware, `log_request`,
  `serve`, Google-shape `error`, `not_implemented`, `ok_json`).
  Threshold of three is met. Extract a
  `crate::http_listener::serve_with_shutdown` +
  `bearer_middleware<F>` + `google_error` once a fourth
  Google-shape listener appears (Drive resumable uploads is the
  next candidate).
- **[arch] `main.rs` listener wiring is 8x repetitive.**
  `src/main.rs:34-289`. Each new listener edits bind + sentinel
  entry + spawn + drain. Past the tipping point. Build a
  `Listener { name, port, factory }` table once Drive / EWS land.
- **[arch] `src/jmap_calendar.rs` is a flat 800-line file.**
  Defensible at v0 (single resource family); split into
  `src/jmap/calendar/{mod,jscalendar,set,changes}.rs` if it grows
  another resource (e.g. `Calendar/set`, `ParticipantIdentity`).
- **[arch] `_arc_keepalive` dead helpers.** `src/gcal/mod.rs:167`,
  `src/people/mod.rs:168`. Copied from a gmail import-warning
  workaround that no longer applies. Delete.
- **[arch] JSCalendar participant id scheme is positional
  (`org`, `att1`, `att2`, ...).** `src/jmap_calendar.rs:225`.
  Removing one attendee from a fixture renumbers everyone after
  it. JSCalendar permits arbitrary participant ids; key on a
  stable hash of email instead. Same shape as the `loc1`
  hardcode for locations (latent because we only ever emit one).
- **[bugs] `parse_iso8601_duration` silently drops year and
  month-`M` components.** `src/jmap_calendar.rs:691-734`. `'Y'`
  and pre-`T` `'M'` fall into the catchall arm; `buf` keeps
  growing across the next valid suffix. `"P1Y2M3D"` parses to
  123 days. v0 fixtures don't author year/month durations, so
  the failure is silent miscalculation rather than rejection.
  Reject unknown suffixes once a fixture wants them.
- **[bugs] gcal POST/PATCH/DELETE accept mutations regardless of
  `accessRole`.** `src/gcal/events.rs:269-405`. Hidden today
  because `serialize_calendar` hardcodes `accessRole: "owner"`
  on every calendar. Once the fixture format grows a per-calendar
  role, mutations on `reader` / `freeBusyReader` calendars will
  silently succeed. Pair the unhide-fix with the schema change.
- **[bugs] People `serialize_person` hardcodes
  `metadata.deleted: false`.** `src/people/contacts.rs:232`.
  Becomes wrong the moment any tombstone path lands; harmless
  until then.
- **[security] People `_person_fields` / `_read_mask` silently
  ignored.** `src/people/contacts.rs:55-60`. Real Google enforces
  field-mask; the mock always emits the full Person shape. Mock
  is more permissive than reality, which can hide a
  client-side bug where an over-broad request passes mock CI but
  fails in prod. Document in the People surface notes; reject
  unknown fields if a fixture cares.

## From the 2026-05-10 multi-agent review (earlier slice)

Findings from a four-agent sweep of `8f7798c..7602fdb` (RwLock +
change_log, JMAP `Email/set` + `Mailbox/set`, IMAP `UID STORE` /
`COPY` / `EXPUNGE`, Graph calendar mutations + delta, Graph
contacts + delta, change-script pipeline + `/test/fixture/{step,
reset}`, latency knob, stable request log, OAuth-enforced fixture,
CalDAV listener, TOML `[[change]]` projection, `body_raw_bytes`
escape hatch).

### Eventually (only when something forces it)

- **[security] CalDAV iCal / XML parsers are O(n·m) on
  adversarial input.** `caldav/xml.rs::find_tag_open` /
  `find_tag_close` advance one byte per `<` and re-scan the
  suffix. Not exploitable for ReDoS (no backtracking) but a
  single PROPFIND can pin one core for tens of ms on a 2MB
  body. Acceptable for a loopback test mock.
- **[perf] `RequestLog` retains rich `serde_json::Value` per
  entry with cap = 100_000.** Multi-hundred-MB steady-state
  heap even when no test reads it. Drop cap to 10_000 or let
  fixtures override.
- **[perf] `LatencyKnob::sleep_for` is `async` even on the
  empty-knob path.** Saves the `tokio::time::sleep` call but
  not the await-state-machine churn. Marginal.
- **[perf] CalDAV `xml::escape` and `ical::escape_text` build
  a fresh `String` char-by-char.** Fine for fixture-sized
  bodies; swap to a byte-find fast path that pushes
  unescaped runs in slices once 10MB CalDAV bodies show up.
- **[perf] `caldav::dispatch` clones the path string at
  entry.** `src/caldav/mod.rs:106`. One allocation per
  request; trivial.
- **[perf] `caldav::wrap_responses` builds parallel
  `event_hrefs` / `event_props` / `entries` Vecs**
  (`src/caldav/mod.rs:331-344`) where one streaming push into
  the output buffer would suffice.
- **[perf] `imap::mailbox_counts` builds a `Vec<&Email>`** to
  count exists / unseen; could be two iterator counts.
- **[arch] `LatencyKnob::lookup` is `pub` and used only by
  internal callers.** Could be `pub(crate)`.
- **[arch] `shared::SharedHandles::for_test` builds its own
  `baseline` from a read of the live fixture.** Tests that
  hit `/test/fixture/reset` would rewind to whatever the
  fixture happened to look like at handle construction, not
  the post-load image. No test trips this today; flag for
  when one might.
- **[arch] `body_raw_bytes` doc lives in three places**
  (`reference/fixture-format.md`, the `Email::raw_bytes` field
  doc, the IMAP render doc). Consolidate onto the field
  doc-comment when next touched.

## From the 2026-05-09 multi-agent review

Findings from `de89827..3b87085`. Walk-backs, verified-correct
invariants, and accepted trade-offs are recorded as inline
comments at the relevant code sites; only items that need work
end up here.

### Eventually (only when something forces it)

- **[security] WWW-Authenticate header is bare `"Bearer"`.**
  Documented in `src/oauth.rs::unauthorized`. Lift to the full
  RFC 6750 form when an interop test or pedantic OAuth client
  points at the mock.
- **[security] FNV-1a body fingerprint in OAuth tokens is
  reversible.** Documented in `src/oauth.rs::fnv1a64`.
  Acceptable for a loopback-bound mock; revisit if the listener
  ever binds non-loopback.
- **[security] All `/test/*` routes are unauthenticated.**
  Documented in `src/routes.rs::router`. Acceptable while
  `main.rs` only binds 127.0.0.1; gate behind `--enable-admin`
  or a Unix socket if a non-loopback bind ever lands.
- **[security] All `Mutex::lock().expect("...poisoned")`
  panics.** Documented in `src/request_log.rs`. Acceptable
  today (no panic-prone code under any of the locks); revisit
  if a panic-under-the-lock path appears.
- **[arch] Bespoke `urldecode` in `src/oauth.rs` could be
  `form_urlencoded::parse`.** Documented in
  `src/oauth.rs::parse_token_body`. Replace if the OAuth module
  grows beyond its current scope.
- **[bugs] Refresh tokens reuse the `mock-access-` prefix.**
  Documented in `src/oauth.rs::TokenStore::mint`. Take a
  `prefix: &str` argument if any code ever filters by prefix.
- **[perf] IMAP per-line `json!` allocation + mutex acquire on
  every dispatched line.** Documented in
  `src/imap.rs::dispatch`. Folds into the RequestLog cap fix;
  not a standalone item.
- **[perf] `log_request` middleware records 404s through
  `not_implemented`.** `src/graph/mod.rs::log_request`,
  `src/gmail/mod.rs::log_request`. Folds into the RequestLog
  cap fix.

## Fixture format growth

Remaining items are unblocked-but-unneeded.

- Future growth on the change-script surface: attachments inside
  `email_create` ops (currently rejected at load), and bumping
  IMAP UIDVALIDITY / HIGHESTMODSEQ from a step (today's IMAP
  state derives mechanically from `Fixture::state`, so a step's
  state advance already moves HIGHESTMODSEQ; bumping UIDVALIDITY
  would need a fixture-side knob).
- `body_html` parallel to `body_text`. Reserved in
  `reference/fixture-format.md`; not implemented. Pressing once IMAP
  needs to render an HTML wire body or Graph wants HTML rendering.
- Multipart MIME via `body_path` for fixtures that want to round-trip
  a real `.eml` rather than authoring per-protocol projections from
  the canonical fields. Attachments are already wired via
  `[[email.attachment]]`; this item is specifically about replacing
  the canonical body+attachments shape with a parsed `.eml`.
- Larger named fixtures beyond `fixtures/jmap-bulk.lua`. The
  `bulk_emails` / `bulk_threads` / `bulk_mailboxes` builders make
  medium (~1k), huge-thread, and many-folders fixtures one-liners.
  Author them as M9 sync benchmarks need them.
- People API `[other_contact]` table for adversarial coverage of
  `/v1/otherContacts`. Currently the route always returns an
  empty list. Wire a parallel table when a fixture needs it.
- Per-calendar `accessRole` so gcal can refuse mutations on
  read-only calendars (today every calendar serializes as
  `owner`).

## IMAP (lower-priority follow-ups)

- 200-message FETCH batching boundary. The current handler emits
  all matched FETCH responses in one go. Ratatoskr's client
  batches client-side (`CHUNK_SIZE = 200`), so the wire boundary
  is invisible to it; flagged as a v1 thing if we ever want to
  test the batch boundary explicitly.

## Microsoft Graph (other future work)

v0 mail, calendar, contacts, categories, and `/v1.0/users/{id}/...`
per-account routing across all four resource families are complete.
Group enumeration is tracked under "Priority" above. Remaining
future Graph work:

- OneDrive resumable upload sessions (`onedrive.rs`) - needed once
  the SMTP / Graph submit paths grow attachments.
- Webhooks / change notifications (`webhooks.rs`).

EWS SOAP + Autodiscover (public folders + EWS-streaming push) is
landed as its own listener (`src/ews/`); see the Priority section
for the remaining EWS follow-ups.

## Gmail (future work)

v0 mail-sync surface is complete. SendAs / signatures
bidirectional sync (list + per-address GET + PATCH on
`/gmail/v1/users/me/settings/sendAs`) is landed with the
`[[send_as]]` fixture table. Remaining future Gmail work:

- Google Drive resumable uploads
  (`<ratatoskr>/crates/gmail/src/gdrive.rs`). Needed once the
  submission paths grow attachments large enough to spill out of
  inline.

## CalDAV (future work)

v0 surface is complete (see `CLAUDE.md` "Status"). Recurrence
read + write paths are landed across all four calendar protocols,
and `MKCALENDAR` creates new calendar collections (records a
`calendar_created` transition observable by Graph `/me/calendars`
and JMAP `Calendar/changes`). Out of scope until a fixture forces
it: PROPPATCH, ACLs, delegation, free-busy, scheduling (iTIP /
iMIP), VALARM, attachments, per-event VTIMEZONE.

## Lua dynamic surface

Phase 2 callbacks (`on(protocol, command, fn)`) are wired across all
five protocols, mapped via `Override::Tagged { status, message }`.
The Gmail `send_as` hook is wired alongside the SendAs handlers
(`list_send_as` / `get_send_as` / `patch_send_as` consult
`maybe_override` with command `"send_as"`). The Gmail
`get_attachment` hook is wired too (`maybe_override` with command
`"get_attachment"`, surfacing `req.message_id` + `req.attachment_id`).
What's left:

- Per-protocol callbacks for the new gcal and People listeners
  (`list_events`, `calendar_list`, `list_connections`,
  `list_other_contacts` already accept overrides; mutating verbs
  on gcal don't yet).

## Cross-project follow-ups (ratatoskr-side)

- `RATATOSKR_TEST_PEOPLE_ENDPOINT` and `RATATOSKR_TEST_GCAL_ENDPOINT`
  overrides parallel to `RATATOSKR_TEST_GMAIL_ENDPOINT`. Today
  ratatoskr's `PEOPLE_API_BASE` and `GOOGLE_CALENDAR_API_BASE` are
  hardcoded consts (`crates/gmail/src/contacts/mod.rs:112`,
  `crates/calendar/src/lib.rs:12`). Sæhrimnir's listeners are in
  place; ratatoskr just needs the env-driven base URL plumbing.

## From the chrono -> jiff migration

Three behaviour deltas the swap introduced. All three are in the
test/admin control plane or the fixture loader, none on a protocol
wire (the 747-test suite passed with no transcript changes), but
each is observable to a harness script.

- **`/test/snapshot-state` timestamps changed offset form.**
  `src/test_admin.rs`. The email `received_at` and event
  `start` / `end` fields were `chrono`'s `to_rfc3339()`
  (`2026-01-15T10:00:00+00:00`) and are now jiff's `Display`
  (`2026-01-15T10:00:00Z`). Both are valid RFC 3339 for the same
  instant, so a parsing consumer is unaffected and a
  string-matching one breaks. No test covered the form, which is
  why the swap was silent. Decide which form is the contract and
  pin it with a test; the `Z` form is the more conventional one
  and matches what every protocol wire already emits, so leaving
  it is defensible - but it should be a decision, not an
  accident.
- **Request-log `received_at` fractional digits are now minimal,
  not padded.** `src/request_log.rs`. chrono's serde used
  `SecondsFormat::AutoSi`, padding the fraction to 0/3/6/9
  digits (`.100`); jiff's `Display` emits the shortest form
  (`.1`). Pinned in `src/timeutil.rs::display_forms_are_the_ones_
  the_wire_expects`. Low impact - the module docs already tell
  consumers to match on `protocol` / `command` / `detail` and
  ignore `received_at`, and `?stable=true` strips it entirely -
  but a script slicing the field at a fixed width would now
  mis-parse. Only the request log sees this; every fixture
  timestamp is a whole second.
- **`fixture::parse_ts` got more lenient.** `src/fixture.rs`.
  chrono's `parse_from_rfc3339` was strict; jiff's
  `Timestamp::from_str` also accepts a space separator
  (`2026-01-15 10:00:00Z`) and a truncated time (`2026-01-15
  10:00Z`). So fixtures that the loader used to reject now load.
  An offset is still required, which is what keeps the gcal
  range-bound contract intact (a bare offsetless `timeMin` is
  still an open bound, not midnight UTC). Harmless in itself;
  worth knowing when a fixture-format validation test asserts a
  malformed timestamp is refused.

## Cosmetic and housekeeping

- A `brokkr.toml` with `project = "saehrimnir"` plus a `[[check]]`
  sweep needs `Project::Saehrimnir` to land in brokkr's enum first,
  or the file would fail brokkr's parse-time validation. Until then,
  rely on `brokkr check`'s no-toml fallback.
- Plan-3 / ratatoskr wiring. From saehrimnir's side this just needs
  bifrost's JMAP/IMAP/Graph/Gmail/SMTP clients to talk
  to us cleanly. Behaviours worth re-verifying when plan-3 lights
  up: whether the JMAP client follows a relative `apiUrl`, whether
  ratatoskr's IMAP client tolerates our exact greeting/CAPABILITY
  ordering, whether Gmail's q-parser mismatch (we only honour
  `after:YYYY/M/D`) trips any internal-sync code path.
