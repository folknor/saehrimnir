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

The A5 / B8 report is now cleared.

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
- **Gmail user labels have no durable catalog.** Writes now refuse
  every id `writable_label` rejects (`src/gmail/mail.rs`), but a
  `Label_<x>` that names no roleless mailbox still lands as a user
  keyword, so a misspelt suffix (`Label_wrok`) mints a new label rather
  than 400ing. Keyword labels exist only while some message carries
  them, and a roleless mailbox `foo` plus a keyword `foo` list as two
  `Label_foo` entries; modify then picks the mailbox while the keyword
  keeps the label visible. `labels.create`'s id allocator checks
  mailbox ids only, so it can mint that collision, and keyword labels
  cannot be patched or deleted through the mailbox-backed handlers.
  Fix by giving user labels one identity used by list, modify, patch
  and delete alike. `CATEGORY_*` labels are unmodelled (refused on
  write, never listed).
- **Gmail thread / batch modify can apply part of a request.** The
  label-id and container checks run once per request, but the
  missing-archive refusal (`NoArchiveMailbox`) is found per message
  inside the loop, so the messages before it are already committed when
  the request 400s. Preflight every target's resulting membership
  before the first per-message transition.

## From the 2026-05-10 multi-agent review (today's slice)

Findings from a four-agent (bugs / security / perf / arch) sweep of
the four commits in today's slice (`2aff7e6..bb2ecef`: JMAP
calendar, cross-protocol raw_bytes + slow-paging, People API,
Google Calendar). Only items that need work end up here.

### Eventually (only when something forces it)

- **[gaps] Calendar `access_role` is projected by gcal only.** The
  fixture `Calendar::access_role` gates the gcal write verbs, but JMAP
  `Calendar/get` still serves an all-true `myRights`, Graph serves no
  `canEdit`, CalDAV PROPFIND an unconditional privilege set, and their
  writes are never refused on a reader calendar. Project and enforce
  the one role on every calendar listener. The Lua loader also builds
  no calendars at all (`calendars: vec![]` in `src/lua.rs`), so roles
  (like every calendar) are TOML-only.
- **[housekeeping] CardDAV keeps its own lenient `If-Match` matcher**
  (`if_match_matches` in `src/carddav/mod.rs`: splits on every comma,
  reads only the first field line, a non-ASCII line as absent). The
  CalDAV and gcal verbs share the strict one in `src/caldav/etag.rs`
  (quoted-tag grammar, joined field lines, fail-closed); CardDAV should
  use it too.
- **[housekeeping] Standard base64 still hand-rolled outside
  `src/b64.rs`.** The encoders in `src/ews/xml.rs` (`base64_standard`,
  also called from `src/jmap_headers.rs` and `tests/ews.rs`) and
  `src/graph/mail.rs` (attachment `contentBytes`), `base64_wrapped` in
  `src/mime.rs` (76-column CRLF), and the SASL decoder in
  `src/imap.rs` can move onto `crate::b64` (the wrapped one as a
  chunking of `b64::encode`). Gmail's base64url pair in
  `src/gmail/mail.rs` is a different alphabet, but its decoder also
  accepts the standard one and serves the Graph raw-MIME draft path,
  a cross-protocol coupling worth undoing while there.
- **[bugs] vCard PHOTO loses a non-image media type.** `photo_line` in
  `src/carddav/vcard.rs` emits only the subtype (`TYPE=OCTET-STREAM`)
  and the parser re-reads a bare subtype as `image/<subtype>`, so an
  inline photo stored as `application/octet-stream` (a JSContact or
  fixture `data:` URI) reads back as `image/octet-stream` after a
  CardDAV round trip. Serve such a photo as a `data:` URI value (the
  form a 3.0 card can carry a full media type in) or refuse it at
  every writer.

## From the 2026-05-10 multi-agent review (earlier slice)

Findings from a four-agent sweep of `8f7798c..7602fdb` (RwLock +
change_log, JMAP `Email/set` + `Mailbox/set`, IMAP `UID STORE` /
`COPY` / `EXPUNGE`, Graph calendar mutations + delta, Graph
contacts + delta, change-script pipeline + `/test/fixture/{step,
reset}`, latency knob, stable request log, OAuth-enforced fixture,
CalDAV listener, TOML `[[change]]` projection, `body_raw_bytes`
escape hatch).

### Eventually (only when something forces it)

- **[arch] `shared::SharedHandles::for_test` builds its own
  `baseline` from a read of the live fixture.** A test that
  hits `/test/fixture/reset` rewinds to whatever the fixture
  looked like at handle construction, not the post-load
  image, and each router's `AppState::for_test` over a shared
  handle takes its own snapshot (`tests/identity.rs` builds
  JMAP and Gmail routers over a handle already mutated by
  `Identity/set`). A pristine-check assert in `for_test` was
  rejected: it panics on those tests and cannot see writes
  that record no transition (`Blob/upload`). The fix is
  structural: capture the baseline once at load (one
  constructor taking the loaded `Fixture`, returning the
  `SharedHandles` every router reuses) and move every
  `AppState::for_test` caller onto it.

## Auth and request-log follow-ups

- **[security] JMAP bearer refusals are not classified.** Every
  other bearer-enforced listener answers per RFC 6750 section 3
  through `oauth::BearerFailure` (401 bare `Bearer`, 400
  `invalid_request`, 401 `invalid_token`); `routes::enforce_bearer`
  still answers every class 401 with a bare `Bearer` challenge.
  `BearerFailure` serializes as its message, so the call site compiles
  unchanged; it should wrap its JMAP problem body in
  `failure.apply(...)` and carry the class status in `"status"`.
- **[housekeeping] `TokenStore::mint` carries an ignored third
  argument** (`_legacy_seed`, the body fingerprint tokens no longer
  carry). Drop it once every test call site stops passing it
  (`rg "\.mint\(" tests`).
- **[gaps] Same-transition delete and recreate of one Gmail message
  id orders wrong for bifrost.** A step that destroys a message and
  recreates the same id lands both in one history record
  (`messagesDeleted` and `messagesAdded`); bifrost emits every create
  of a record before every destroy, so its batch ends `Destroyed`
  while the replacement is live. Separate transitions order
  correctly. Fix belongs in the record projection
  (`Fixture::gmail_history_since`) or by splitting such a step's
  Gmail record.

## Microsoft Graph (other future work)

v0 mail, calendar, contacts, categories, and `/v1.0/users/{id}/...`
per-account routing across all four resource families are complete.
Group enumeration is tracked under "Priority" above. OneDrive
attachment hosting and `translateExchangeIds` are landed
(`src/graph/drive.rs`, `src/graph/exchange_ids.rs`).

EWS SOAP + Autodiscover (public folders, the public-mail write set,
mixed public / mailbox `MoveItem`, staged Autodiscover redirects,
EWS-streaming push) is landed as its own listener (`src/ews/`).

## Gmail (future work)

v0 mail-sync surface is complete. SendAs / signatures
bidirectional sync (list + per-address GET + PATCH on
`/gmail/v1/users/me/settings/sendAs`) is landed with the
`[[send_as]]` fixture table. Remaining future Gmail work:

- Gmail drafts (`/drafts` create / get / update / delete and
  `/drafts/send`), settings filters (list / create / delete) and
  `settings/vacation` (get / update). All driven by bifrost's
  `crates/google/src/gmail/api.rs`, all 404 today.
- Gmail per-message `historyId`. Every message body is stamped with
  the account head `historyId`, which bifrost reads as the message
  `ServerVersion`, so an edit to one message moves every message's
  version. `Fixture::email_modseq` is the right counter space but
  misses label changes derived from a mailbox role change; needs a
  per-email Gmail version kept outside the ring, read at the
  `message_value` call site in `src/gmail/mail.rs`.

## CalDAV (future work)

v0 surface is complete (see `AGENTS.md` "Status" and
`reference/ratatoskr-caldav-surface.md`). Beyond RFC 6638 RSVP
discovery and outbox reply logging, the scheduling gaps are the inbox,
schedule-response XML, and delivery to the organizer. Also out of
scope until a fixture needs them: PROPPATCH, ACLs, delegation,
free-busy, VALARM content beyond the stored subset (a PUT refuses
it), structured attachments, per-event VTIMEZONE blocks (a PUT reads
TZID by name from the bundled tzdb), and calendar-query `param-filter` /
property `time-range` (refused 403 `supported-filter`).

## Lua dynamic surface

Phase 2 callbacks (`on(protocol, command, fn)`) are wired across all
five protocols, mapped via `Override::Tagged { status, message }`.
The Gmail `send_as` hook is wired alongside the SendAs handlers
(`list_send_as` / `get_send_as` / `patch_send_as` consult
`maybe_override` with command `"send_as"`). The Gmail
`get_attachment` hook is wired too (`maybe_override` with command
`"get_attachment"`, surfacing `req.message_id` + `req.attachment_id`).
The gcal mutating verbs are hooked too (`create_event`, `patch_event`,
`delete_event`, `move_event`; see `reference/ratatoskr-gcal-surface.md`).
What's left:

- The Gmail mutating verbs (modify, thread modify / delete,
  batchModify / batchDelete, send, label CRUD, watch / stop) consult no
  callback, so a script cannot stage a failure on the consumer's own
  write.

## Cross-project follow-ups (ratatoskr-side)

- `RATATOSKR_TEST_PEOPLE_ENDPOINT` and `RATATOSKR_TEST_GCAL_ENDPOINT`
  overrides parallel to `RATATOSKR_TEST_GMAIL_ENDPOINT`. Today
  ratatoskr's `PEOPLE_API_BASE` and `GOOGLE_CALENDAR_API_BASE` are
  hardcoded consts (`crates/gmail/src/contacts/mod.rs:112`,
  `crates/calendar/src/lib.rs:12`). Sæhrimnir's listeners are in
  place; ratatoskr just needs the env-driven base URL plumbing.

## Calendar time zones and durations

Stored event times are real instants and `Event::time_zone` is the
written zone every projection anchors to (every protocol's write
stores it, CalDAV PUT included). UNTIL and EXDATE keep their value
kinds and JMAP durations are nominal. What is left:

- **No occurrence expansion.** bifrost asks Google for
  `singleEvents=true&showDeleted=true` and reads `originalStartTime`
  per instance; the mock ignores both params and serves masters.
  Graph `calendarView`, JMAP `CalendarEvent/query` and the CalDAV
  time-range REPORT admit a master through the coarse
  `recurrence::event_matches_range` heuristic. A range read across
  DST therefore cannot show a series keeping its wall clock. Designed
  as link 2 of the CALRES chain in `notes/CALRES-design.md` (shared
  expander, instance ids, gap / COUNT / EXDATE rules, an optional
  duration-kind slot, delta interaction).
- **JMAP RSVP still cannot find its participant.** The
  `ParticipantIdentity/get` handler exists
  (`jmap_calendar::participant_identity_get`: one identity per
  account, `calendarAddress` `mailto:<account name>`), but the JMAP
  method table in `src/jmap.rs` does not dispatch it, so bifrost's
  RSVP still gets `unknownMethod`. Needs the arm
  `"ParticipantIdentity/get" => match
  crate::jmap_calendar::participant_identity_get(&fix, args)` beside
  `Calendar/get`, then the `allow(dead_code)` on the handler goes and
  `reference/ratatoskr-jmap-surface.md` drops its "not dispatched
  yet" sentence. Lateral, same flow: bifrost replies with
  `sendSchedulingMessages` computed from the event's `isOrigin`, which
  `CalendarEvent/get` does not project; check what bifrost does with
  an absent `isOrigin` when wiring the method.

## Cosmetic and housekeeping

- This file points readers at `CLAUDE.md` for landed work ("Status",
  "IMAP", "EWS"); those sections live in `AGENTS.md`.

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
